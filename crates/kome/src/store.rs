//! 失敗を返せる確保だけを通す入れ物。
//!
//! kome の状態は `alloc` の `Vec`・`VecDeque` を直接使わず、この二つを通す。
//! 確保はすべて `try_reserve` で行い、失敗は `Exhausted(HostMemory)` になる。
//! 取り除く操作は確保しない。kome-lint の `raw-collections` がこのファイル以外での
//! 直接利用を拒否する。

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::error::{Error, Invariant, Resource};

/// 確保の失敗を返す複製。確保済みの容量も写す (写しでも、解放・終了・起床の経路は確保しない)。
///
/// 入れ物は `Clone` を実装しない。入れ物を持つ型は、この trait でだけ複製できる。
pub(crate) trait TryClone: Sized {
    /// # 契約
    /// - 前: なし
    /// - 拒む: 写しの確保に失敗したら `Exhausted(HostMemory)`
    /// - 後: `self` と等しく、確保済みの容量も同じ以上の写し
    fn try_clone(&self) -> Result<Self, Error>;
}

/// 入れ物を持たない型の複製は、値の写しである。
macro_rules! plain_try_clone {
    ($($type:ty),* $(,)?) => {$(
        impl $crate::store::TryClone for $type {
            fn try_clone(&self) -> Result<Self, $crate::error::Error> {
                Ok(*self)
            }
        }
    )*};
}
pub(crate) use plain_try_clone;

plain_try_clone!(u32, crate::kernel::InstanceId);

/// 順序を持つ列。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct List<T> {
    items: Vec<T>,
}

impl<T> List<T> {
    /// # 契約
    /// - 前: なし
    /// - 後: 空で、容量 0 の列
    pub(crate) const fn new() -> List<T> {
        List { items: Vec::new() }
    }

