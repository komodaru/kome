//! 確保を数え、指定した回数の後の確保を失敗させるアロケータ。`tests/noalloc.rs` と
//! `tests/failing.rs` が大域のアロケータとして使う。
//!
//! 印 ([`enter`] と [`leave`]) の間に、同じスレッドで起きた確保と再確保を数える。
//! [`fail_after`] から [`stop_failing`] までは、同じスレッドの確保と再確保を、許した回数の後は全て失敗させる。
//! 印と数はスレッドごとに持つので、並行して走る試験は互いに影響しない。

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<u64> = const { Cell::new(0) };
    /// あと何回の確保を成功させるか。`None` なら失敗させない。
    static LEFT: Cell<Option<u64>> = const { Cell::new(None) };
    /// 失敗させた確保の数。
    static FAILED: Cell<u64> = const { Cell::new(0) };
}

/// システムのアロケータへそのまま渡し、印の間の確保だけを数える。
pub struct Counting;

/// 確保を一つ数え、失敗させるなら偽。
fn note() -> bool {
    if ARMED.get() {
        COUNT.set(COUNT.get().saturating_add(1));
    }
    match LEFT.get() {
        None => true,
        Some(0) => {
            FAILED.set(FAILED.get().saturating_add(1));
            false
        }
        Some(left) => {
            LEFT.set(Some(left.saturating_sub(1)));
            true
        }
    }
}

// SAFETY: 確保・解放・再確保は System へそのまま渡すか、確保の失敗 (null) を返す。null は GlobalAlloc が
// 許す失敗の返し方である。数えるための処理はスレッドごとの Cell の読み書きだけで、確保も解放もしない
// (const で初期化するので初回の確保も無い)。
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !note() {
            return std::ptr::null_mut();
        }
        // SAFETY: 呼び出し側の約束 (layout の大きさが 0 でない) をそのまま System へ渡す。
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: ptr は上の alloc / realloc が System から得たもので、layout も同じ。
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // 失敗した再確保は null を返し、元の領域はそのまま呼び出し側に残る (GlobalAlloc::realloc の約束)。
        if !note() {
            return std::ptr::null_mut();
        }
        // SAFETY: ptr は System から得たもので、layout と new_size は呼び出し側の約束どおり。
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// 数え始める。
pub fn enter() {
    ARMED.set(true);
}

/// 数えるのをやめる。
pub fn leave() {
    ARMED.set(false);
}

/// このスレッドで、印の間に起きた確保の数。
pub fn count() -> u64 {
    COUNT.get()
}

/// このスレッドで、これから `allowed` 回の確保だけを成功させ、その後の確保を全て失敗させる。
pub fn fail_after(allowed: u64) {
    FAILED.set(0);
    LEFT.set(Some(allowed));
}

/// 失敗させるのをやめ、[`fail_after`] から失敗させた確保の数を返す。
pub fn stop_failing() -> u64 {
    LEFT.set(None);
    FAILED.get()
}
