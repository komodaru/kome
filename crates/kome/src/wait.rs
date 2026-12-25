//! 待機: 条件の確認と登録を一つの状態更新で行い、結果を一つだけ確定する。
//!
//! 待機は対象の列、成立条件 (どれか一つ / すべて)、期限、割り込みを受けるかどうかを
//! 持つ。確認と登録の間に通知が失われることは無い (同じ `&mut` の中で行う)。
//!
//! 「すべて」の待機は、全対象が同時に成立したときにだけ、まとめて消費する。対象を
//! 一つずつ先に取ることはしない。「どれか一つ」は、成立している対象のうち列の先頭に
//! 近いものを選ぶ。同じ資源を待つ待機は登録順に評価する。
//!
//! 対象の無い待機は成立しない。期限だけで終わる (一定時間の休止)。

use crate::save::{persist_enum, persist_record};
use crate::effect::Effect;
use crate::error::{Error, Invariant, Refusal, Resource};
use crate::id::{ObjectId, ThreadId};
use crate::due::Booking;
use crate::kernel::{Due, Kernel};
use crate::object::{Object, SignalMode, Sweep};
use crate::store::{List, TryClone};
use crate::thread::Run;
use crate::time::Deadline;

/// 待機の成立条件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitMode {
    /// 対象のどれか一つの数が 1 以上になれば成立する。
    Any,
    /// 対象すべての数が同時に 1 以上になれば成立する。
    All,
}

/// 待機が [`Kernel::interrupt_wait`] による中断を受け付けるか。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interruptible {
    /// 受け付ける。
    Yes,
    /// 受け付けない。
    No,
}

/// 待機の結果。一つの待機に一つだけ確定する。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    /// 「どれか一つ」が成立した。`index` は対象の列での位置。
    Signaled {
        /// 成立した対象の位置。
        index: u32,
    },
    /// 「すべて」が成立した。
    AllSignaled,
    /// 期限が来た。
    TimedOut,
    /// [`Kernel::interrupt_wait`] で中断された。
    Interrupted,
}

/// [`Kernel::wait`] の返答。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitStart {
    /// 登録せずに結果が確定した。スレッドはサービス中のままである。
    Done(WaitOutcome),
    /// 登録した。結果は [`Effect::WaitDone`] で確定する。
    Blocked,
}

impl TryClone for Wait {
    /// # 契約
    /// - 拒む: 対象の列を写す容量が取れなければ `Exhausted(..)`
    /// - 後: 対象・成立条件・期限・割り込みの扱いが等しい写し
    fn try_clone(&self) -> Result<Wait, Error> {
        let Wait { targets, mode, due, interruptible, unset } = self;
        Ok(Wait { targets: targets.try_clone()?, mode: *mode, due: *due, interruptible: *interruptible, unset: *unset })
    }
}

/// 確定した待機を、待機列からいつ外すか。
pub(crate) enum Leave<'a> {
    /// 全ての対象の待機列から、今外す (一本の待機を確定・取り消す操作)。
    Now,
    /// [`Kernel::settle`] の走査の中: 通知した資源 `settling` の待機列には触れず、他の対象には跡を数えて
    /// `swept` の列につなぐ。settle が最後に資源ごとに一度だけ詰める。
    Later {
        /// 走査している (通知した) 資源。
        settling: ObjectId,
        /// 跡を持つ資源の列の先頭。
        swept: &'a mut Option<ObjectId>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Wait {
    pub(crate) targets: List<ObjectId>,
    pub(crate) mode: WaitMode,
    /// 期限と、期限の列での登録順と位置。
    pub(crate) due: Option<Booking>,
    pub(crate) interruptible: Interruptible,
    /// 「すべて」の待機で、数が 0 の対象の数 (「どれか一つ」では 0 のまま使わない)。対象の数が 0 と 0 でないの間を
    /// 移るたびに [`Kernel::set_count`] が直す。通知のたびに全ての対象を見直さず、これが 0 のときだけ成立を
    /// 確かめる (自前レビュー e1d5472 §P2)。監査が対象の今の数と数え直して比べる。
    pub(crate) unset: u32,
}