    /// `count` 個の `value` を並べた列。この後に要素を足さなければ、列の番地は変わらない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `count` 個を確保できなければ `Exhausted(HostMemory)`
    /// - 後: 長さも容量も `count` で、全ての要素が `value` の列
    pub(crate) fn filled(value: T, count: usize) -> Result<List<T>, Error>
    where
        T: Clone,
    {
        let mut list = List::new();
        list.reserve_total(count)?;
        list.items.resize(count, value);
        Ok(list)
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 要素の数
    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 要素が無いときちょうど真
    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// あと `extra` 個を確保なしで入れられるようにする。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 確保に失敗したら `Exhausted(HostMemory)`
    /// - 後: あと `extra` 個を確保なしで追加できる。要素は変わらない
    /// - 変える: self.items @capacity
    /// - 失敗: 何も変えない
    pub(crate) fn reserve(&mut self, extra: usize) -> Result<(), Error> {
        self.items.try_reserve(extra).map_err(|_| Error::Exhausted(Resource::HostMemory))
    }

    /// 合計 `total` 個を確保なしで持てるようにする。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 確保に失敗したら `Exhausted(HostMemory)`
    /// - 後: 容量が `total` 以上。要素は変わらない
    /// - 変える: self.items @capacity
    /// - 失敗: 何も変えない
    pub(crate) fn reserve_total(&mut self, total: usize) -> Result<(), Error> {
        self.reserve(total.saturating_sub(self.items.len()))
    }

    /// 確保済みの容量。検査が、予約した容量が残っていることを確かめるのに使う。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 確保済みの容量 (長さ以上)
    pub(crate) fn capacity(&self) -> usize {
        self.items.capacity()
    }

    /// 余っている容量を捨てる。検査が容量の不足を検出できることを確かめる試験のための入口。
    #[cfg(test)]
    pub(crate) fn corrupt_capacity(&mut self) {
        self.items.shrink_to_fit();
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: 確保に失敗したら `Exhausted(HostMemory)`
    /// - 後: `value` が末尾に一つ増える
    /// - 変える: self.items
    /// - 失敗: 何も変えない @test(list_keeps_order_and_refuses_bad_insert)
    pub(crate) fn push(&mut self, value: T) -> Result<(), Error> {
        self.reserve(1)?;
        self.items.push(value);
        Ok(())
    }

    /// 確保済みの容量の中でだけ追加する。容量が無ければ値を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 容量が尽きていれば `Err(value)` を返し、何も足さない
    /// - 後: `value` が末尾に一つ増える。確保しない
    /// - 変える: self.items
    /// - 失敗: 何も変えない @test(push_within_does_not_grow)
    pub(crate) fn push_within(&mut self, value: T) -> Result<(), T> {
        if self.items.len() < self.items.capacity() {
            self.items.push(value);
            Ok(())
        } else {
            Err(value)
        }
    }

    /// `at` の位置へ挿入する。`at` が長さを超えるのは呼び出し側の不変条件 `owner` の違反。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `at` が長さを超えれば `Broken(owner)`。確保に失敗したら `Exhausted(HostMemory)`
    /// - 後: `at` 番目が `value` で、元の `at` 番目以降が一つずつ後ろへずれる
    /// - 変える: self.items
    /// - 失敗: 何も変えない @test(list_keeps_order_and_refuses_bad_insert)
    pub(crate) fn insert(&mut self, at: usize, value: T, owner: Invariant) -> Result<(), Error> {
        if at > self.items.len() {
            return Err(Error::Broken(owner));
        }
        self.reserve(1)?;
        self.items.insert(at, value);
        Ok(())
    }

    /// 確保済みの容量の中でだけ、`at` の位置へ挿入する。前もって [`List::reserve`] で場所を取った後に呼ぶ。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `at` が長さを超えるか、容量が尽きていれば、何も変えずに `Broken(owner)` @test(insert_within_never_grows)
    /// - 後: `at` 番目が `value` で、元の `at` 番目以降が一つずつ後ろへずれる。確保しない @test(insert_within_never_grows)
    /// - 変える: self.items
    /// - 失敗: 何も変えない @test(insert_within_never_grows)
    pub(crate) fn insert_within(&mut self, at: usize, value: T, owner: Invariant) -> Result<(), Error> {
        if at > self.items.len() || self.items.len() >= self.items.capacity() {
            return Err(Error::Broken(owner));
        }
        self.items.insert(at, value);
        Ok(())
    }

    /// 確保済みの容量の中でだけ末尾へ追加する。前もって [`List::reserve`] で場所を取った後に呼ぶ。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 容量が尽きていれば、何も変えずに `Broken(owner)` @test(insert_within_never_grows)
    /// - 後: `value` が末尾に一つ増える。確保しない @test(insert_within_never_grows)
    /// - 変える: self.items
    /// - 失敗: 何も変えない @test(insert_within_never_grows)
    pub(crate) fn push_reserved(&mut self, value: T, owner: Invariant) -> Result<(), Error> {
        let end = self.items.len();
        self.insert_within(end, value, owner)
    }

    /// 全ての要素を取り除く。容量は残す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 要素が無い。容量は残る
    /// - 変える: self.items
    pub(crate) fn clear(&mut self) {
        self.items.clear();
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: `at` が長さ以上なら `None` で、何も変えない
    /// - 後: `at` 番目を返し、後ろを一つずつ前へ詰める。確保しない
    /// - 変える: self.items
    #[must_use = "取り除けなかったこと (None) を呼び出し側が扱う"]
    pub(crate) fn remove(&mut self, at: usize) -> Option<T> {
        if at < self.items.len() { Some(self.items.remove(at)) } else { None }
    }

    /// `keep` を満たす要素だけを残し、順序を保って前へ詰める。一度の走査で、手数は長さに比例する
    /// (外す要素ごとに探し直して詰めると二乗になる)。確保しない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `keep` を満たす要素だけが元の順に残り、確保は変わらない @test(retaining_keeps_the_order_of_the_rest)
    /// - 変える: self.items
    pub(crate) fn retain(&mut self, keep: impl FnMut(&T) -> bool) {
        self.items.retain(keep);
    }

    /// 二つの位置の要素を入れ替える。どちらかが範囲の外なら何もせず `None`。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: どちらかが長さ以上なら `None` で、何も変えない
    /// - 後: `a` 番目と `b` 番目が入れ替わる
    /// - 変える: self.items
    #[must_use = "入れ替えられなかったこと (None) を呼び出し側が扱う"]
    pub(crate) fn swap(&mut self, a: usize, b: usize) -> Option<()> {
        if a < self.items.len() && b < self.items.len() {
            self.items.swap(a, b);
            Some(())
        } else {
            None
        }
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: 空なら `None`
    /// - 後: 末尾を返して取り除く
    /// - 変える: self.items
    pub(crate) fn pop(&mut self) -> Option<T> {
        self.items.pop()
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: `at` が長さ以上なら `None`
    /// - 後: `at` 番目への参照
    pub(crate) fn get(&self, at: usize) -> Option<&T> {
        self.items.get(at)
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: `at` が長さ以上なら `None`
    /// - 後: `at` 番目への書き換えられる参照。長さは変えない
    /// - 変える: self.items
    pub(crate) fn get_mut(&mut self, at: usize) -> Option<&mut T> {
        self.items.get_mut(at)
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 先頭から順に全ての要素を返す
    pub(crate) fn iter(&self) -> core::slice::Iter<'_, T> {
        self.items.iter()
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 先頭から順に全ての要素を書き換えられる参照で返す。長さは変えない
    /// - 変える: self.items
    pub(crate) fn iter_mut(&mut self) -> core::slice::IterMut<'_, T> {
        self.items.iter_mut()
    }

    /// # 契約
    /// - 前: なし
    /// - 後: `from` から後ろの要素の並び (並べ替えられる)。`from` が長さを超えていれば空の並び
    /// - 変える: self.items
    pub(crate) fn tail_mut(&mut self, from: usize) -> &mut [T] {
        let len = self.items.len();
        self.items.get_mut(from..len).unwrap_or_default()
    }

    /// 長さを `len` まで縮める。`len` が今の長さ以上なら何もしない。容量は変えない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 長さは `len` 以下で、残った要素とその順序、容量は変わらない
    /// - 変える: self.items
    pub(crate) fn truncate(&mut self, len: usize) {
        self.items.truncate(len);
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 全ての要素の並び
    pub(crate) fn as_slice(&self) -> &[T] {
        &self.items
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: 合う要素が無ければ `None`
    /// - 後: `found` が真になる最初の位置
    pub(crate) fn position(&self, found: impl FnMut(&T) -> bool) -> Option<usize> {
        self.items.iter().position(found)
    }

    /// 条件に合う最初の要素を取り除く。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 合う要素が無ければ `None` で、何も変えない
    /// - 後: `found` が真になる最初の要素を取り除いて返す
    /// - 変える: self.items
    #[must_use = "取り除けなかったこと (None) を呼び出し側が扱う"]
    pub(crate) fn remove_first(&mut self, found: impl FnMut(&T) -> bool) -> Option<T> {
        let at = self.position(found)?;
        self.remove(at)
    }
}

impl<T: TryClone> TryClone for List<T> {
    fn try_clone(&self) -> Result<List<T>, Error> {
        let mut copy = List::new();
        copy.reserve(self.items.capacity())?;
        for item in &self.items {
            copy.push_within(item.try_clone()?).map_err(|_| Error::Exhausted(Resource::HostMemory))?;
        }
        Ok(copy)
    }
}

/// 先入れ先出しの列。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Queue<T> {
    items: VecDeque<T>,
}

impl<T> Queue<T> {
    /// # 契約
    /// - 前: なし
    /// - 後: 空で、容量 0 の列
    pub(crate) const fn new() -> Queue<T> {
        Queue { items: VecDeque::new() }
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 要素の数
    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    /// 合計 `total` 個を確保なしで持てるようにする。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 確保に失敗したら `Exhausted(HostMemory)`
    /// - 後: 容量が `total` 以上。要素は変わらない
    /// - 変える: self.items @capacity
    /// - 失敗: 何も変えない
    pub(crate) fn reserve_total(&mut self, total: usize) -> Result<(), Error> {
        let extra = total.saturating_sub(self.items.len());
        self.items.try_reserve(extra).map_err(|_| Error::Exhausted(Resource::HostMemory))
    }

    /// 後から `extra` 個を確保せずに末尾へ足せるだけの容量を取る。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 確保に失敗したら `Exhausted(HostMemory)`
    /// - 後: 容量が長さ + `extra` 以上。要素は変わらない @test(a_queue_keeps_its_order_when_the_front_and_the_middle_leave)
    /// - 変える: self.items @capacity
    /// - 失敗: 何も変えない
    pub(crate) fn reserve(&mut self, extra: usize) -> Result<(), Error> {
        self.items.try_reserve(extra).map_err(|_| Error::Exhausted(Resource::HostMemory))
    }

    /// 確保済みの容量。検査が、予約した容量が残っていることを確かめるのに使う。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 確保済みの容量 (長さ以上)
    pub(crate) fn capacity(&self) -> usize {
        self.items.capacity()
    }

    /// 余っている容量を捨てる。検査が容量の不足を検出できることを確かめる試験のための入口。
    #[cfg(test)]
    pub(crate) fn corrupt_capacity(&mut self) {
        self.items.shrink_to_fit();
    }

    /// 確保済みの容量の中でだけ末尾へ追加する。容量が無ければ値を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 容量が尽きていれば `Err(value)` を返し、何も足さない
    /// - 後: `value` が末尾に一つ増える。確保しない
    /// - 変える: self.items
    /// - 失敗: 何も変えない @test(push_within_does_not_grow)
    pub(crate) fn push_back_within(&mut self, value: T) -> Result<(), T> {
        if self.items.len() < self.items.capacity() {
            self.items.push_back(value);
            Ok(())
        } else {
            Err(value)
        }
    }

    /// 前もって [`Queue::reserve`] で取った容量へ、末尾に足す。容量が無いのは内部の障害。
    ///
    /// # 契約
    /// - 前: [`Queue::reserve`] で容量を取ってある @caller
    /// - 拒む: 容量が無ければ `Broken(owner)` で、何も足さない
    /// - 後: `value` が末尾に一つ増える。確保しない @test(a_queue_keeps_its_order_when_the_front_and_the_middle_leave)
    /// - 変える: self.items
    /// - 失敗: 何も変えない
    pub(crate) fn push_reserved(&mut self, value: T, owner: Invariant) -> Result<(), Error> {
        self.push_back_within(value).map_err(|_| Error::Broken(owner))
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 要素が無いときちょうど真
    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// 全て取り除く。確保しない。容量は残る。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 要素が無い。容量は残る。確保しない
    /// - 変える: self.items
    pub(crate) fn clear(&mut self) {
        self.items.clear();
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: 空なら `None`
    /// - 後: 先頭を返して取り除く
    /// - 変える: self.items
    pub(crate) fn pop_front(&mut self) -> Option<T> {
        self.items.pop_front()
    }

    /// 先頭から `at` 番目を `value` に置き換える (一度の走査で列を詰めるときに、残す要素を前へ寄せる)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `at` が長さ以上なら `Broken(owner)` で、何も変えない
    /// - 後: `at` 番目が `value` になる。長さと他の要素は変わらない。確保しない @test(closing_a_gap_keeps_the_order_of_the_rest)
    /// - 変える: self.items
    /// - 失敗: 何も変えない @test(closing_a_gap_keeps_the_order_of_the_rest)
    pub(crate) fn put(&mut self, at: usize, value: T, owner: Invariant) -> Result<(), Error> {
        *self.items.get_mut(at).ok_or(Error::Broken(owner))? = value;
        Ok(())
    }

    /// 先頭から `from` 番目から `to` 番目の手前までを取り除き、後ろを詰める。後ろの要素を一度ずつ動かすだけで、
    /// 確保しない (一度の走査で外した要素の跡を、まとめて閉じる)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `from` が `to` より後か、`to` が長さより後なら `Broken(owner)` で、何も変えない
    /// - 後: 長さが `to - from` 減り、`from` より前と `to` から後の要素は順序を保って残る。確保しない @test(closing_a_gap_keeps_the_order_of_the_rest)
    /// - 変える: self.items
    /// - 失敗: 何も変えない @test(closing_a_gap_keeps_the_order_of_the_rest)
    pub(crate) fn close_gap(&mut self, from: usize, to: usize, owner: Invariant) -> Result<(), Error> {
        if from > to || to > self.items.len() {
            return Err(Error::Broken(owner));
        }
        self.items.drain(from..to);
        Ok(())
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: `at` が長さ以上なら `None`
    /// - 後: 先頭から `at` 番目への参照
    pub(crate) fn get(&self, at: usize) -> Option<&T> {
        self.items.get(at)
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 先頭から順に全ての要素を返す
    pub(crate) fn iter(&self) -> alloc::collections::vec_deque::Iter<'_, T> {
        self.items.iter()
    }

    /// `matches` を満たす最初の要素を取り除いて返す。他の要素の順序は変えない。確保しない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 満たす要素が無ければ `None` で、何も変えない
    /// - 後: 先頭から見て最初に `matches` を満たす要素を取り除いて返す。他の要素とその順序は変わらない。確保しない @test(remove_first_keeps_the_order_of_the_rest) @kani(a_queue_removes_only_the_first_match)
    /// - 変える: self.items
    /// - 失敗: 何も変えない @test(remove_first_keeps_the_order_of_the_rest)
    pub(crate) fn remove_first(&mut self, matches: impl Fn(&T) -> bool) -> Option<T> {
        // 先頭は待機列で最もよく外れる位置で、二つに分かれた中身を順に見る道と `VecDeque::remove` の
        // 一般の道を通らずに済ませる。
        if self.items.front().is_some_and(&matches) {
            return self.items.pop_front();
        }
        let at = self.items.iter().position(matches)?;
        self.items.remove(at)
    }

    /// `keep` を満たさない要素を一度の走査で全て取り除き、取り除いた数を返す。残る要素の順序は変えない。確保しない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `keep` を満たす要素だけが元の順に残り、取り除いた数を返す。確保しない @test(retain_keeps_the_order_of_the_rest)
    /// - 変える: self.items
    pub(crate) fn retain(&mut self, keep: impl FnMut(&T) -> bool) -> usize {
        let before = self.items.len();
        self.items.retain(keep);
        before.saturating_sub(self.items.len())
    }
}

impl<T: Copy> Queue<T> {
    /// 確保済みの容量の中でだけ、末尾へ並べて追加する。入り切らなければ何も足さない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 確保済みの容量に全ては入らなければ `Err(())` で、一つも足さない
    /// - 後: `values` が順に末尾へ並ぶ。確保しない
    /// - 変える: self.items
    /// - 失敗: 何も変えない @test(a_swap_outside_the_list_and_an_extension_past_the_capacity_change_nothing)
    pub(crate) fn extend_within(&mut self, values: &[T]) -> Result<(), ()> {
        let after = self.items.len().checked_add(values.len()).ok_or(())?;
        if after > self.items.capacity() {
            return Err(());
        }
        // 要素ごとの反復ではなく、切れ目ごとの一括の写しにする (レビュー 38ccff8 §P6)。
        self.items.extend(values);
        Ok(())
    }

    /// 先頭から `out` に入るぶんを写して取り除く。写した数を返す。確保しない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 先頭の `min(len, out.len())` 個を順に `out` の先頭へ写して取り除き、その数を返す。確保しない
    /// - 変える: out, self.items
    pub(crate) fn drain_into(&mut self, out: &mut [T]) -> usize {
        // 中身は環状の容量の二つの切れ目にある。切れ目ごとに、二つの連続した区間の対として写す
        // (区間どうしの zip は一括の写しになる。両端キューを一つずつたどると、要素ごとの分岐になる。
        // レビュー 38ccff8 §P6)。前の切れ目が `out` より長ければ、後ろの切れ目へ回す区間は空になる。
        let moved = out.len().min(self.items.len());
        let (front, back) = self.items.as_slices();
        out.iter_mut().zip(front).for_each(|(to, from)| *to = *from);
        out.iter_mut().skip(front.len()).zip(back).for_each(|(to, from)| *to = *from);
        self.items.drain(..moved);
        moved
    }
}

impl<T: TryClone> TryClone for Queue<T> {
    fn try_clone(&self) -> Result<Queue<T>, Error> {
        let mut copy = Queue::new();
        copy.reserve_total(self.items.capacity())?;
        for item in &self.items {
            copy.push_back_within(item.try_clone()?).map_err(|_| Error::Exhausted(Resource::HostMemory))?;
        }
        Ok(copy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_swap_outside_the_list_and_an_extension_past_the_capacity_change_nothing() {
        let mut list = List::new();
        list.push(1).unwrap();
        list.push(2).unwrap();
        assert_eq!(list.swap(0, 1), Some(()));
        assert_eq!(list.swap(0, 2), None);
        assert_eq!(list.swap(2, 0), None);
        assert_eq!(list.as_slice(), &[2, 1]);
        let mut queue = Queue::new();
        queue.reserve_total(2).unwrap();
        let room = queue.items.capacity();
        let too_many = vec![7u8; room.saturating_add(1)];
        assert_eq!(queue.extend_within(&too_many), Err(()));
        assert_eq!(queue.len(), 0);
        assert_eq!(queue.extend_within(too_many.get(..room).unwrap()), Ok(()));
        assert_eq!(queue.len(), room);
    }

    #[test]
    fn list_keeps_order_and_refuses_bad_insert() {
        let mut list = List::new();
        list.push(1).unwrap();
        list.push(3).unwrap();
        list.insert(1, 2, Invariant::TimeOrder).unwrap();
        assert_eq!(list.as_slice(), &[1, 2, 3]);
        assert_eq!(list.insert(5, 9, Invariant::TimeOrder), Err(Error::Broken(Invariant::TimeOrder)));
        assert_eq!(list.remove(7), None);
        // 長さちょうどの位置にも要素は無い。
        assert_eq!(list.remove(3), None);
        assert_eq!(list.remove_first(|v| *v == 2), Some(2));
        assert_eq!(list.as_slice(), &[1, 3]);
    }

    #[test]
    fn push_within_does_not_grow() {
        let mut list: List<u8> = List::new();
        assert_eq!(list.push_within(1), Err(1));
        list.reserve_total(1).unwrap();
        assert_eq!(list.push_within(1), Ok(()));
        let mut queue: Queue<u8> = Queue::new();
        assert_eq!(queue.push_back_within(1), Err(1));
        queue.reserve_total(2).unwrap();
        assert_eq!(queue.push_back_within(1), Ok(()));
        assert_eq!(queue.pop_front(), Some(1));
    }

    #[test]
    fn insert_within_never_grows() {
        let mut list: List<u32> = List::new();
        // 場所を取っていなければ、確保せずに内部の誤りとして拒み、何も変えない。
        assert_eq!(list.push_reserved(1, Invariant::ObjectRefs), Err(Error::Broken(Invariant::ObjectRefs)));
        assert_eq!((list.len(), list.capacity()), (0, 0));
        list.reserve_total(2).unwrap();
        let capacity = list.capacity();
        while list.len() < capacity {
            list.push_reserved(9, Invariant::ObjectRefs).unwrap();
        }
        list.clear();
        list.push_reserved(3, Invariant::ObjectRefs).unwrap();
        list.insert_within(0, 1, Invariant::ObjectRefs).unwrap();
        assert_eq!(list.insert_within(3, 7, Invariant::ProcessTree), Err(Error::Broken(Invariant::ProcessTree)));
        assert_eq!(list.as_slice()[..2], [1, 3]);
        while list.len() < capacity {
            list.push_reserved(5, Invariant::ObjectRefs).unwrap();
        }
        assert_eq!(list.insert_within(0, 7, Invariant::ObjectRefs), Err(Error::Broken(Invariant::ObjectRefs)));
        assert_eq!((list.len(), list.capacity()), (capacity, capacity));
    }

    #[test]
    fn retaining_keeps_the_order_of_the_rest() {
        // 長さ 0..6 の全ての列で、残す値の全ての組 (値 0..3 の部分集合) を試す。値は位置から作るので重複も含む。
        for len in 0usize..6 {
            for kept in 0u32..8 {
                let values: Vec<usize> = (0..len).map(|at| at % 3).collect();
                let mut list: List<usize> = List::new();
                list.reserve(len).unwrap();
                for value in &values {
                    list.push(*value).unwrap();
                }
                let capacity = list.capacity();
                let keep = |value: &usize| kept & (1 << value) != 0;
                list.retain(keep);
                let expected: Vec<usize> = values.iter().copied().filter(keep).collect();
                assert_eq!(list.iter().copied().collect::<Vec<usize>>(), expected);
                assert_eq!(list.capacity(), capacity, "外しても確保は変わらない");
            }
        }
    }

    #[test]
    fn closing_a_gap_keeps_the_order_of_the_rest() {
        for len in 0..6usize {
            for from in 0..=len {
                for to in from..=len {
                    let mut queue: Queue<usize> = Queue::new();
                    queue.reserve(len).unwrap();
                    for value in 0..len {
                        queue.push_reserved(value, Invariant::WaitOnce).unwrap();
                    }
                    let capacity = queue.capacity();
                    queue.close_gap(from, to, Invariant::WaitOnce).unwrap();
                    let want: Vec<usize> = (0..from).chain(to..len).collect();
                    assert_eq!(queue.iter().copied().collect::<Vec<_>>(), want);
                    assert_eq!(queue.capacity(), capacity, "確保し直した");
                }
            }
            let mut queue: Queue<usize> = Queue::new();
            queue.reserve(len).unwrap();
            for value in 0..len {
                queue.push_reserved(value, Invariant::WaitOnce).unwrap();
            }
            assert_eq!(queue.close_gap(1, 0, Invariant::WaitOnce), Err(Error::Broken(Invariant::WaitOnce)));
            assert_eq!(queue.close_gap(0, len.saturating_add(1), Invariant::WaitOnce), Err(Error::Broken(Invariant::WaitOnce)));
            assert_eq!(queue.put(len, 9, Invariant::WaitOnce), Err(Error::Broken(Invariant::WaitOnce)));
            if len > 0 {
                queue.put(len.saturating_sub(1), 9, Invariant::WaitOnce).unwrap();
                assert_eq!(queue.iter().last(), Some(&9));
            }
            assert_eq!(queue.len(), len, "失敗した操作が何かを変えた");
        }
    }

    /// 長さ 0..6 の全ての列 (値は位置から作るので重複も含む) と、0..8 の全ての `pick` で、`act` が列を変えた
    /// 結果を、要素の列の上の `model` と比べる。どちらも確保を変えない。
    fn each_small_queue<R: PartialEq + core::fmt::Debug>(act: impl Fn(&mut Queue<u8>, u8) -> R, model: impl Fn(&mut Vec<u8>, u8) -> R) {
        for len in 0u8..6 {
            for pick in 0u8..8 {
                let mut queue: Queue<u8> = Queue::new();
                queue.reserve_total(usize::from(len)).unwrap();
                let mut values: Vec<u8> = (0..len).map(|at| at % 3).collect();
                queue.extend_within(&values).unwrap();
                let capacity = queue.capacity();
                assert_eq!(act(&mut queue, pick), model(&mut values, pick));
                assert_eq!(queue.iter().copied().collect::<Vec<u8>>(), values);
                assert_eq!(queue.capacity(), capacity, "外しても確保は変わらない");
            }
        }
    }

    #[test]
    fn retain_keeps_the_order_of_the_rest() {
        // `pick` のビットが立った値を全て外す。
        each_small_queue(
            |queue, pick| queue.retain(|value| pick & (1 << value) == 0),
            |values, pick| {
                let before = values.len();
                values.retain(|value| pick & (1 << value) == 0);
                before - values.len()
            },
        );
    }

    #[test]
    fn remove_first_keeps_the_order_of_the_rest() {
        // `pick` と等しい最初の値を外す。
        each_small_queue(
            |queue, pick| queue.remove_first(|value| *value == pick),
            |values, pick| values.iter().position(|value| *value == pick).map(|at| values.remove(at)),
        );
    }

    /// 中身が環状の容量の端をまたいでいても、先頭から順に写して取り除く。容量 8 の列で、先頭の位置
    /// (0..8)、長さ (0..=8)、写し先の大きさ (0..=9) の全ての組で、要素ごとのモデルと比べる。
    #[test]
    fn draining_copies_the_front_in_order_even_across_the_wrap() {
        for start in 0usize..8 {
            for len in 0usize..=8 {
                for room in 0usize..=9 {
                    let mut queue: Queue<u8> = Queue::new();
                    queue.reserve_total(8).unwrap();
                    let capacity = queue.capacity();
                    // 先頭を `start` だけ進めて、中身が端をまたぐようにする。
                    let filler = vec![0xEEu8; start.min(capacity)];
                    queue.extend_within(&filler).unwrap();
                    let mut skipped = [0u8; 8];
                    assert_eq!(queue.drain_into(&mut skipped[..filler.len()]), filler.len());
                    let values: Vec<u8> = (0..len).map(|at| u8::try_from(at).unwrap() + 1).collect();
                    queue.extend_within(&values).unwrap();
                    let mut out = vec![0u8; room];
                    let moved = queue.drain_into(&mut out);
                    let expected = len.min(room);
                    assert_eq!(moved, expected);
                    assert_eq!(out.get(..moved), values.get(..moved));
                    assert!(out.iter().skip(moved).all(|byte| *byte == 0), "写した数の後ろを書き換えた");
                    assert_eq!(queue.iter().copied().collect::<Vec<u8>>(), values.get(moved..).unwrap().to_vec());
                    assert_eq!(queue.capacity(), capacity, "取り出しで確保が変わった");
                }
            }
        }
    }

    /// 待機列の使い方: 前もって容量を取り、末尾へ足し、先頭か途中から外す。どの順で外しても、残りは
    /// 足した順のままで、外した後に容量を取り直さなくても、外した数だけ確保せずに足せる。
    #[test]
    fn a_queue_keeps_its_order_when_the_front_and_the_middle_leave() {
        for leave in 0u32..64 {
            let mut queue: Queue<u32> = Queue::new();
            let mut model: Vec<u32> = Vec::new();
            for value in 0..6 {
                queue.reserve(1).unwrap();
                queue.push_reserved(value, Invariant::WaitOnce).unwrap();
                model.push(value);
            }
            // `leave` の各ビットが立っている値を、先頭から順に外す。
            for value in 0..6 {
                if leave & (1 << value) != 0 {
                    assert_eq!(queue.remove_first(|item| *item == value), Some(value));
                    model.retain(|item| *item != value);
                }
            }
            assert_eq!(queue.iter().copied().collect::<Vec<u32>>(), model);
            let capacity = queue.capacity();
            for value in 0..6usize.saturating_sub(model.len()) {
                queue.push_reserved(u32::try_from(value).unwrap() + 10, Invariant::WaitOnce).unwrap();
            }
            assert_eq!(queue.capacity(), capacity, "外した分は確保せずに足せる");
        }
        let mut empty: Queue<u32> = Queue::new();
        assert_eq!(empty.push_reserved(1, Invariant::WaitOnce), Err(Error::Broken(Invariant::WaitOnce)));
        assert!(empty.is_empty());
    }
}
