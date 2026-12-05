//! 位置を覚える二分ヒープの手順。実行待ちの列 (runq.rs) と期限の列 (due.rs) は、同じこの手順で
//! 出し入れする。列の項目は [`Ordered`] で比べ、項目が動くたびに `seat` で持ち主へ新しい位置を知らせる。
//!
//! 二つの列はそれぞれ同じ形の手順を持っていた。手順を一つにして、Kani が小さな列の全ての形と順序で
//! ヒープの順序と位置の記録が保たれることを示す (proofs.rs、台帳 RUN-2 と TIME-1。自前レビュー 282563c §R9)。
//! 繰り返しは木の深さで必ず止まる形 (`for _ in 0..usize::BITS`) で書く。

use crate::error::Error;
use crate::store::List;

/// 列の項目の順序。
pub(crate) trait Ordered: Copy {
    /// 列か持ち主の記録が食い違ったときの、内部の障害。
    const BROKEN: Error;

    /// # 契約
    /// - 前: なし
    /// - 後: `self` を `other` より先に置くか。どの二つにも順序が付き、推移的で、自分より先ではない (狭義の全順序)
    fn precedes(&self, other: &Self) -> bool;
}

/// 数そのものを項目とする列 (小さい数が先)。Kani の証明 (proofs.rs) と、手順の差分試験が使う小さな項目:
/// 上位の桁を順位、下位の桁を持ち主の番号にすると、どの二つも異なり、狭義の全順序になる。
impl Ordered for u16 {
    const BROKEN: Error = Error::Broken(crate::error::Invariant::RunQueue);

    fn precedes(&self, other: &u16) -> bool {
        self < other
    }
}

/// 列の `a` の項目を `b` の項目より先に置くか。
///
/// # 契約
/// - 前: なし
/// - 拒む: どちらかが列の外なら `Broken(..)` (`T::BROKEN`)
/// - 後: `a` の項目を `b` の項目より先に置くか
#[inline(always)]
fn ahead<T: Ordered>(items: &List<T>, a: usize, b: usize) -> Result<bool, Error> {
    let a = items.get(a).ok_or(T::BROKEN)?;
    let b = items.get(b).ok_or(T::BROKEN)?;
    Ok(a.precedes(b))
}

/// `at` の項目の持ち主へ、位置 `at` を知らせる。
///
/// # 契約
/// - 前: なし
/// - 拒む: `at` が列の外か、`seat` が拒めば `Broken(..)` (`T::BROKEN`、または `seat` の誤り)
/// - 後: `seat` が `at` の項目と位置 `at` で一度呼ばれた
/// - 変える: seat
/// - 失敗: 変えうる seat — `seat` 自身が失敗したときの、`seat` の状態 (列が食い違えば、`seat` を呼ぶ前に抜ける)
#[inline(always)]
fn tell<T: Ordered>(items: &List<T>, at: usize, seat: &mut impl FnMut(T, usize) -> Result<(), Error>) -> Result<(), Error> {
    let item = *items.get(at).ok_or(T::BROKEN)?;
    seat(item, at)
}

/// `at` の項目を、親より先でなくなるまで上へ動かす。入れ替わって下りた項目の位置を知らせ、止まった位置を返す
/// (その位置は知らせない)。
///
/// # 契約
/// - 前: `at` の項目のほかはヒープの順序を保っている
/// - 拒む: 列か持ち主の記録が食い違えば `Broken(..)`
/// - 後: 上へ動いた項目の止まった位置。下りた項目の持ち主は新しい位置を知る
/// - 変える: items, seat
/// - 失敗: 何も変えない
/// - 不変: ヒープの順序 @inv(RUN-2) @inv(TIME-1)
#[inline(always)]
fn rise<T: Ordered>(items: &mut List<T>, mut at: usize, seat: &mut impl FnMut(T, usize) -> Result<(), Error>) -> Result<usize, Error> {
    // 木の深さは usize のビット数を超えない。
    for _ in 0..usize::BITS {
        let Some(parent) = at.checked_sub(1).map(|below| below >> 1) else { break };
        if !ahead(items, at, parent)? {
            break;
        }
        items.swap(at, parent).ok_or(T::BROKEN)?;
        tell(items, at, seat)?;
        at = parent;
    }
    Ok(at)
}