impl Kernel {
    /// サービス中のスレッドの待機を、確認と登録を分けずに始める。
    ///
    /// 既に成立していれば消費して結果を返す。期限が現在以前なら時間切れを返す。
    /// どちらでもなければ登録し、スレッドは待機中になる。
    ///
    /// # 契約
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`、サービス中でなければ `Refused(NotServicing)`。対象が上限より多ければ `Exhausted(WaitTargets)`、対象が生きていなければ `Stale`/`Foreign`、スレッドのプロセスが対象を保持していなければ `Refused(NotHeld)` @test(only_a_holder_may_name_a_resource)、固定の数が溢れれば `Exhausted(Pins)`、同じ対象が二度あれば `Refused(DuplicateTarget)`。列・期限・`Effect` の席が取れなければ `Exhausted(..)` @test(wait_validates_before_changing_anything) @test(limits_are_refusals)
    /// - 後: 成立していれば対象を消費して `Done` を返す。期限が過ぎていれば `Done(TimedOut)`。どちらでもなければ対象と期限に登録して `Blocked` を返し、結果は `WaitDone` で一度だけ届く @test(a_satisfied_wait_does_not_register) @test(wait_all_takes_everything_at_once_or_nothing) @test(a_wait_times_out_exactly_once_at_its_deadline)
    /// - 変える: self.threads, self.objects, self.due, self.seq, self.effects, self.timers
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @test(wait_validates_before_changing_anything) @frame
    /// - 順序: 同じ資源を待つ待機は登録順に起き、同じ時刻の期限は登録順に来る @test(waiters_are_woken_in_registration_order) @test(same_instant_deadlines_fire_in_registration_order)
    /// - 不変: 登録は対象・期限と一対一で、成立した待機を登録したまま残さない @inv(WAIT-1) @inv(WAIT-2) @inv(TIME-1) @inv(OBJ-1) @inv(FX-1)
    pub fn wait(
        &mut self,
        thread: ThreadId,
        targets: &[ObjectId],
        mode: WaitMode,
        deadline: Deadline,
        interruptible: Interruptible,
    ) -> Result<WaitStart, Error> {
        let entry = self.threads.find(thread, &self.lineage)?;
        if entry.run != Run::Servicing {
            return Err(Error::Refused(Refusal::NotServicing));
        }
        let process = entry.process;
        if u64::try_from(targets.len()).unwrap_or(u64::MAX) > u64::from(self.limits.wait_targets()) {
            return Err(Error::Exhausted(Resource::WaitTargets));
        }
        for (at, target) in targets.iter().enumerate() {
            self.can_pin(process, *target, 1)?;
            if targets.iter().take(at).any(|earlier| earlier == target) {
                return Err(Error::Refused(Refusal::DuplicateTarget));
            }
        }
        if let Some(outcome) = self.evaluate(targets, mode)? {
            self.consume(targets, outcome)?;
            return Ok(WaitStart::Done(outcome));
        }
        let unset = match mode {
            WaitMode::All => self.count_unset(targets)?,
            WaitMode::Any => 0,
        };
        let due = match deadline {
            Deadline::At(at) if at <= self.now => return Ok(WaitStart::Done(WaitOutcome::TimedOut)),
            Deadline::At(at) => Some(at),
            Deadline::Never => None,
        };
        // ここから下は予約。失敗しても状態は変わらない。
        // 対象の列は、このスレッドの前の待機が使ったものを使い回す (待機のたびに確保しない)。
        self.threads.get_mut(thread).ok_or(Error::Broken(Invariant::WaitOnce))?.spare.reserve(targets.len())?;
        for target in targets {
            self.objects.get_mut(*target).ok_or(Error::Broken(Invariant::WaitOnce))?.waiters.reserve(1)?;
        }
        if due.is_some() {
            self.due_reserve()?;
        }
        self.effects.promise(1)?;
        // ここから下は確定。
        let entry = self.threads.get_mut(thread).ok_or(Error::Broken(Invariant::WaitOnce))?;
        let mut list: List<ObjectId> = core::mem::replace(&mut entry.spare, List::new());
        for target in targets {
            list.push_reserved(*target, Invariant::WaitOnce)?;
            // 固定と待機列への登録を、資源の一度の引き当てで済ませる。
            let object = self.objects.get_mut(*target).ok_or(Error::Broken(Invariant::WaitOnce))?;
            object.add_pin()?;
            object.waiters.push_reserved(thread, Invariant::WaitOnce)?;
            if mode == WaitMode::All {
                object.all_waiters = object.all_waiters.checked_add(1).ok_or(Error::Broken(Invariant::WaitOnce))?;
            }
        }
        let booking = match due {
            Some(at) => Some(Booking { at, seq: self.next_seq(), place: self.due.len() }),
            None => None,
        };
        let entry = self.threads.get_mut(thread).ok_or(Error::Broken(Invariant::WaitOnce))?;
        entry.run = Run::Blocked(Wait { targets: list, mode, due: booking, interruptible, unset });
        if let Some(booking) = booking {
            self.due_insert(booking.at, booking.seq, Due::Wait(thread))?;
        }
        Ok(WaitStart::Blocked)
    }

    /// 割り込みを受け付ける待機を中断する。スレッドはサービス中に戻る。
    ///
    /// 結果 ([`WaitOutcome::Interrupted`]) はこの呼び出しの成功で確定し、`Effect` は出さない。
    ///
    /// # 契約
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`、待機中でなければ `Refused(NotWaiting)`、割り込みを受け付けない待機なら `Refused(NotInterruptible)` @test(only_interruptible_waits_are_interrupted)
    /// - 後: 待機の登録が対象・期限・固定から外れ、スレッドはサービス中に戻り、`WaitDone` の席を返す @test(only_interruptible_waits_are_interrupted) @test(a_closed_object_lives_until_its_waiters_leave)
    /// - 変える: self.threads, self.objects, self.due, self.effects, self.timers
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 中断した待機に `WaitDone` は届かない @test(every_property_holds_for_any_operation_sequence)
    /// - 不変: 待機の結果は一つだけ確定する @inv(WAIT-1) @inv(TIME-1) @inv(OBJ-1) @inv(FX-1)
    pub fn interrupt_wait(&mut self, thread: ThreadId) -> Result<(), Error> {
        let entry = self.threads.find_mut(thread, &self.lineage)?;
        match &entry.run {
            Run::Blocked(wait) if wait.interruptible == Interruptible::Yes => {}
            Run::Blocked(_) => return Err(Error::Refused(Refusal::NotInterruptible)),
            Run::Ready | Run::Running { .. } | Run::Servicing => return Err(Error::Refused(Refusal::NotWaiting)),
        }
        let Run::Blocked(wait) = core::mem::replace(&mut entry.run, Run::Servicing) else {
            return Err(Error::Broken(Invariant::WaitOnce));
        };
        self.detach_wait(thread, &wait)?;
        self.keep_spare(thread, wait)?;
        self.effects.forgo(1)
    }

