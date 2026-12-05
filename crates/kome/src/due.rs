//! 期限の列: 最も早い期限を、期限の数によらない手数で見るヒープ。
//!
//! 列は、(時刻, 登録順) が最も小さいものが先頭に来るヒープである。先頭を見るのは一手、
//! 出し入れは列の長さの対数の手数で済む。期限を持つ待機とタイマは、列の中の自分の位置
//! ([`Booking::place`]) を持つので、名指しの取り外しも探さない。整列済みの列では、入れるたびの
//! 詰め直しと、外すたびの線形の探索と、`advance` が先頭を一つずつ抜く手数が期限の数に比例していた
//! (自前レビュー 538391c P1)。

use crate::error::{Error, Invariant};
use crate::heap::{self, Ordered};
use crate::id::{Arena, kind};
use crate::kernel::{Due, DueEntry, Kernel};
use crate::thread::{Run, Thread};
use crate::time::Instant;
use crate::timer::Timer;

const BROKEN: Error = Error::Broken(Invariant::TimeOrder);

/// 期限を持つものが覚えている、期限の列の項目: 時刻、登録順、列の中の位置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Booking {
    pub(crate) at: Instant,
    pub(crate) seq: u64,
    /// 列の中の位置。列が並べ直すたびに書き換える。
    pub(crate) place: usize,
}

impl DueEntry {
    /// `other` より先に期限が来るか。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: (時刻, 登録順) が `other` より小さいときちょうど真 @test(the_deadline_heap_keeps_every_booking_at_its_place)
    #[inline(always)]
    pub(crate) fn before(&self, other: &DueEntry) -> bool {
        (self.at, self.seq) < (other.at, other.seq)
    }
}

impl Ordered for DueEntry {
    const BROKEN: Error = BROKEN;

    #[inline(always)]
    fn precedes(&self, other: &DueEntry) -> bool {
        self.before(other)
    }
}

impl Kernel {
    /// 期限の列に一つ分の席を取る。[`Kernel::due_insert`] は確保しないので、入れる操作が状態を変える前に呼ぶ。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 席が取れなければ `Exhausted(..)` @test(limits_are_refusals)
    /// - 後: 一つを確保なしで入れられる。中身は変えない
    /// - 変える: self.due @capacity
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列の中身は変わらない @inv(TIME-1)
    pub(crate) fn due_reserve(&mut self) -> Result<(), Error> {
        self.due.reserve(1)
    }

    /// 期限の列へ入れる。入れる前に、持ち主の記録の位置を列の末尾 (`self.due.len()`) にしておく。
    ///
    /// # 契約
    /// - 前: 期限の列の席は確保してあり、`what` の持ち主は (`at`, `seq`) の記録を持つ @caller
    /// - 拒む: 席が無いか持ち主の記録が無ければ `Broken(TimeOrder)`
    /// - 後: 列に入り、ヒープの順序と持ち主の位置の記録が保たれる @test(same_instant_deadlines_fire_in_registration_order) @test(the_deadline_heap_keeps_every_booking_at_its_place)
    /// - 変える: self.due, self.timers, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列はヒープの順序で、持ち主の位置の記録と一致する @inv(TIME-1)
    pub(crate) fn due_insert(&mut self, at: Instant, seq: u64, what: Due) -> Result<(), Error> {
        let place = self.due.len();
        self.due.push_within(DueEntry { at, seq, what }).map_err(|_| BROKEN)?;
        self.due_place(place)
    }

    /// 期限の列から、持ち主が覚えている項目を外す。確保しない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `booking` の位置の項目が (`booking`, `what`) と一致しなければ `Broken(TimeOrder)` @test(a_deadline_record_that_disagrees_is_an_internal_fault)
    /// - 後: その項目が外れ、残りはヒープの順序と位置の記録を保つ。確保しない @test(the_deadline_heap_keeps_every_booking_at_its_place)
    /// - 変える: self.due, self.timers, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列はヒープの順序で、持ち主の位置の記録と一致する @inv(TIME-1)
    pub(crate) fn due_remove(&mut self, booking: Booking, what: Due) -> Result<(), Error> {
        let found = self.due.get(booking.place).ok_or(BROKEN)?;
        if found.at != booking.at || found.seq != booking.seq || found.what != what {
            return Err(BROKEN);
        }
        self.due_take(booking.place).map(|_| ())
    }

    /// 期限の列の先頭を外して返す。列が空なら `None`。確保しない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 列が食い違えば `Broken(TimeOrder)`
    /// - 後: 最も早い期限を外して返す。残りはヒープの順序と位置の記録を保つ @test(same_instant_deadlines_fire_in_registration_order)
    /// - 変える: self.due, self.timers, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列はヒープの順序 @inv(TIME-1)
    pub(crate) fn due_pop(&mut self) -> Result<Option<DueEntry>, Error> {
        if self.due.is_empty() {
            return Ok(None);
        }
        self.due_take(0).map(Some)
    }

    /// 最も早い期限の項目。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 列が空なら `None`
    /// - 後: 列の先頭 (最も早い期限)。空なら `None` @test(same_instant_deadlines_fire_in_registration_order)
    pub(crate) fn due_first(&self) -> Option<DueEntry> {
        self.due.get(0).copied()
    }

