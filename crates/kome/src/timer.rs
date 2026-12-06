//! 仮想時刻、期限、タイマ。
//!
//! kome は時計を読まない。[`Timekeeper::advance`] が渡された時刻まで、期限の来た待機と
//! タイマを (時刻, 登録順) の順に一つずつ処理する。ホストは [`Kernel::next_deadline`]
//! を見て次に起こす時刻を決める。試験は実時間を待たず、次の期限へ時刻を進める。
//!
//! タイマは待機可能な資源に結び付き、期限が来るとその数を 1 増やす (上限で止まる)。
//! 周期の下限は [`crate::Limits::min_period`] である。
//!
//! 時刻を大きく進めると、周期タイマは過ぎた回数だけ通知する。通知を間引いたりはしない。待機の起床の
//! 順序と、消費する資源の数が変わってしまうからである。ただし、どの待機も起こさない通知は数を足すだけ
//! なので、起きる待機のありうる最初の期限の手前まで、そういうタイマを全部まとめて進める
//! ([`Kernel::coast`]。結果は期限を一つずつ処理したのと同じ)。位相や周期の違うタイマが何個あっても、
//! 手数は過ぎた周期の数によらない (自前レビュー 538391c S4、レビュー 3d324ba §4、自前レビュー e1d5472 §P1)。
//! まとめ処理一回の手数は O(D + T log T) (D は期限の列の長さ、T は進めるタイマの数) で、タイマの数にはよる
//! (レビュー 3c0c986 §1)。
//!
//! 一つずつ処理するのは、待機を起こしうる期限だけである: 期限つきの待機と、待つスレッドがいて数が 0 の
//! 資源へのタイマ。その数は、待機とタイマの数で決まり、時刻をどれだけ進めたかによらない。
//!
//! 一度の `advance` の仕事には目安 ([`crate::Limits::advance_batch`]) がある。`advance` は目安の量に達したら、
//! 同じ時刻の期限を処理し終えたところで返り、どこまで進んだかと、まだ残っているかを返す ([`Advanced`])。呼び出し
//! 側は、残っている間、同じ時刻でもう一度呼ぶ。目安は上限ではない: 同じ時刻に並ぶ期限と、まとめ処理一回の分だけ
//! 超えうる ([`Timekeeper::advance`] の説明)。

use core::cmp::Reverse;

use crate::due::Booking;
use crate::error::{Error, Invariant, Refusal, Resource};
use crate::id::{Arena, ObjectId, ProcessId, TimerId, kind};
use crate::kernel::{Due, DueEntry, InstanceId, Kernel};
use crate::process::Metered;
use crate::store::plain_try_clone;
use crate::time::{Duration, Instant, Period};
use crate::wait::WaitOutcome;

/// [`Timekeeper::advance`] の結果。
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

    /// この呼び出しの仕事の量: 期限の列から取り出した項目の数に、タイマをまとめて進めるために列の全体を
    /// 見た分 (列の長さの 8 分の 1) を足した数。目安 ([`crate::Limits::advance_batch`]) はこの数に掛かる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 取り出した項目の数に、列の全体を見た分を足した数 @test(splitting_an_advance_changes_no_outcome) @test(out_of_phase_timers_catch_up_in_one_step)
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
}

/// 仮想時刻を進める権利 (capability)。
///
/// [`Kernel::new`] と [`crate::Snapshot::restore`] が、作った `Kernel` と一緒に一つだけ渡す。複製できず、
/// 作る口は他に無い。時刻を進めて期限を処理する ([`Timekeeper::advance`]) のは、これを持つ者 (ホスト・実行統括)
/// だけである。`&mut Kernel` を借りただけの者 (Personality、互換層、サービス) は時刻を進められない。
///
/// 時刻を進めると、待機の時間切れとタイマの通知が起き、その後で外から入る出来事 (シグナル、I/O の完了、入力)
/// との前後が決まる。進める途中 ([`Advanced::more`] が真) の状態で外の出来事を入れると、結果が区切り方で
/// 変わる。進める者を一つの値に限ると、区切りの途中で誰が何をできるかを、その値を持つ者の中だけで決められる。
///
/// ```compile_fail,E0599
/// // `Kernel` を借りただけでは時刻を進められない (進める口は Timekeeper にだけある)。
/// fn service(kernel: &mut kome::Kernel) { let _ = kernel.advance(kome::Instant::ZERO); }
/// ```
///
/// ```compile_fail,E0599
/// // 権利は複製できない。
/// fn twice(keeper: &kome::Timekeeper) -> kome::Timekeeper { keeper.clone() }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct Timekeeper {
    /// 進めてよい `Kernel` の実行インスタンス。
    instance: InstanceId,
}