    /// いま成立しているなら、その結果。
    ///
    /// # 契約
    /// - 拒む: 対象が無ければ `Broken(WaitOnce)`
    /// - 後: 「どれか一つ」なら数が 1 以上の最初の対象の位置、「すべて」なら対象が一つ以上あり全ての数が 1 以上のとき `AllSignaled`。成立していなければ `None` @test(wait_all_takes_everything_at_once_or_nothing) @test(a_pure_sleep_ends_only_by_time)
    pub(crate) fn evaluate(&self, targets: &[ObjectId], mode: WaitMode) -> Result<Option<WaitOutcome>, Error> {
        let counts = targets.iter().map(|target| self.objects.get(*target).map(Object::count).ok_or(Error::Broken(Invariant::WaitOnce)));
        decide(mode, counts)
    }

    /// 数が 0 の対象の数。
    ///
    /// # 契約
    /// - 拒む: 対象が無ければ `Broken(WaitOnce)`
    /// - 後: 数が 0 の対象の数 @test(a_waiter_for_all_counts_its_unset_targets)
    fn count_unset(&self, targets: &[ObjectId]) -> Result<u32, Error> {
        let mut unset = 0u32;
        for target in targets {
            if self.objects.get(*target).ok_or(Error::Broken(Invariant::WaitOnce))?.count() == 0 {
                unset = unset.checked_add(1).ok_or(Error::Broken(Invariant::WaitOnce))?;
            }
        }
        Ok(unset)
    }

