//! 仮想時刻、期限、タイマ。
//!
//! kome は時計を読まない。[`Kernel::advance`] が渡された時刻まで、期限の来た待機と
//! タイマを (時刻, 登録順) の順に一つずつ処理する。ホストは [`Kernel::next_deadline`]
//! を見て次に起こす時刻を決める。試験は実時間を待たず、次の期限へ時刻を進める。
//!
//! タイマは待機可能な資源に結び付き、期限が来るとその数を 1 増やす (上限で止まる)。
//! 周期の下限は [`crate::Limits::min_period`] である。
//!
//! 時刻を大きく進めると、周期タイマは過ぎた回数だけ通知する。通知を間引いたりはしない。待機の起床の
//! 順序と、消費する資源の数が変わってしまうからである。ただし、ある周期で起きる待機が一つも無ければ、
//! それ以後の周期は数を足すだけなので、残りの周期を一度に足す (結果は一周期ずつと同じ。自前レビュー
//! 538391c S4)。同じ時刻・同じ周期のタイマは組にして一緒に追いつく (レビュー 3d324ba §4)。
//!
//! 手数が過ぎた周期の数によらないのは、追いつく間に他の期限が挟まらないときである: 周期タイマが一つだけ
//! のとき、または同じ時刻・同じ周期のタイマだけのとき。位相のずれた (時刻の違う) 周期タイマや期限つきの
//! 待機が交互に来る間は、それらの期限ごとに一つずつ処理するので、手数はその間に来る期限の数に比例する。
//! そのときも、一度の `advance` の仕事は目安 ([`crate::Limits::advance_batch`]) で区切られる。
//!
//! 一度の `advance` が期限の列から取り出す数には目安 ([`crate::Limits::advance_batch`]) がある。
//! `advance` は目安の数を取り出したところで返り、どこまで進んだかと、まだ残っているかを返す
//! ([`Advanced`])。呼び出し側は、残っている間、同じ時刻でもう一度呼ぶ。

use crate::due::Booking;
use crate::error::{Error, Invariant, Refusal, Resource};
use crate::id::{ObjectId, ProcessId, TimerId};
use crate::kernel::{Due, DueEntry, Kernel};
use crate::process::Metered;
use crate::store::plain_try_clone;
use crate::time::{Instant, Period};
use crate::wait::WaitOutcome;

/// [`Kernel::advance`] の結果。
#[must_use = "more() が真なら、まだ期限が残っている。同じ時刻でもう一度 advance を呼ぶ"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Advanced {
    fired: u32,
    taken: u32,
    reached: Instant,
    more: bool,
}

impl Advanced {
    /// この呼び出しで処理した期限の数 (周期タイマの過ぎた周期は一周期ずつ数える。`u32` を超えれば `u32::MAX`)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: この呼び出しで処理した期限の数 @test(deadlines_of_one_instant_are_never_split) @test(catching_up_a_timer_set_in_the_past_takes_one_step)
    #[must_use]
    pub const fn fired(&self) -> u32 {
        self.fired
    }

    /// この呼び出しが期限の列から取り出した項目の数。目安 ([`crate::Limits::advance_batch`]) はこの数に掛かる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 取り出した項目の数 @test(splitting_an_advance_changes_no_outcome)
    #[must_use]
    pub const fn taken(&self) -> u32 {
        self.taken
    }

    /// 進んだ先の仮想時刻。[`Advanced::more`] が偽なら、渡した時刻と同じ。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 進んだ先の仮想時刻。`more` が偽なら渡した時刻 @test(catching_up_a_timer_set_in_the_past_takes_one_step)
    #[must_use]
    pub const fn reached(&self) -> Instant {
        self.reached
    }