/// `at` の項目を、子より後でなくなるまで下へ動かす。入れ替わって上がった項目の位置を知らせ、止まった位置を返す
/// (その位置は知らせない)。
///
/// # 契約
/// - 前: `at` の下の二つの部分木はヒープの順序を保っている
/// - 拒む: 列か持ち主の記録が食い違えば `Broken(..)`
/// - 後: `at` から下がヒープの順序で、上がった項目の持ち主は新しい位置を知る。下ろした項目が止まった位置を返す @kani(a_heap_keeps_its_order_and_every_seat)
/// - 変える: items, seat
/// - 失敗: 何も変えない
/// - 不変: ヒープの順序 @inv(RUN-2) @inv(TIME-1)
// 呼ぶ側の中へ必ず展開させる。関数として呼ぶと、タイマを仕掛け直す道の命令の数が 2 割近く増えた
// (bench-counts の「列の中ほどのタイマを仕掛け直す」が 235 → 278)。
#[inline(always)]
fn sink<T: Ordered>(items: &mut List<T>, mut at: usize, seat: &mut impl FnMut(T, usize) -> Result<(), Error>) -> Result<usize, Error> {
    for _ in 0..usize::BITS {
        let left = at.saturating_mul(2).saturating_add(1);
        let right = left.saturating_add(1);
        let mut first = at;
        if left < items.len() && ahead(items, left, first)? {
            first = left;
        }
        if right < items.len() && ahead(items, right, first)? {
            first = right;
        }
        if first == at {
            break;
        }
        items.swap(at, first).ok_or(T::BROKEN)?;
        tell(items, at, seat)?;
        at = first;
    }
    Ok(at)
}

/// `at` の項目を、ヒープの順序を保つ位置へ動かし、動いた全ての項目の持ち主へ新しい位置を知らせる。
///
/// # 契約
/// - 前: `at` の項目のほかはヒープの順序を保っている
/// - 拒む: `at` が列の外か、列か持ち主の記録が食い違えば `Broken(..)`
/// - 後: 列全体がヒープの順序で、動いた項目と `at` の項目の持ち主が新しい位置を知る @kani(a_heap_keeps_its_order_and_every_seat)
/// - 変える: items, seat
/// - 失敗: 何も変えない
/// - 不変: ヒープの順序 @inv(RUN-2) @inv(TIME-1)
#[inline(always)]
pub(crate) fn place<T: Ordered>(items: &mut List<T>, at: usize, seat: &mut impl FnMut(T, usize) -> Result<(), Error>) -> Result<(), Error> {
    let at = rise(items, at, seat)?;
    let at = sink(items, at, seat)?;
    tell(items, at, seat)
}

/// `at` の項目を末尾の項目と入れ替えて外し、返す。末尾の項目が `at` へ来たなら、その位置も返す (呼ぶ側が
/// [`place`] でヒープの順序へ戻す。並べ直しを呼ぶ側の一つの関数に置くと、出し入れの各所へ展開されず、
/// 命令の数が元の二つの列の手順と変わらない)。
///
/// # 契約
/// - 前: なし
/// - 拒む: `at` が列の外なら `Broken(..)` (`T::BROKEN`)
/// - 後: 外した項目と、末尾から埋めた位置 (埋めなければ `None`)。埋めた位置のほかはヒープの順序を保つ @kani(a_heap_keeps_its_order_and_every_seat)
/// - 変える: items
/// - 失敗: 何も変えない
/// - 不変: ヒープの順序 (埋めた位置を除く) @inv(RUN-2) @inv(TIME-1)
#[inline(always)]
pub(crate) fn detach<T: Ordered>(items: &mut List<T>, at: usize) -> Result<(T, Option<usize>), Error> {
    let last = items.len().checked_sub(1).ok_or(T::BROKEN)?;
    items.swap(at, last).ok_or(T::BROKEN)?;
    let gone = items.pop().ok_or(T::BROKEN)?;
    Ok((gone, (at < last).then_some(at)))
}

/// 順序を崩した列の全体をヒープの順序に並べ直し、全ての項目の持ち主へ位置を知らせる。手数は列の長さに比例する。
///
/// # 契約
/// - 前: なし
/// - 拒む: 持ち主の記録が食い違えば `Broken(..)`
/// - 後: 列全体がヒープの順序で、全ての項目の持ち主が位置を知る @kani(rebuilding_puts_any_order_into_a_heap)
/// - 変える: items, seat
/// - 失敗: 何も変えない
/// - 不変: ヒープの順序 @inv(RUN-2) @inv(TIME-1)
pub(crate) fn rebuild<T: Ordered>(items: &mut List<T>, seat: &mut impl FnMut(T, usize) -> Result<(), Error>) -> Result<(), Error> {
    let len = items.len();
    // 葉でない最後の項目から先頭へ、順に下ろす。
    let mut parents = len >> 1;
    while let Some(at) = parents.checked_sub(1) {
        sink(items, at, seat)?;
        parents = at;
    }
    // 全ての項目の位置を知らせる (一度も入れ替わらなかった項目も)。
    let mut at = 0usize;
    while at < len {
        tell(items, at, seat)?;
        at = at.saturating_add(1);
    }
    Ok(())
}