    /// 待機列にいる待機が、いま成立しているなら、その結果。「どれか一つ」は [`Kernel::evaluate`] と同じ。
    /// 「すべて」は、数が 0 の対象の数 (`wait.unset`) が 0 でなければ、対象を見ずに成立しない
    /// (自前レビュー e1d5472 §P2)。
    ///
    /// # 契約
    /// - 拒む: 対象が無ければ `Broken(WaitOnce)`。「すべて」で数が 0 の対象の数が 0 なのに成立していなければ `Broken(WaitNoLostWake)` @test(a_wait_for_all_counted_as_ready_but_unsatisfied_is_an_internal_mismatch)
    /// - 後: `evaluate` と同じ結果 @test(a_waiter_for_all_counts_its_unset_targets) @test(counted_rechecks_wake_exactly_like_full_rechecks)
    fn recheck(&self, wait: &Wait) -> Result<Option<WaitOutcome>, Error> {
        if wait.mode == WaitMode::All && wait.unset != 0 {
            return Ok(None);
        }
        let outcome = self.evaluate(wait.targets.as_slice(), wait.mode)?;
        if wait.mode == WaitMode::All && outcome.is_none() {
            return Err(Error::Broken(Invariant::WaitNoLostWake));
        }
        Ok(outcome)
    }

    /// 成立した待機が対象の数を消費する。
    ///
    /// # 契約
    /// - 前: `outcome` は `targets` について `evaluate` が返した結果
    /// - 拒む: 対象が無いか、消費する対象の数が 0 なら `Broken(WaitOnce)`
    /// - 後: 成立に使った対象のうち、消費する資源の数が一つずつ減る @test(wait_all_takes_everything_at_once_or_nothing) @test(a_satisfied_wait_does_not_register)
    /// - 変える: self.objects, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 消費は成立に使った対象だけに及ぶ @inv(WAIT-1)
    #[inline(always)]
    fn consume(&mut self, targets: &[ObjectId], outcome: WaitOutcome) -> Result<(), Error> {
        let chosen = match outcome {
            WaitOutcome::Signaled { index } => {
                let at = usize::try_from(index).map_err(|_| Error::Broken(Invariant::WaitOnce))?;
                targets.get(at).map(core::slice::from_ref).ok_or(Error::Broken(Invariant::WaitOnce))?
            }
            WaitOutcome::AllSignaled => targets,
            WaitOutcome::TimedOut | WaitOutcome::Interrupted => &[],
        };
        for target in chosen {
            let object = self.objects.get(*target).ok_or(Error::Broken(Invariant::WaitOnce))?;
            match object.mode {
                SignalMode::Keep => {}
                SignalMode::Consume => {
                    let next = object.count().checked_sub(1).ok_or(Error::Broken(Invariant::WaitOnce))?;
                    self.set_count(*target, next)?;
                }
            }
        }
        Ok(())
    }

    /// 待機の登録を、対象の待機列・期限の列・固定から外す。確保しない。
    ///
    /// # 契約
    /// - 前: `wait` は `thread` の登録済みの待機
    /// - 拒む: 対象の待機列や期限の列に登録が無ければ `Broken(WaitOnce)` か `Broken(DueList)`、固定が食い違えば `Broken(..)`
    /// - 後: 待機が対象の待機列・期限の列・固定のどこにも残らない。確保しない @test(terminating_a_blocked_thread_removes_its_wait) @test(a_closed_object_lives_until_its_waiters_leave)
    /// - 変える: self.objects, self.due, self.effects, self.timers, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 登録は対象・期限と一対一 @inv(WAIT-1) @inv(TIME-1) @inv(OBJ-1)
    pub(crate) fn detach_wait(&mut self, thread: ThreadId, wait: &Wait) -> Result<(), Error> {
        self.detach_wait_except(thread, wait, Leave::Now)
    }