    /// 渡した時刻までに処理する期限が、まだ残っているか。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 渡した時刻までの期限がまだ残っているときちょうど真 @test(splitting_an_advance_changes_no_outcome)
    #[must_use]
    pub const fn more(&self) -> bool {
        self.more
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Armed {
    pub(crate) booking: Booking,
    pub(crate) period: Option<Period>,
}

plain_try_clone!(Timer);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Timer {
    pub(crate) process: ProcessId,
    pub(crate) object: ObjectId,
    pub(crate) armed: Option<Armed>,
    /// 同じ時刻・同じ周期でまとめて通知する組の、次のタイマ ([`Kernel::fire`] の中だけ使う。操作の後は `None`)。
    pub(crate) chain: Option<TimerId>,
}

impl Kernel {
    /// `object` へ通知するタイマを、止まった状態で作る。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が生きていなければ `Stale`/`Foreign`、終了中なら `Refused`。`process` のタイマの数が割り当てに達していれば `Exhausted(Timers)` @test(a_quota_bounds_the_timers_and_bytes_a_process_creates)。`object` が生きていないか kome が数を決める資源なら拒み、`process` が `object` を保持していなければ `Refused(NotHeld)` @test(only_a_holder_may_name_a_resource)、固定の数が溢れれば `Exhausted(Pins)`。表が尽きれば `Exhausted(..)` @test(limits_are_refusals)
    /// - 後: `object` を固定した、止まったタイマを返す @test(periodic_timer_refires_and_stops_when_disarmed)
    /// - 変える: self.timers, self.objects, self.processes
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: なし
    /// - 不変: タイマの通知先は破棄されない @inv(OBJ-1)
    pub fn create_timer(&mut self, process: ProcessId, object: ObjectId) -> Result<TimerId, Error> {
        let before = self.alive(process)?.charged.timers;
        let charged = before.checked_add(1);
        self.can_notify(process, object, 1)?;
        let charged = charged.ok_or(Error::Exhausted(Resource::Timers))?;
        self.ceiling(process, Metered::Timers).admit(u64::from(before), u64::from(charged), Resource::Timers)?;
        self.timers.reserve()?;
        let timer = self.timers.insert_reserved(Timer { process, object, armed: None, chain: None })?;
        self.pin(object)?;
        self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?.charged.timers = charged;
        Ok(timer)
    }

    /// タイマを `at` に設定する。`period` があれば、以後その間隔で繰り返す。
    /// 周期は 0 にできず ([`Period`])、[`crate::Limits::min_period`] より短ければ拒否する。
    /// 設定済みなら置き換える。`at` が現在以前なら、次の [`Kernel::advance`] で通知する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `timer` が生きていなければ `Stale`/`Foreign`、周期が `min_period` より短ければ `Refused(PeriodTooShort)`。期限の列の席が取れなければ `Exhausted(..)` @test(periodic_timer_refires_and_stops_when_disarmed)
    /// - 後: 前の設定を外し、`at` と新しい登録順で期限の列へ入る。`at` が現在以前なら次の `advance` で通知する @test(a_timer_set_in_the_past_fires_at_the_current_time) @test(periodic_timer_refires_and_stops_when_disarmed)
    /// - 変える: self.timers, self.due, self.seq, self.threads
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 同じ時刻の期限は設定した順に来る @test(same_instant_deadlines_fire_in_registration_order)
    /// - 不変: 期限の列は (時刻, 登録順) の順で、タイマと一対一 @inv(TIME-1)
    pub fn arm_timer(&mut self, timer: TimerId, at: Instant, period: Option<Period>) -> Result<(), Error> {
        let entry = self.timers.find(timer, &self.lineage)?;
        if period.is_some_and(|period| period < self.limits.min_period()) {
            return Err(Error::Refused(Refusal::PeriodTooShort));
        }
        let previous = entry.armed;
        self.due_reserve()?;
        if let Some(armed) = previous {
            self.due_remove(armed.booking, Due::Timer(timer))?;
        }
        let seq = self.next_seq();
        let booking = Booking { at, seq, place: self.due.len() };
        self.timers.get_mut(timer).ok_or(Error::Broken(Invariant::TimeOrder))?.armed = Some(Armed { booking, period });
        self.due_insert(at, seq, Due::Timer(timer))
    }

    /// タイマを止める。設定されていたかを返す。既に増やした数は戻さない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `timer` が生きていなければ `Stale`/`Foreign`
    /// - 後: 設定されていたかを返し、期限の列から外れる。増やした数は戻さない @test(periodic_timer_refires_and_stops_when_disarmed)
    /// - 変える: self.timers, self.due, self.threads
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 止めた後は通知しない @test(periodic_timer_refires_and_stops_when_disarmed)
    /// - 不変: 期限の列はタイマと一対一 @inv(TIME-1)
    pub fn disarm_timer(&mut self, timer: TimerId) -> Result<bool, Error> {
        let entry = self.timers.find_mut(timer, &self.lineage)?;
        let Some(armed) = entry.armed else { return Ok(false) };
        self.due_remove(armed.booking, Due::Timer(timer))?;
        self.timers.get_mut(timer).ok_or(Error::Broken(Invariant::TimeOrder))?.armed = None;
        Ok(true)
    }

    /// タイマを破棄する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `timer` が生きていなければ `Stale`/`Foreign` @test(periodic_timer_refires_and_stops_when_disarmed)
    /// - 後: タイマが消え、期限の列から外れ、通知先の固定が外れる。固定も保持も無くなった資源は破棄される @test(periodic_timer_refires_and_stops_when_disarmed)
    /// - 変える: self.timers, self.due, self.objects, self.effects, self.processes, self.threads
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: なし
    /// - 不変: 期限の列はタイマと一対一で、固定は実際の固定者の数と一致する @inv(TIME-1) @inv(OBJ-1) @inv(FX-1)
    pub fn drop_timer(&mut self, timer: TimerId) -> Result<(), Error> {
        let entry = self.timers.take(timer, &self.lineage)?;
        if let Some(armed) = entry.armed {
            self.due_remove(armed.booking, Due::Timer(timer))?;
        }
        // タイマはプロセスが表から消える前に全て消える (drop_timers_of)。作ったプロセスは必ずある。
        let maker = self.processes.get_mut(entry.process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        maker.charged.timers = maker.charged.timers.checked_sub(1).ok_or(Error::Broken(Invariant::TimeOrder))?;
        self.unpin(entry.object)
    }

    /// 仮想時刻を `to` へ進め、期限の来た待機とタイマを (時刻, 登録順) の順に処理する。
    ///
    /// 周期タイマが何周期も過ぎていれば、他の期限より前に来る周期を一度の取り出しでまとめて処理する
    /// (結果は一周期ずつ処理したのと同じ。[`Kernel::fire`])。
    ///
    /// 列から取り出した数が [`crate::Limits::advance_batch`] に達したら、同じ時刻の期限を処理し終えた
    /// ところで返る。そのとき時刻は最後に処理した期限の時刻までしか進まず (過去の時刻に設定された
    /// タイマの分を処理している間は現在のまま)、[`Advanced::more`] が
    /// 真になる。残りは、同じ `to` でもう一度呼ぶと続きから処理する。
    ///
    /// 一度の呼び出しが列から取り出す数は、目安の数に、一つの時刻に並ぶ期限の数 (待機とタイマの数以下) を
    /// 足した数を超えない。待機の期限一つの仕事は、起きる待機の数と列の長さの対数に比例する。タイマの組
    /// (同じ時刻・同じ周期で並ぶタイマ。[`Kernel::fire`]) 一つの仕事は、組の大きさ × (待機を起こした周期の数 + 1)
    /// と列の長さの対数に比例し、他の期限に挟まれずに過ぎた周期の数によらない。他の期限と交互に来る周期は、
    /// 一つずつ取り出す (列から取り出す数に数え、目安で区切る)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `to` が現在より前なら `Refused(TimeReversed)` @test(a_wait_times_out_exactly_once_at_its_deadline)
    /// - 後: `to` までの期限を (時刻, 登録順) の順に処理する。待機は時間切れで確定し、タイマは通知して周期があれば次回を登録する。目安の数に達したら同じ時刻を処理し終えて `more` を真で返し、そうでなければ時刻が `to` になる @test(splitting_an_advance_changes_no_outcome) @test(a_long_jump_returns_after_a_bounded_amount_of_work) @test(a_period_that_leaves_the_time_range_stops_the_timer) @kani(a_period_moves_the_deadline_forward)
    /// - 変える: self.now, self.due, self.seq, self.timers, self.threads, self.objects, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 時刻は減らず、同じ時刻の期限は一度の呼び出しの中で全て処理する @test(deadlines_of_one_instant_are_never_split) @test(same_instant_deadlines_fire_in_registration_order)
    /// - 不変: 期限の列は (時刻, 登録順) の順で、成立した待機を残さない @inv(TIME-1) @inv(WAIT-1) @inv(WAIT-2) @inv(FX-1)
    pub fn advance(&mut self, to: Instant) -> Result<Advanced, Error> {
        if to < self.now {
            return Err(Error::Refused(Refusal::TimeReversed));
        }
        let batch = self.limits.advance_batch().get();
        let (mut fired, mut taken) = (0u32, 0u32);
        // 直前に処理した期限の時刻 (設定された時刻。過去に設定されたタイマでは現在より前になる)。
        let mut last: Option<Instant> = None;
        while let Some(entry) = self.due_first().filter(|entry| entry.at <= to) {
            // 区切ってよいのは、次の期限の時刻が直前に処理した期限と違うときだけである。同じ時刻の
            // 途中で区切ると、同時に期限が来た待機の一部だけを起こして返ることになる。周期は 0 で
            // ないので、一つのタイマが同じ時刻に並び続けることはない。
            if taken >= batch && last != Some(entry.at) {
                return Ok(Advanced { fired, taken, reached: self.now, more: true });
            }
            taken = taken.saturating_add(1);
            // 先頭を外せなければ同じ期限を繰り返すことになるので、内部の障害として止める。
            if self.due_pop()? != Some(entry) {
                return Err(Error::Broken(Invariant::TimeOrder));
            }
            // 過去の時刻に設定されたタイマは、現在の時刻で通知する。
            self.now = self.now.max(entry.at);
            match entry.what {
                Due::Wait(thread) => {
                    last = Some(entry.at);
                    fired = fired.saturating_add(1);
                    // 期限の列からは外し終えているので、待機の側の記録を消してから確定する。
                    let waiter = self.threads.get_mut(thread).ok_or(Error::Broken(Invariant::TimeOrder))?;
                    match &mut waiter.run {
                        crate::thread::Run::Blocked(wait) if wait.due.is_some_and(|due| due.at == entry.at && due.seq == entry.seq) => wait.due = None,
                        crate::thread::Run::Blocked(_)
                        | crate::thread::Run::Ready
                        | crate::thread::Run::Running { .. }
                        | crate::thread::Run::Servicing => return Err(Error::Broken(Invariant::TimeOrder)),
                    }
                    self.finish_wait(thread, WaitOutcome::TimedOut)?;
                }
                Due::Timer(timer) => {
                    let Fired { periods, at, joined } = self.fire(timer, entry, to)?;
                    last = Some(at);
                    taken = taken.saturating_add(joined);
                    fired = fired.saturating_add(u32::try_from(periods).unwrap_or(u32::MAX));
                }
            }
        }
        self.now = to;
        Ok(Advanced { fired, taken, reached: to, more: false })
    }

    /// 最も早い期限。無ければ `None`。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 期限が無ければ `None`
    /// - 後: 最も早い期限の時刻 @test(same_instant_deadlines_fire_in_registration_order)
    /// - 順序: なし
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.due.get(0).map(|entry| entry.at)
    }

    /// 期限の来たタイマを通知する。周期タイマが `to` までに何周期も過ぎていれば (過去の時刻に設定したか、
    /// 時刻を大きく進めた)、他の期限より前に来る周期を、この一度の呼び出しでまとめて処理する。
    ///
    /// 期限の列の先頭に、同じ時刻・同じ周期のタイマが続いて並んでいれば (待機の期限も他の周期のタイマも
    /// 間に挟まない)、それらも列から外して一つの組にする。一周期ずつ処理すると、組のタイマは毎周期
    /// 同じ順で並び直し、その間に他の期限は入らないからである (レビュー 3d324ba §4)。組は周期ごとに
    /// 登録順に通知する。
    ///
    /// 結果は一周期ずつ処理したのと同じである。一周期ごとに組の各タイマが数を一つ増やして待機を確定し、
    /// ある周期で組のどの通知でも起きた待機が一つも無ければ、それ以後の周期でも起きる待機は無い (成立は
    /// 数が 0 でないかだけで決まり、組の資源の数は既に 0 でない。その周期の中で後から通知した資源の待機も、
    /// その通知で確かめ直している。他の資源の数も、待機の登録も、この間は変わらない)。そこから先の周期は、
    /// 組の各資源へ数を残りの周期の数だけ (上限で止めて) 一度に足す。手数は、組の大きさ × (待機を起こした
    /// 周期の数 + 1) と、周期の数を割り算で出す一手で、過ぎた周期の数によらない。位相のずれた (時刻の違う)
    /// 周期タイマは組にならないので、それらが交互に来る間は周期ごとに一つずつ処理する。
    ///
    /// # 契約
    /// - 前: `entry` は期限の列の先頭から外したばかりの `timer` の期限で、`entry.at <= to`
    /// - 拒む: `timer` や組に加えるタイマが無いか、設定が列の項目と食い違えば `Broken(TimeOrder)`。他は呼んだ関数の `Broken`
    /// - 後: 組の各タイマについて、他の期限より前で `to` までに来る周期をすべて処理し、組全体で処理した周期の数、最後の周期の時刻、組に加えて列から外した数を返す。周期があり次回が表せれば組の順で次回を登録し、なければ止める。通知先の数は処理した周期の数だけ増える (上限で止まる) @test(periodic_timer_refires_and_stops_when_disarmed) @test(a_period_that_leaves_the_time_range_stops_the_timer) @test(catching_up_many_periods_matches_one_period_at_a_time) @test(timers_sharing_an_instant_and_a_period_catch_up_as_one_period_at_a_time) @test(timers_sharing_a_period_catch_up_in_one_step)
    /// - 変える: self.now, self.timers, self.due, self.seq, self.threads, self.objects, self.effects
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列はタイマと一対一で、操作の後は組の印が残らない @inv(TIME-1) @inv(WAIT-2)
    fn fire(&mut self, timer: TimerId, entry: DueEntry, to: Instant) -> Result<Fired, Error> {
        let armed = self.booked(timer, entry)?;
        // 先頭に続く、同じ時刻・同じ周期のタイマを組に加える。組にならない先頭が、まとめて処理してよい範囲を決める
        // (一周期ずつ処理したとき、後から登録する周期は、同じ時刻の他の期限より後になる)。
        let (mut last, mut joined, mut size) = (timer, 0u32, 1u64);
        let bound = loop {
            let head = self.due_first();
            let member = match head {
                Some(found @ DueEntry { what: Due::Timer(next), .. }) if found.at == entry.at => {
                    let joins = self.booked(next, found)?.period == armed.period;
                    joins.then_some(next)
                }
                Some(_) | None => None,
            };
            let Some(next) = member else {
                break match head.filter(|head| head.at <= to) {
                    Some(head) => Bound::Before(head.at),
                    None => Bound::UpTo(to),
                };
            };
            if self.due_pop()? != head {
                return Err(Error::Broken(Invariant::TimeOrder));
            }
            self.timers.get_mut(last).ok_or(Error::Broken(Invariant::TimeOrder))?.chain = Some(next);
            last = next;
            joined = joined.saturating_add(1);
            size = size.saturating_add(1);
        };
        let extra = armed.period.map_or(0, |period| bound.periods_after(entry.at, period));
        let mut at = entry.at;
        let mut left = extra;
        let mut periods = 0u64;
        loop {
            let mut woke = false;
            let mut member = Some(timer);
            while let Some(current) = member {
                let record = self.timers.get(current).ok_or(Error::Broken(Invariant::TimeOrder))?;
                let (object, next) = (record.object, record.chain);
                let waiting = self.objects.get(object).ok_or(Error::Broken(Invariant::TimeOrder))?.waiters.len();
                self.raise(object)?;
                let still = self.objects.get(object).ok_or(Error::Broken(Invariant::TimeOrder))?.waiters.len();
                woke = woke || still != waiting;
                member = next;
            }
            periods = periods.saturating_add(size);
            if left == 0 {
                break;
            }
            let period = armed.period.ok_or(Error::Broken(Invariant::TimeOrder))?.get();
            if !woke {
                // この周期で起きた待機が無い。残りの周期は数を足すだけで、待機も他の資源も変わらない。
                let mut member = Some(timer);
                while let Some(current) = member {
                    let record = self.timers.get(current).ok_or(Error::Broken(Invariant::TimeOrder))?;
                    let (object, next) = (record.object, record.chain);
                    let entry = self.objects.get_mut(object).ok_or(Error::Broken(Invariant::TimeOrder))?;
                    entry.count = entry.count.saturating_add(left).min(entry.max);
                    member = next;
                }
                let span = period.nanos().checked_mul(left).ok_or(Error::Broken(Invariant::TimeOrder))?;
                at = Instant::from_nanos(at.nanos().checked_add(span).ok_or(Error::Broken(Invariant::TimeOrder))?);
                periods = periods.saturating_add(left.saturating_mul(size));
                break;
            }
            at = at.checked_add(period).ok_or(Error::Broken(Invariant::TimeOrder))?;
            self.now = self.now.max(at);
            left = left.saturating_sub(1);
        }
        self.now = self.now.max(at);
        // 周期の次回。周期は 0 でないので、次回は必ず今回より後になる (証明 a_period_moves_the_deadline_forward)。時刻が表現できなくなったら
        // 止まる。組の順で登録し直すので、次の周期も同じ順に並ぶ。列からは組の数だけ外したばかりなので確保しない。
        let next = armed.period.and_then(|period| at.checked_add(period.get()));
        let mut member = Some(timer);
        while let Some(current) = member {
            let record = self.timers.get_mut(current).ok_or(Error::Broken(Invariant::TimeOrder))?;
            member = record.chain.take();
            match next {
                Some(next) => {
                    let seq = self.next_seq();
                    let booking = Booking { at: next, seq, place: self.due.len() };
                    self.timers.get_mut(current).ok_or(Error::Broken(Invariant::TimeOrder))?.armed = Some(Armed { booking, period: armed.period });
                    self.due_insert(next, seq, Due::Timer(current))?;
                }
                None => record.armed = None,
            }
        }
        Ok(Fired { periods, at, joined })
    }

    /// `timer` の設定を、期限の列から外した (または先頭にある) `entry` と照らして返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `timer` が無いか、設定が `entry` の時刻・登録順と食い違えば `Broken(TimeOrder)`
    /// - 後: `timer` の設定 @test(periodic_timer_refires_and_stops_when_disarmed)
    fn booked(&self, timer: TimerId, entry: DueEntry) -> Result<Armed, Error> {
        let record = self.timers.get(timer).ok_or(Error::Broken(Invariant::TimeOrder))?;
        record.armed.filter(|armed| armed.booking.at == entry.at && armed.booking.seq == entry.seq).ok_or(Error::Broken(Invariant::TimeOrder))
    }

    /// 終了するプロセスのタイマをすべて破棄する。
    ///
    /// # 契約
    /// - 前: `process` は終了している
    /// - 拒む: タイマを破棄できないか、破棄したタイマが残れば `Broken(TimeOrder)`
    /// - 後: `process` のタイマが一つも残らない @test(process_exit_releases_holds_and_mappings)
    /// - 変える: self.timers, self.due, self.objects, self.effects, self.processes, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 終了したプロセスはタイマを持たない @inv(PROC-1) @inv(TIME-1) @inv(OBJ-1)
    pub(crate) fn drop_timers_of(&mut self, process: ProcessId) -> Result<(), Error> {
        // 前に見つけたスロットの次から探す。毎回先頭から探すと、タイマの数の二乗の手数になる。
        let mut slot = 0u32;
        loop {
            let found = self.timers.iter_from(slot).find(|(_, timer)| timer.process == process).map(|(id, _)| id);
            let Some(timer) = found else { return Ok(()) };
            slot = timer.slot().saturating_add(1);
            self.drop_timer(timer).map_err(|_| Error::Broken(Invariant::TimeOrder))?;
            if self.timers.contains(timer) {
                return Err(Error::Broken(Invariant::TimeOrder));
            }
        }
    }
}

/// [`Kernel::fire`] が処理したもの。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fired {
    /// 組全体で処理した周期の数 (一つ目を含む)。
    periods: u64,
    /// 最後に処理した周期の時刻。
    at: Instant,
    /// 組に加えるために期限の列から外した数 (最初の一つを除く)。
    joined: u32,
}

/// 周期をまとめて処理してよい範囲。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bound {
    /// この時刻より前 (この時刻には、先に登録した他の期限がある)。
    Before(Instant),
    /// この時刻まで (含む)。
    UpTo(Instant),
}

impl Bound {
    /// `at` の後、`at + i × period` (i ≥ 1) のうち範囲に入る周期の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 範囲に入る周期の数。範囲が `at` 以前なら 0 @test(periods_within_a_bound_are_counted_exactly)
    pub(crate) fn periods_after(self, at: Instant, period: Period) -> u64 {
        let step = period.get().nanos();
        let room = match self {
            Bound::Before(limit) => limit.nanos().checked_sub(at.nanos()).and_then(|room| room.checked_sub(1)),
            Bound::UpTo(limit) => limit.nanos().checked_sub(at.nanos()),
        };
        room.and_then(|room| room.checked_div(step)).unwrap_or(0)
    }
}