    /// 列の先頭の項目を、同じ持ち主の新しい期限 (`at`, `seq`) に書き換え、正しい位置へ下ろす。確保しない。
    /// 呼ぶ前に、持ち主の記録を (`at`, `seq`) にしておく。
    ///
    /// # 契約
    /// - 前: 新しい期限は先頭の元の期限より後で、持ち主は (`at`, `seq`) の記録を持つ @caller
    /// - 拒む: 列が空か、持ち主の記録が無いか食い違えば `Broken(TimeOrder)`
    /// - 後: 先頭にあった項目が新しい期限で列に入り、ヒープの順序と位置の記録が保たれる @test(the_deadline_heap_keeps_every_booking_at_its_place)
    /// - 変える: self.due, self.timers, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列はヒープの順序 @inv(TIME-1)
    pub(crate) fn due_move_first(&mut self, at: Instant, seq: u64) -> Result<(), Error> {
        let first = self.due.get_mut(0).ok_or(BROKEN)?;
        first.at = at;
        first.seq = seq;
        // 先頭より上は無いので、下ろすだけになる。
        self.due_place(0)
    }

    /// `at` の項目を、ヒープの順序を保つ位置へ動かし、動いた項目の持ち主へ位置を記録する。
    ///
    /// # 契約
    /// - 前: `at` の項目のほかはヒープの順序を保っている
    /// - 拒む: `at` が列の外か、持ち主の記録が無ければ `Broken(TimeOrder)`
    /// - 後: 列全体がヒープの順序で、動いた項目の持ち主の位置の記録が正しい
    /// - 変える: self.due, self.timers, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列はヒープの順序 @inv(TIME-1)
    // 呼ぶ側へ展開させない。出し入れの各所へ展開すると、タイマを仕掛け直す道の命令の数が 2 割増えた
    // (bench-counts の「列の中ほどのタイマを仕掛け直す」が 235 → 283)。
    #[inline(never)]
    fn due_place(&mut self, at: usize) -> Result<(), Error> {
        heap::place(&mut self.due, at, &mut |entry, at| due_seat(&mut self.timers, &mut self.threads, entry, at))
    }

    /// 列の `at` の項目を外して返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `at` が列の外なら `Broken(TimeOrder)`
    /// - 後: `at` の項目を外して返し、末尾から埋めた項目を正しい位置へ動かす
    /// - 変える: self.due, self.timers, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列はヒープの順序 @inv(TIME-1)
    fn due_take(&mut self, at: usize) -> Result<DueEntry, Error> {
        let (gone, refill) = heap::detach(&mut self.due, at)?;
        if let Some(at) = refill {
            self.due_place(at)?;
        }
        Ok(gone)
    }

    /// 順序を崩した列の全体を、ヒープの順序に並べ直し、全ての項目の位置を持ち主に記録する
    /// ([`Kernel::coast`] が、まとめて進めたタイマの期限を書き換えた後に呼ぶ)。手数は列の長さに比例する。
    ///
    /// # 契約
    /// - 前: 列の項目は、持ち主 (待機かタイマ) の覚えている時刻・登録順と一対一に合っている (位置は問わない)
    /// - 拒む: 持ち主の記録が無いか食い違えば `Broken(TimeOrder)`
    /// - 後: 列全体がヒープの順序で、全ての持ち主の位置の記録が正しい
    /// - 変える: self.due, self.timers, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列はヒープの順序 @inv(TIME-1)
    pub(crate) fn due_rebuild(&mut self) -> Result<(), Error> {
        heap::rebuild(&mut self.due, &mut |entry, at| due_seat(&mut self.timers, &mut self.threads, entry, at))
    }
}

/// 列の項目 `entry` が `at` へ動いたとき、その持ち主へ位置を記録する。
///
/// # 契約
/// - 前: なし
/// - 拒む: 持ち主に一致する記録が無ければ `Broken(TimeOrder)`
/// - 後: 持ち主の位置の記録が `at`
/// - 変える: timers, threads
/// - 失敗: 何も変えない
/// - 不変: 持ち主の位置の記録が列と一致する @inv(TIME-1)
#[inline(always)]
fn due_seat(timers: &mut Arena<kind::Timer, Timer>, threads: &mut Arena<kind::Thread, Thread>, entry: DueEntry, at: usize) -> Result<(), Error> {
    // 持ち主の記録への参照を、Option の組み合わせ (map / and_then) で作らずに一段ずつ引く。組み合わせで作った
    // 可変の参照へ書くと、Flux が内部エラーで止まる (2026-12-03 の CI。docs/flux.md の表)。
    match entry.what {
        Due::Timer(timer) => {
            let Some(timer) = timers.get_mut(timer) else { return Err(BROKEN) };
            let Some(armed) = timer.armed.as_mut() else { return Err(BROKEN) };
            seat(&mut armed.booking, entry, at)
        }
        Due::Wait(thread) => {
            let Some(thread) = threads.get_mut(thread) else { return Err(BROKEN) };
            let wait = match &mut thread.run {
                Run::Blocked(wait) => wait,
                Run::Ready | Run::Running { .. } | Run::Servicing => return Err(BROKEN),
            };
            let Some(booking) = wait.due.as_mut() else { return Err(BROKEN) };
            seat(booking, entry, at)
        }
    }
}

/// 持ち主の記録 `booking` が列の項目 `entry` のものなら、位置を `at` にする。
///
/// # 契約
/// - 前: なし
/// - 拒む: 記録の時刻か登録順が `entry` と違えば `Broken(TimeOrder)`
/// - 後: 記録の位置が `at`
/// - 変える: booking
/// - 失敗: 何も変えない
fn seat(booking: &mut Booking, entry: DueEntry, at: usize) -> Result<(), Error> {
    if booking.at != entry.at || booking.seq != entry.seq {
        return Err(BROKEN);
    }
    booking.place = at;
    Ok(())
}