    /// [`Kernel::detach_wait`] と同じく外す。`leave` が [`Leave::Later`] なら、待機列からはここで外さない:
    /// 通知した資源 (`settling`) の待機列は [`Kernel::settle`] が一度の走査の後で詰め、他の対象の待機列には
    /// 跡を数えて `swept` の列につなぎ、settle が最後に一度ずつ詰める (レビュー 3d324ba §3)。
    ///
    /// # 契約
    /// - 前: `wait` は `thread` の登録済みの待機。`leave` が `Later` なら、`settling` は `wait` の対象の一つで、呼ぶのは `settle` だけ @caller
    /// - 拒む: 対象の待機列や期限の列に登録が無ければ `Broken(WaitOnce)` か `Broken(DueList)`、固定が食い違えば `Broken(..)`。跡の数が溢れれば `Broken(ObjectRefs)`
    /// - 後: `Now` なら、待機が対象の待機列・期限の列・固定のどこにも残らない。`Later` なら、期限の列には残らず、`settling` 以外の対象には跡の数が一つ増えてその資源が `swept` の列にある。確保しない @test(a_satisfied_wait_leaves_every_queue_while_blocked_ones_keep_their_order) @test(waking_many_waits_that_share_another_target_compacts_that_queue_once)
    /// - 変える: self.objects, self.due, self.effects, self.timers, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 登録は対象・期限と一対一 (`Later` の分は settle が戻す) @inv(WAIT-1) @inv(TIME-1) @inv(OBJ-1)
    fn detach_wait_except(&mut self, thread: ThreadId, wait: &Wait, leave: Leave<'_>) -> Result<(), Error> {
        if let Some(booking) = wait.due {
            self.due_remove(booking, Due::Wait(thread))?;
        }
        if wait.mode == WaitMode::All {
            for target in wait.targets.iter() {
                let object = self.objects.get_mut(*target).ok_or(Error::Broken(Invariant::WaitOnce))?;
                object.all_waiters = object.all_waiters.checked_sub(1).ok_or(Error::Broken(Invariant::WaitOnce))?;
            }
        }
        match leave {
            Leave::Now => {
                for target in wait.targets.iter() {
                    self.leave_wait(*target, thread)?;
                }
            }
            Leave::Later { settling, swept } => {
                for target in wait.targets.iter().filter(|target| **target != settling) {
                    self.mark_stale(*target, swept)?;
                }
            }
        }
        Ok(())
    }

    /// 確定した待機が `object` の待機列に残した跡を一つ数え、`object` を `swept` の列につなぐ (初めてなら)。
    /// 待機列には触れない。確保しない。
    ///
    /// # 契約
    /// - 前: 確定した待機が `object` の待機列に一つ残っている。呼ぶのは settle の中だけ @caller
    /// - 拒む: `object` が無ければ `Broken(WaitOnce)`、跡の数が溢れれば `Broken(ObjectRefs)`
    /// - 後: `object` の跡の数が一つ増え、`object` は `swept` から始まる列にちょうど一度ある @test(waking_many_waits_that_share_another_target_compacts_that_queue_once)
    /// - 変える: self.objects, swept
    /// - 失敗: 何も変えない
    /// - 不変: 跡の印を持つ資源は、`swept` から始まる列にちょうど一度ずつある @inv(WAIT-1)
    fn mark_stale(&mut self, object: ObjectId, swept: &mut Option<ObjectId>) -> Result<(), Error> {
        let carried = *swept;
        let current = self.objects.get(object).ok_or(Error::Broken(Invariant::WaitOnce))?.sweep;
        let (stale, next, first) = match current {
            Some(sweep) => (sweep.stale.checked_add(1), sweep.next, false),
            None => (Some(1), carried, true),
        };
        let stale = stale.ok_or(Error::Broken(Invariant::ObjectRefs))?;
        self.objects.get_mut(object).ok_or(Error::Broken(Invariant::WaitOnce))?.sweep = Some(Sweep { stale, next });
        if first {
            *swept = Some(object);
        }
        Ok(())
    }

