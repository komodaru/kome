//! 同期の部品。並行の検査のときは、検査の道具のものに差し替わる: `--cfg loom` なら Loom (進み方を
//! 全て試す)、`--cfg shuttle` なら Shuttle (種から決まる進み方を数多く試し、同じ種で再現する)。

#[cfg(loom)]
pub(crate) use loom::thread::yield_now;
#[cfg(shuttle)]
pub(crate) use shuttle::thread::yield_now;
#[cfg(not(any(loom, shuttle)))]
pub(crate) use std::thread::yield_now;
#[cfg(loom)]
pub(crate) use loom::sync::{Arc, Condvar, Mutex, MutexGuard, atomic::AtomicBool, atomic::AtomicU64, atomic::Ordering};
#[cfg(shuttle)]
pub(crate) use shuttle::sync::{Arc, Condvar, Mutex, MutexGuard, atomic::AtomicBool, atomic::AtomicU64, atomic::Ordering};
#[cfg(not(any(loom, shuttle)))]
pub(crate) use std::sync::{Arc, Condvar, Mutex, MutexGuard, atomic::AtomicBool, atomic::AtomicU64, atomic::Ordering};

// 巻き戻し (panic) は、どの検査の道具の下でも本物の巻き戻しなので、標準のものを使う。
pub(crate) use std::panic::{AssertUnwindSafe, catch_unwind};
pub(crate) use std::thread::panicking;

// 錠の入口の数え (Turnstile) の原子変数。数えは錠を譲る順番 (公平さ) だけに使い、状態の正しさには関わらない。
// Loom は原子変数の一つ一つを進み方の分かれ目として全て試すので、錠を取るたびに三つ増えると、筋書きの
// 進み方が試し切れない数になる (2026-12-04、Loom のジョブが 1 分から 30 分の上限へ)。Loom の下では標準の
// 原子変数にして分かれ目にしない。譲る順番は Shuttle (種から決まる進み方) と実スレッドの試験
// (settling_in_turns_lets_another_entry_take_the_lock_between_batches) が確かめる。
#[cfg(loom)]
pub(crate) use std::sync::atomic::AtomicU64 as TurnAtomic;
#[cfg(shuttle)]
pub(crate) use shuttle::sync::atomic::AtomicU64 as TurnAtomic;
#[cfg(not(any(loom, shuttle)))]
pub(crate) use std::sync::atomic::AtomicU64 as TurnAtomic;