impl Timekeeper {
    /// `instance` の `Kernel` の時刻を進める権利。`Kernel` を作る口だけが呼ぶ。
    ///
    /// # 契約
    /// - 前: `instance` の `Kernel` を作った直後で、その `Kernel` の権利をまだ作っていない @caller
    /// - 後: `instance` の `Kernel` だけを進められる権利 @test(only_the_keeper_of_a_kernel_moves_its_time)
    pub(crate) const fn new(instance: InstanceId) -> Timekeeper {
        Timekeeper { instance }
    }

    /// 進めてよい `Kernel` の実行インスタンス。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 作ったときの `Kernel` の実行インスタンス @test(only_the_keeper_of_a_kernel_moves_its_time)
    #[must_use]
    pub const fn instance(&self) -> InstanceId {
        self.instance
    }

    /// `kernel` の仮想時刻を `to` へ進め、期限の来た待機とタイマを (時刻, 登録順) の順に処理する。
    ///
    /// どの待機も起こさないタイマが何周期も過ぎていれば、起きる待機のありうる最初の期限の手前まで、
    /// まとめて処理する (結果は一つずつ処理したのと同じ。`Kernel::coast`)。
    ///
    /// 仕事の量 ([`Advanced::taken`]) が [`crate::Limits::advance_batch`] に達したら、同じ時刻の期限を処理し終えた
    /// ところで返る。そのとき時刻は最後に処理した期限の時刻までしか進まず (過去の時刻に設定された
    /// タイマの分を処理している間は現在のまま)、[`Advanced::more`] が
    /// 真になる。残りは、同じ `to` でもう一度呼ぶと続きから処理する。
    ///
    /// 一度の呼び出しの仕事の量は、目安の数に、一つの時刻に並ぶ期限の数 (待機とタイマの数以下) と、まとめて進める
    /// 一回分 (タイマの数 + 列の長さの 8 分の 1) を足した数を超えない。待機の期限一つの仕事は、起きる待機の数と
    /// 列の長さの対数に比例する。まとめて進める一回の仕事は、先頭のタイマだけなら O(log D)、そうでなければ
    /// O(D + T log T) (D は期限の列の長さ、T は進めるタイマの数。列を一度見て、進めるタイマを並べ替え、列を並べ直す。
    /// `Kernel::coast_all`) で、過ぎた周期の数にはよらないがタイマの数にはよる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `kernel` がこの権利の実行インスタンスでなければ `Foreign` @test(only_the_keeper_of_a_kernel_moves_its_time)。`to` が現在より前なら `Refused(TimeReversed)` @test(a_wait_times_out_exactly_once_at_its_deadline)
    /// - 後: `to` までの期限を (時刻, 登録順) の順に処理する。待機は時間切れで確定し、タイマは通知して周期があれば次回を登録する。仕事の量が目安に達したら同じ時刻を処理し終えて `more` を真で返し、そうでなければ時刻が `to` になる @test(splitting_an_advance_changes_no_outcome) @test(a_long_jump_returns_after_a_bounded_amount_of_work) @test(coasting_matches_one_deadline_at_a_time_in_any_small_world) @test(a_period_that_leaves_the_time_range_stops_the_timer)
    /// - 変える: kernel.now, kernel.due, kernel.seq, kernel.timers, kernel.threads, kernel.objects, kernel.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 時刻は減らず、同じ時刻の期限は一度の呼び出しの中で全て処理する @test(deadlines_of_one_instant_are_never_split) @test(same_instant_deadlines_fire_in_registration_order)
    /// - 不変: 期限の列は (時刻, 登録順) の順で、成立した待機を残さない @inv(TIME-1) @inv(WAIT-1) @inv(WAIT-2) @inv(FX-1)
    #[inline]
    pub fn advance(&mut self, kernel: &mut Kernel, to: Instant) -> Result<Advanced, Error> {
        if kernel.instance() != self.instance {
            return Err(Error::Foreign);
        }
        kernel.advance(to)
    }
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
        let timer = self.timers.insert_reserved(Timer { process, object, armed: None })?;
        self.pin(object)?;
        self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?.charged.timers = charged;
        Ok(timer)
    }

    /// タイマを `at` に設定する。`period` があれば、以後その間隔で繰り返す。
    /// 周期は 0 にできず ([`Period`])、[`crate::Limits::min_period`] より短ければ拒否する。
    /// 設定済みなら置き換える。`at` が現在以前なら、次の [`Timekeeper::advance`] で通知する。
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

    /// [`Timekeeper::advance`] の中身 (権利の確かめを済ませた後)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `to` が現在より前なら `Refused(TimeReversed)` @test(a_wait_times_out_exactly_once_at_its_deadline)
    /// - 後: `to` までの期限を (時刻, 登録順) の順に処理する。待機は時間切れで確定し、タイマは通知して周期があれば次回を登録する。仕事の量が目安に達したら同じ時刻を処理し終えて `more` を真で返し、そうでなければ時刻が `to` になる @test(splitting_an_advance_changes_no_outcome) @test(a_long_jump_returns_after_a_bounded_amount_of_work) @test(coasting_matches_one_deadline_at_a_time_in_any_small_world) @test(a_period_that_leaves_the_time_range_stops_the_timer) @kani(a_period_moves_the_deadline_forward)
    /// - 変える: self.now, self.due, self.seq, self.timers, self.threads, self.objects, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 時刻は減らず、同じ時刻の期限は一度の呼び出しの中で全て処理する @test(deadlines_of_one_instant_are_never_split) @test(same_instant_deadlines_fire_in_registration_order)
    /// - 不変: 期限の列は (時刻, 登録順) の順で、成立した待機を残さない @inv(TIME-1) @inv(WAIT-1) @inv(WAIT-2) @inv(FX-1)
    pub(crate) fn advance(&mut self, to: Instant) -> Result<Advanced, Error> {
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
            // 先頭が静かな周期タイマで、過ぎた周期が残っていれば、起きる待機のありうる期限の手前まで、
            // 静かなタイマを全部まとめて進める。
            if let Some(Coasted { work, periods, at }) = self.coast(entry, to)? {
                last = Some(at);
                taken = taken.saturating_add(work);
                fired = fired.saturating_add(u32::try_from(periods).unwrap_or(u32::MAX));
                continue;
            }
            taken = taken.saturating_add(1);
            // 先頭を外せなければ同じ期限を繰り返すことになるので、内部の障害として止める。
            if self.due_pop()? != Some(entry) {
                return Err(Error::Broken(Invariant::TimeOrder));
            }
            // 過去の時刻に設定されたタイマは、現在の時刻で通知する。
            self.now = self.now.max(entry.at);
            last = Some(entry.at);
            fired = fired.saturating_add(1);
            match entry.what {
                Due::Wait(thread) => {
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
                Due::Timer(timer) => self.fire(timer, entry)?,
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

    /// 期限の来たタイマを一度通知し、周期があれば次の周期を登録する。
    ///
    /// # 契約
    /// - 前: `entry` は期限の列の先頭から外したばかりの `timer` の期限
    /// - 拒む: `timer` が無いか、設定が `entry` と食い違えば `Broken(TimeOrder)`。他は呼んだ関数の `Broken`
    /// - 後: 通知先の数が一つ増え (上限で止まる)、成立した待機が確定する。周期があり次回が表せれば次回を登録し、なければ止める @test(periodic_timer_refires_and_stops_when_disarmed) @test(a_period_that_leaves_the_time_range_stops_the_timer)
    /// - 変える: self.timers, self.due, self.seq, self.threads, self.objects, self.effects
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列はタイマと一対一 @inv(TIME-1) @inv(WAIT-2)
    fn fire(&mut self, timer: TimerId, entry: DueEntry) -> Result<(), Error> {
        let armed = self.booked(timer, entry)?;
        let object = self.timers.get(timer).ok_or(Error::Broken(Invariant::TimeOrder))?.object;
        self.raise(object)?;
        // 次回が時刻の範囲を出るなら止める。
        let next = armed.period.and_then(|period| entry.at.checked_add(period.get()));
        let Some(next) = next else {
            self.timers.get_mut(timer).ok_or(Error::Broken(Invariant::TimeOrder))?.armed = None;
            return Ok(());
        };
        let seq = self.next_seq();
        let booking = Booking { at: next, seq, place: self.due.len() };
        self.timers.get_mut(timer).ok_or(Error::Broken(Invariant::TimeOrder))?.armed = Some(Armed { booking, period: armed.period });
        self.due_insert(next, seq, Due::Timer(timer))
    }

    /// `timer` の通知が、どの待機も起こさないか: 通知先の数が 0 でないか、通知先を待つスレッドが一つも無い。
    ///
    /// 数が 0 でない資源への通知は、数を増やすだけである (成立は数が 0 かどうかだけで決まり、成立している待機は
    /// 登録されたまま残っていない)。待つスレッドの無い資源への通知も、数を増やすだけである。どちらも、次に待機が
    /// 起きるまで変わらない: 待機は `advance` の途中で増えず、数は待機が起きたときにしか減らない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `timer` かその通知先が無ければ `Broken(TimeOrder)`
    /// - 後: `timer` の通知先の数が 0 でないか、通知先の待機列が空か @test(a_timer_coasts_only_while_its_notice_wakes_no_one)
    fn quiet(&self, timer: TimerId) -> Result<bool, Error> {
        let record = self.timers.get(timer).ok_or(Error::Broken(Invariant::TimeOrder))?;
        let object = self.objects.get(record.object).ok_or(Error::Broken(Invariant::TimeOrder))?;
        Ok(object.count() != 0 || object.waiters.is_empty())
    }

    /// `entry` が、`stop` (まとめて進める範囲を止める期限) より前に来る、`to` までの静かなタイマの期限か。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: タイマかその通知先が無ければ `Broken(TimeOrder)`
    /// - 後: `entry` がタイマの期限で、`to` 以前で、`stop` より先に来て、静かか @test(a_timer_coasts_only_while_its_notice_wakes_no_one)
    fn coasts(&self, entry: DueEntry, stop: Option<DueEntry>, to: Instant) -> Result<bool, Error> {
        let Due::Timer(timer) = entry.what else { return Ok(false) };
        if entry.at > to || stop.is_some_and(|stop| !entry.before(&stop)) {
            return Ok(false);
        }
        self.quiet(timer)
    }

    /// 先頭の `head` が静かな周期タイマ (通知がどの待機も起こさない。[`Kernel::quiet`]) で、`to` までに過ぎた周期が残っていれば、起きる待機の
    /// ありうる最初の期限の手前まで、静かなタイマを全部まとめて進める。進めたら、その内訳を返す。
    ///
    /// 周期タイマが何周期も遅れている (過去の時刻に設定した、時刻が大きく進んだ) とき、一周期ずつ処理すると、
    /// 位相のずれた二つのタイマは互いの次の期限に挟まれて、過ぎた周期の数だけ列を出入りする (自前レビュー e1d5472 §P1)。
    /// ここでは次のことを使って、過ぎた周期の数によらない手数で同じ結果を作る。
    ///
    /// - 静かなタイマの通知は、数を増やす (上限で止める) だけで、どの待機も起こさない。
    /// - だから、列の順で最初の「静かでない期限」(待機の期限か、通知が待機を起こしうるタイマ) より前では、待機は
    ///   一つも起きず、数は減らず、静かなタイマは静かなままである。その期限を `stop` とする。
    /// - `stop` より前の静かなタイマの期限は、どれも数を足すだけなので、タイマごとに「`stop` の時刻より前に
    ///   来る周期の数」を割り算で出して一度に足せる (足し算は順序によらない)。
    /// - 一周期ずつ処理したとき、次回の期限の登録順は、最後の周期を処理した順になる。最後の周期の時刻が早い方が
    ///   先。同じ時刻なら、その時刻の期限が初めからあったもの (元の登録順) が先で、周期の途中で登録し直した
    ///   もの同士は、一つ前の周期の時刻が早い方 (周期の長い方) が先。周期も同じなら、初めの期限が遅い方が先
    ///   (その時刻では、そちらが初めからあった期限だから)。それも同じなら元の登録順。[`coast_key`] がこの順を
    ///   作り、その順に登録順を振り直す。
    ///
    /// 先頭の次に来る期限 (ヒープでは根の子のどちらか) が静かなタイマでなければ、進めるのは先頭だけで、`stop` は
    /// その期限である。このときは列を走査せず、先頭を書き換えて下ろす (列の長さの対数の手数。[`Kernel::coast_head`])。
    /// そうでなければ列の全体を見る ([`Kernel::coast_all`])。
    ///
    /// # 契約
    /// - 前: `head` は期限の列の先頭にあり、`head.at <= to`
    /// - 拒む: `head` が静かな周期タイマでないか、`to` までに次の周期が来ないなら `None` で、何も変えない。タイマや通知先が無いか、設定が列の項目と食い違えば `Broken(TimeOrder)`
    /// - 後: 列の順で最初の静かでない期限より前の、静かなタイマの期限をすべて処理した状態になる。一周期ずつ処理したのと同じで、通知先の数は処理した周期の数だけ増え (上限で止まる)、周期があり次回が表せれば次回を登録し、なければ止める。時刻は最後に処理した周期の時刻まで進む @test(coasting_matches_one_deadline_at_a_time_in_any_small_world) @test(out_of_phase_timers_catch_up_in_one_step) @test(coasted_timers_meet_at_an_instant_in_the_order_of_their_last_periods)
    /// - 変える: self.now, self.timers, self.due, self.seq, self.threads, self.objects
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列はタイマと一対一で、ヒープの順序 @inv(TIME-1) @inv(WAIT-2)
    fn coast(&mut self, head: DueEntry, to: Instant) -> Result<Option<Coasted>, Error> {
        let Due::Timer(first) = head.what else { return Ok(None) };
        let Some(period) = self.booked(first, head)?.period else { return Ok(None) };
        if Bound::UpTo(to).periods_after(head.at, period) == 0 || !self.quiet(first)? {
            return Ok(None);
        }
        let second = match (self.due.get(1).copied(), self.due.get(2).copied()) {
            (Some(left), Some(right)) => Some(if right.before(&left) { right } else { left }),
            (Some(only), None) | (None, Some(only)) => Some(only),
            (None, None) => None,
        };
        let Some(second) = second.filter(|second| second.at <= to) else {
            return self.coast_head(first, head, Bound::UpTo(to)).map(Some);
        };
        if !self.coasts(second, None, to)? {
            return self.coast_head(first, head, Bound::Before(second.at)).map(Some);
        }
        self.coast_all(head, to).map(Some)
    }

    /// 静かなタイマ `timer` の期限 `entry` から、範囲 `limit` に入る周期までを通知先の数へ足す。
    /// タイマの設定、足した追加の周期の数、最後の周期の時刻を返す。
    ///
    /// # 契約
    /// - 前: `timer` は静か (足しても待機は起きない)
    /// - 拒む: `timer` か通知先が無いか、設定が `entry` と食い違うか、最後の周期の時刻が表せなければ `Broken(TimeOrder)`
    /// - 後: 通知先の数が (追加の周期の数 + 1) だけ増える (上限で止まる) @test(coasting_matches_one_deadline_at_a_time_in_any_small_world)
    /// - 変える: self.objects, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 成立した待機を登録したまま残さない (数が 0 でない資源に、成立していない待機が増えることはない) @inv(WAIT-2)
    #[inline(always)]
    fn roll(&mut self, timer: TimerId, entry: DueEntry, limit: Bound) -> Result<(Armed, u64, Instant), Error> {
        let armed = self.booked(timer, entry)?;
        let (extra, last) = last_period(limit, entry.at, armed.period).ok_or(Error::Broken(Invariant::TimeOrder))?;
        let object = self.timers.get(timer).ok_or(Error::Broken(Invariant::TimeOrder))?.object;
        let target = self.objects.get(object).ok_or(Error::Broken(Invariant::TimeOrder))?;
        self.set_count(object, target.count().saturating_add(extra).saturating_add(1).min(target.max))?;
        Ok((armed, extra, last))
    }

    /// 先頭の静かなタイマ `timer` だけを、範囲 `limit` の終わりまで進める ([`Kernel::coast`])。列を走査しない。
    ///
    /// # 契約
    /// - 前: `head` は期限の列の先頭にある `timer` の期限で、`timer` は静か。`head` の次に来る期限は `limit` の外にある
    /// - 拒む: `timer` か通知先が無いか、設定が `head` と食い違えば `Broken(TimeOrder)`
    /// - 後: `limit` に入る周期までを足し、次回が表せれば新しい登録順で登録し直し、なければ止める。時刻は最後の周期まで進む @test(catching_up_many_periods_matches_one_period_at_a_time) @test(a_period_that_leaves_the_time_range_stops_the_timer)
    /// - 変える: self.now, self.timers, self.due, self.seq, self.threads, self.objects
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列はタイマと一対一で、ヒープの順序 @inv(TIME-1)
    fn coast_head(&mut self, timer: TimerId, head: DueEntry, limit: Bound) -> Result<Coasted, Error> {
        let (armed, extra, last) = self.roll(timer, head, limit)?;
        match armed.period.and_then(|period| last.checked_add(period.get())) {
            Some(next) => {
                let seq = self.next_seq();
                let booking = Booking { at: next, seq, place: 0 };
                self.timers.get_mut(timer).ok_or(Error::Broken(Invariant::TimeOrder))?.armed = Some(Armed { booking, period: armed.period });
                self.due_move_first(next, seq)?;
            }
            None => {
                if self.due_pop()? != Some(head) {
                    return Err(Error::Broken(Invariant::TimeOrder));
                }
                self.timers.get_mut(timer).ok_or(Error::Broken(Invariant::TimeOrder))?.armed = None;
            }
        }
        self.now = self.now.max(last);
        Ok(Coasted { work: 1, periods: extra.saturating_add(1), at: last })
    }

    /// 列の順で最初の静かでない期限より前の、静かなタイマの期限を全部まとめて進める ([`Kernel::coast`])。
    ///
    /// 列の中では並べ替えに末尾を使うので、最後に列の全体をヒープの順序へ並べ直す。記憶域は確保しない。
    /// 手数は O(D + T log T) (D は期限の列の長さ、T は進めたタイマの数)。`advance` の目安には、進めたタイマの数に
    /// 列の長さの [`COAST_SCAN`] 分の一を足して数える。
    ///
    /// # 契約
    /// - 前: `head` は期限の列の先頭にある静かなタイマの期限で、`head.at <= to`
    /// - 拒む: タイマや通知先が無いか、設定が列の項目と食い違えば `Broken(TimeOrder)`
    /// - 後: [`Kernel::coast`] の「後」のとおり @test(coasting_matches_one_deadline_at_a_time_in_any_small_world) @test(out_of_phase_timers_catch_up_in_one_step) @test(coasted_timers_meet_at_an_instant_in_the_order_of_their_last_periods)
    /// - 変える: self.now, self.timers, self.due, self.seq, self.threads, self.objects
    /// - 失敗: 何も変えない
    /// - 不変: 期限の列はタイマと一対一で、ヒープの順序 @inv(TIME-1) @inv(WAIT-2)
    fn coast_all(&mut self, head: DueEntry, to: Instant) -> Result<Coasted, Error> {
        // 列の順で最初の、静かでない期限。
        let mut stop: Option<DueEntry> = None;
        for entry in self.due.iter() {
            // これまでに見つけた境界より後の期限と、`to` より後の期限は、境界にならない (タイマの記録を引かずに飛ばす)。
            if entry.at > to || stop.is_some_and(|stop| !entry.before(&stop)) {
                continue;
            }
            let moves = match entry.what {
                Due::Wait(_) => false,
                Due::Timer(timer) => self.quiet(timer)?,
            };
            if !moves {
                stop = Some(*entry);
            }
        }
        let limit = match stop {
            Some(stop) => Bound::Before(stop.at),
            None => Bound::UpTo(to),
        };
        // まとめて進める期限を列の末尾へ集める。
        let len = self.due.len();
        let (mut at, mut split) = (0usize, len);
        while at < split {
            let entry = *self.due.get(at).ok_or(Error::Broken(Invariant::TimeOrder))?;
            if self.coasts(entry, stop, to)? {
                split = split.saturating_sub(1);
                self.due.swap(at, split).ok_or(Error::Broken(Invariant::TimeOrder))?;
            } else {
                at = at.saturating_add(1);
            }
        }
        // 最後の周期を処理する順に並べる。
        let Kernel { due, timers, .. } = self;
        due.tail_mut(split).sort_unstable_by_key(|entry| coast_key(timers, limit, *entry));
        // その順に、数を足し、次回を登録順を振り直して書く。止まるタイマの項目は詰める。
        let (mut kept, mut periods, mut reached) = (split, 0u64, head.at);
        let mut at = split;
        while at < len {
            let entry = *self.due.get(at).ok_or(Error::Broken(Invariant::TimeOrder))?;
            let Due::Timer(timer) = entry.what else { return Err(Error::Broken(Invariant::TimeOrder)) };
            let (armed, extra, last) = self.roll(timer, entry, limit)?;
            periods = periods.saturating_add(extra).saturating_add(1);
            reached = reached.max(last);
            let rebooked = match armed.period.and_then(|period| last.checked_add(period.get())) {
                Some(next) => {
                    let seq = self.next_seq();
                    *self.due.get_mut(at).ok_or(Error::Broken(Invariant::TimeOrder))? = DueEntry { at: next, seq, what: entry.what };
                    self.due.swap(kept, at).ok_or(Error::Broken(Invariant::TimeOrder))?;
                    let booking = Booking { at: next, seq, place: kept };
                    kept = kept.saturating_add(1);
                    Some(Armed { booking, period: armed.period })
                }
                None => None,
            };
            self.timers.get_mut(timer).ok_or(Error::Broken(Invariant::TimeOrder))?.armed = rebooked;
            at = at.saturating_add(1);
        }
        self.due.truncate(kept);
        self.due_rebuild()?;
        self.now = self.now.max(reached);
        let work = len.saturating_sub(split).saturating_add(len / COAST_SCAN);
        Ok(Coasted { work: u32::try_from(work).unwrap_or(u32::MAX), periods, at: reached })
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

/// [`Kernel::coast_all`] が列の全体を見る仕事を、`advance` の目安 ([`crate::Limits::advance_batch`]) へ数える割合:
/// 列の項目この数につき、期限を一つ取り出したのと同じに数える。走査は項目ごとに数語を読むだけで、取り出しは
/// 列の長さの対数だけ項目を動かし持ち主の記録を書くので、取り出し一つは走査の数個ぶんより重い。
const COAST_SCAN: usize = 8;

/// [`Kernel::coast`] がまとめて進めたもの。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Coasted {
    /// `advance` の目安に数える仕事の量: 進めたタイマの数に、列を走査した長さの [`COAST_SCAN`] 分の一を足した数。
    work: u32,
    /// 処理した周期の数 (各タイマの一つ目を含む)。
    periods: u64,
    /// 最後に処理した周期の時刻。
    at: Instant,
}

/// 時刻 `at` の期限を持つ、周期 `period` のタイマが、範囲 `limit` の中で処理する追加の周期の数と、最後の周期の時刻。
/// 周期が無ければ、追加は 0 で、最後は `at`。
///
/// # 契約
/// - 前: なし
/// - 拒む: 最後の周期の時刻が表せなければ `None` (範囲の中の周期なので、起きない)
/// - 後: `at + i × period` (i ≥ 1) のうち範囲に入る数と、その最後の時刻 (一つも無ければ `at`) @test(periods_within_a_bound_are_counted_exactly)
fn last_period(limit: Bound, at: Instant, period: Option<Period>) -> Option<(u64, Instant)> {
    let Some(period) = period else { return Some((0, at)) };
    let extra = limit.periods_after(at, period);
    let span = period.get().nanos().checked_mul(extra)?;
    Some((extra, at.checked_add(Duration::from_nanos(span))?))
}

/// まとめて進めるタイマの期限 `entry` を、一周期ずつ処理したときに最後の周期を処理する順へ並べる鍵
/// (理由は [`Kernel::coast`])。小さい方が先。
///
/// 鍵は (最後の周期の時刻, 周期の途中で登録し直した期限か, 周期の長い順, 初めの期限の遅い順, 元の登録順)。
/// 最後の周期が初めの期限そのもの (追加の周期が無い) なら、元の登録順だけで並ぶ。
///
/// # 契約
/// - 前: なし
/// - 後: 上の鍵。タイマやその設定が無い項目には、時刻と登録順だけの鍵を返す (呼ぶ側が後で `Broken` にする) @test(coasted_timers_meet_at_an_instant_in_the_order_of_their_last_periods)
fn coast_key(timers: &Arena<kind::Timer, Timer>, limit: Bound, entry: DueEntry) -> (Instant, bool, Reverse<u64>, Reverse<Instant>, u64) {
    let plain = (entry.at, false, Reverse(0), Reverse(Instant::ZERO), entry.seq);
    let Due::Timer(timer) = entry.what else { return plain };
    let period = timers.get(timer).and_then(|record| record.armed).and_then(|armed| armed.period);
    match (period, last_period(limit, entry.at, period)) {
        (Some(period), Some((extra, last))) if extra != 0 => (last, true, Reverse(period.get().nanos()), Reverse(entry.at), entry.seq),
        (Some(_) | None, Some(_) | None) => plain,
    }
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