    /// `swept` から始まる列の資源ごとに、確定した待機の跡を待機列から一度の走査で取り除き (残る待機の
    /// 登録順は変えない)、跡の数だけ固定を外す。保持も固定も無くなった資源は破棄する。確保しない。
    ///
    /// # 契約
    /// - 前: 列の資源の待機列で、待機中でないスレッドの項目は、その資源に数えた跡だけ。呼ぶのは settle の最後だけ @caller
    /// - 拒む: 列の資源が無いか跡の印が無ければ `Broken(WaitOnce)`、取り除いた数が跡の数と違えば `Broken(WaitOnce)`、固定の数が足りなければ `Broken(ObjectRefs)`。破棄の失敗は呼んだ関数の `Broken`
    /// - 後: 列の全ての資源で跡の印が消え、待機列には待機中のスレッドだけが登録順に残り、跡の数だけ固定が減る。保持も固定も無くなった資源は破棄して `ObjectReclaimed` を出す @test(waking_many_waits_that_share_another_target_compacts_that_queue_once) @test(a_released_object_is_reclaimed_when_its_last_waiter_is_woken)
    /// - 変える: self.objects, self.effects
    /// - 失敗: 変えうる self.objects, self.effects — 途中の資源で食い違えば、それまでの資源を詰めたまま `Broken` を返す (内部の障害で、状態はもう信用できない)
    /// - 不変: 待機列と待機の対象は一致し、固定の数と固定している者の数が一致する @inv(WAIT-1) @inv(OBJ-1)
    pub(crate) fn sweep_stale(&mut self, mut swept: Option<ObjectId>) -> Result<(), Error> {
        while let Some(object) = swept {
            let Kernel { objects, threads, .. } = self;
            let entry = objects.get_mut(object).ok_or(Error::Broken(Invariant::WaitOnce))?;
            let sweep = entry.sweep.take().ok_or(Error::Broken(Invariant::WaitOnce))?;
            swept = sweep.next;
            let removed = entry.waiters.retain(|waiter| threads.get(*waiter).is_some_and(|thread| matches!(thread.run, Run::Blocked(_))));
            if u32::try_from(removed).ok() != Some(sweep.stale) {
                return Err(Error::Broken(Invariant::WaitOnce));
            }
            if entry.drop_pins(sweep.stale)? {
                self.reclaim_object(object)?;
            }
        }
        Ok(())
    }

    /// 登録済みの待機の結果を確定する。スレッドはサービス中に戻る。
    ///
    /// # 契約
    /// - 前: `outcome` は `thread` の待機について成立した結果か時間切れ
    /// - 拒む: `thread` が待機中でなければ `Broken(WaitOnce)`。他は呼んだ関数の `Broken`
    /// - 後: 対象を消費し、`WaitDone` を予約した席で出し、登録を外して、スレッドがサービス中に戻る @test(waiters_are_woken_in_registration_order) @test(a_wait_times_out_exactly_once_at_its_deadline)
    /// - 変える: self.threads, self.objects, self.due, self.effects, self.timers
    /// - 失敗: 何も変えない
    /// - 不変: 待機の結果は一つだけ確定し、その通知は対象の破棄の通知より先に出る @inv(WAIT-1) @inv(FX-1)
    pub(crate) fn finish_wait(&mut self, thread: ThreadId, outcome: WaitOutcome) -> Result<(), Error> {
        self.finish_wait_except(thread, outcome, Leave::Now)
    }

    /// [`Kernel::finish_wait`] と同じく確定する。待機列からの外し方は `leave` ([`Kernel::detach_wait_except`])。
    ///
    /// # 契約
    /// - 前: `outcome` は `thread` の待機について成立した結果か時間切れ。`leave` が `Later` なら、`settling` は待機の対象の一つで、呼ぶのは `settle` だけ @caller
    /// - 拒む: `thread` が待機中でなければ `Broken(WaitOnce)`。他は呼んだ関数の `Broken`
    /// - 後: 対象を消費し、`WaitDone` を予約した席で出し、期限の列から外して (`Now` なら全ての待機列からも外し、`Later` なら他の対象に跡を数えて)、スレッドがサービス中に戻る @test(a_satisfied_wait_leaves_every_queue_while_blocked_ones_keep_their_order) @test(waiters_are_woken_in_registration_order)
    /// - 変える: self.threads, self.objects, self.due, self.effects, self.timers
    /// - 失敗: 何も変えない
    /// - 不変: 待機の結果は一つだけ確定し、その通知は対象の破棄の通知より先に出る @inv(WAIT-1) @inv(FX-1)
    fn finish_wait_except(&mut self, thread: ThreadId, outcome: WaitOutcome, leave: Leave<'_>) -> Result<(), Error> {
        let entry = self.threads.get_mut(thread).ok_or(Error::Broken(Invariant::WaitOnce))?;
        if !matches!(entry.run, Run::Blocked(_)) {
            return Err(Error::Broken(Invariant::WaitOnce));
        }
        let Run::Blocked(wait) = core::mem::replace(&mut entry.run, Run::Servicing) else {
            return Err(Error::Broken(Invariant::WaitOnce));
        };
        self.consume(wait.targets.as_slice(), outcome)?;
        // 結果の通知を、対象の破棄の通知より先に出す。
        self.effects.emit(Effect::WaitDone { thread, outcome })?;
        self.detach_wait_except(thread, &wait, leave)?;
        self.keep_spare(thread, wait)
    }

    /// 終わった待機の対象の列を空にして、スレッドに残す。次の待機が、その容量を使い回す。
    ///
    /// # 契約
    /// - 前: `wait` は `thread` が終えた待機
    /// - 拒む: `thread` が無ければ `Broken(WaitOnce)`
    /// - 後: 待機の対象の列を空にして、その容量を `thread` の使い回しの列にする @test(a_thread_reuses_the_room_of_its_earlier_wait)
    /// - 変える: self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 使い回しの列は空 @inv(WAIT-1)
    fn keep_spare(&mut self, thread: ThreadId, wait: Wait) -> Result<(), Error> {
        let Wait { mut targets, mode: _, due: _, interruptible: _, unset: _ } = wait;
        targets.clear();
        self.threads.get_mut(thread).ok_or(Error::Broken(Invariant::WaitOnce))?.spare = targets;
        Ok(())
    }

    /// 資源の数が変わった後、その資源を待つ待機を登録順に評価して確定する。
    ///
    /// 待機列を先頭から一度だけ走査する。成立した待機は確定し、成立しない待機は前へ寄せて残し、走査の後で
    /// 跡をまとめて閉じ、成立した数だけ固定を外す。成立しない待機が先頭に残っても、後ろの待機を起こすたびに
    /// 先頭から探し直さない (レビュー 40582d5 §4)。確定した待機が他の資源も対象にしていれば、その資源の待機列
    /// からはここで一本ずつ外さず、跡を数えて、最後に資源ごとに一度だけ走査して詰める (レビュー 3d324ba §3)。
    /// 手数は、この資源の待機列の長さと、確定した待機が対象にした他の資源の待機列の長さの和に比例する。
    /// 確保しない。
    ///
    /// # 契約
    /// - 前: 呼ぶ側が `object` の保持か固定を持つ (`signal` は保持を確かめ、`raise` の通知先は固定してある) @caller
    /// - 拒む: 待機列のスレッドが無いか待機中でなければ `Broken(WaitOnce)`。固定の数が食い違うか、確定した待機の固定を外して保持も固定も無くなれば `Broken(ObjectRefs)`。他は呼んだ関数の `Broken`
    /// - 後: `object` が残っていれば、その数が 0 になるか待機列の終わりまで、成立した待機を登録順に確定する。成立しない待機は登録順のまま待機列に残る。成立した待機の固定をまとめて外す (資源は呼ぶ側の保持か固定で残る)。確保しない @test(waiters_are_woken_in_registration_order) @test(a_released_object_is_reclaimed_when_its_last_waiter_is_woken) @test(a_satisfied_wait_leaves_every_queue_while_blocked_ones_keep_their_order)
    /// - 変える: self.threads, self.objects, self.due, self.effects, self.timers
    /// - 失敗: 何も変えない
    /// - 順序: 成立した待機は登録順に確定する @test(waiters_are_woken_in_registration_order) @test(a_satisfied_wait_leaves_every_queue_while_blocked_ones_keep_their_order)
    /// - 不変: 成立した待機を登録したまま残さない @inv(WAIT-2) @inv(WAIT-1)
    pub(crate) fn settle(&mut self, object: ObjectId) -> Result<(), Error> {
        let Some(entry) = self.objects.get(object) else { return Ok(()) };
        let len = entry.waiters.len();
        // 数が 0 なら、確定する待機も詰める跡も無い。通知のたびの手数を増やさない (待つ者が無ければ、下の繰り返しが
        // 一度も回らずに返る)。
        if entry.count() == 0 {
            return Ok(());
        }
        // `kept` より前は残す待機、`kept` から `read` の手前は確定した待機の跡、`read` から後はまだ見ていない待機。
        let (mut kept, mut read, mut released) = (0usize, 0usize, 0u32);
        // 確定した待機の跡を持つ、他の資源の列 (資源の `sweep` でつなぐ)。
        let mut swept = None;
        while read < len {
            let entry = self.objects.get(object).ok_or(Error::Broken(Invariant::WaitOnce))?;
            if entry.count() == 0 {
                break;
            }
            let thread = entry.waiters.get(read).copied().ok_or(Error::Broken(Invariant::WaitOnce))?;
            let waiter = self.threads.get(thread).ok_or(Error::Broken(Invariant::WaitOnce))?;
            let Run::Blocked(wait) = &waiter.run else { return Err(Error::Broken(Invariant::WaitOnce)) };
            match self.recheck(wait)? {
                Some(outcome) => {
                    self.finish_wait_except(thread, outcome, Leave::Later { settling: object, swept: &mut swept })?;
                    released = released.checked_add(1).ok_or(Error::Broken(Invariant::ObjectRefs))?;
                }
                None => {
                    // 前へ寄せるのは入れ替えで行う。待機列に同じスレッドが二度現れる時が無いので、途中で数が移ったときに
                    // set_count がたどっても、一つの待機を二度直さない。
                    if kept != read {
                        self.objects.get_mut(object).ok_or(Error::Broken(Invariant::WaitOnce))?.waiters.swap(kept, read, Invariant::WaitOnce)?;
                    }
                    kept = kept.saturating_add(1);
                }
            }
            read = read.saturating_add(1);
        }
        if released == 0 {
            return Ok(());
        }
        self.sweep_stale(swept)?;
        let entry = self.objects.get_mut(object).ok_or(Error::Broken(Invariant::WaitOnce))?;
        entry.waiters.close_gap(kept, read, Invariant::WaitOnce)?;
        // 数を変えた側 (保持者の signal、固定を持つタイマ・I/O・終了の通知、通信路) が保持か固定を持つので、
        // 確定した待機の固定を外しても資源は残る。破棄は、その側が保持か固定を外すところで起きる。
        if entry.drop_pins(released)? {
            return Err(Error::Broken(Invariant::ObjectRefs));
        }
        Ok(())
    }
}

/// 対象の数の並び `counts` (対象の順) から、待機が成立しているかを決める。Kernel の状態を見ない純粋な判定で、
/// Kani が対象 3 つまでの全ての数について確かめる (自前レビュー 282563c §R6: WAIT-1 に証明が一つも無かった)。
///
/// # 契約
/// - 拒む: `counts` が失敗を出せば、その失敗
/// - 後: 「どれか一つ」なら数が 1 以上の最初の対象の位置、「すべて」なら対象が一つ以上あり全ての数が 1 以上のとき `AllSignaled`。成立していなければ `None` @kani(a_wait_is_decided_by_the_counts_alone) @test(wait_all_takes_everything_at_once_or_nothing)
#[inline(always)]
pub(crate) fn decide(mode: WaitMode, counts: impl IntoIterator<Item = Result<u64, Error>>) -> Result<Option<WaitOutcome>, Error> {
    let mut first = None;
    let mut all = true;
    let mut any_target = false;
    for (index, count) in (0u32..=u32::MAX).zip(counts) {
        any_target = true;
        if count? == 0 {
            all = false;
        } else if first.is_none() {
            first = Some(index);
        }
    }
    Ok(match mode {
        WaitMode::Any => first.map(|index| WaitOutcome::Signaled { index }),
        WaitMode::All => (any_target && all).then_some(WaitOutcome::AllSignaled),
    })
}

persist_record!(Wait { 1 => targets, 2 => mode, 3 => due, 4 => interruptible } derived { unset: 0 });
persist_enum!(WaitMode { 1 => Any {}, 2 => All {} });
persist_enum!(Interruptible { 1 => Yes {}, 2 => No {} });
persist_enum!(WaitOutcome {
    1 => Signaled { 1 => index as index },
    2 => AllSignaled {},
    3 => TimedOut {},
    4 => Interrupted {},
});
