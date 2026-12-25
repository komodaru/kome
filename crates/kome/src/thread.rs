//! スレッド: 実行資格、待機、停止要求、終了。
//!
//! 状態は一つの排他的な列挙ではなく、独立した三つの部分で表す。
//!
//! - **実行**: 実行待ち / 実行中 (実行権を貸している) / サービス中 (Personality が
//!   API 呼び出しや例外を処理している) / 待機中。
//! - **停止要求**: 停止要求の数。待機中のスレッドにも停止を要求できる。
//! - **終了要求**: 実行中のスレッドへの終了要求は、実行権が返った時点で効く。
//!
//! TEB・TLS の配置、APC、signal、例外の規則は Personality が持つ。

use crate::save::{LoadError, Persist, Restore, Writer, persist_record, variant};
use crate::effect::Effect;
use crate::error::{Error, Invariant, Refusal, Resource};
use crate::id::{ObjectId, ProcessId, ThreadId};
use crate::kernel::Kernel;
use crate::object::Object;
use crate::process::{ExitCode, Life, Metered, wide};
use crate::sched::{Priority, WorkerId};
use crate::store::{List, TryClone};
use crate::wait::Wait;

/// 作った直後のスレッドの状態。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// すぐに実行待ちへ入る。
    Ready,
    /// 停止要求を一つ持った状態で始まる。
    Suspended,
}

impl TryClone for Run {
    /// # 契約
    /// - 拒む: 待機の対象の列を写す容量が取れなければ `Exhausted(..)`
    /// - 後: 等しい実行の状態
    fn try_clone(&self) -> Result<Run, Error> {
        Ok(match self {
            Run::Ready => Run::Ready,
            Run::Running { worker, stale, interrupted } => {
                Run::Running { worker: *worker, stale: *stale, interrupted: *interrupted }
            }
            Run::Servicing => Run::Servicing,
            Run::Blocked(wait) => Run::Blocked(wait.try_clone()?),
        })
    }
}

impl TryClone for Thread {
    /// # 契約
    /// - 拒む: 待機の対象の列を写す容量が取れなければ `Exhausted(..)`
    /// - 後: 使い回しの列の容量の他は等しい記録 (使い回しの列は空)
    fn try_clone(&self) -> Result<Thread, Error> {
        // 使い回すための容量は写さない (写しから復元したスレッドは、最初の待機で確保し直す)。
        let Thread { process, exit_signal, run, suspend, kill, run_gen, executed, priority, turn, queued, spare: _ } = self;
        Ok(Thread {
            process: *process,
            exit_signal: *exit_signal,
            run: run.try_clone()?,
            suspend: *suspend,
            kill: *kill,
            run_gen: *run_gen,
            executed: *executed,
            priority: *priority,
            turn: *turn,
            queued: *queued,
            spare: List::new(),
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Run {
    /// 実行権を待っている。
    Ready,
    /// 実行権を貸している。
    Running {
        worker: WorkerId,
        /// 権限を減らす変更より前の世代で実行しているか。
        stale: bool,
        /// この実行に対して中断を要求済みか。
        interrupted: bool,
    },
    /// Personality が処理している。実行権は貸さない。
    Servicing,
    /// 待機を登録している。
    Blocked(Wait),
}

/// スレッドの実行の状態。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadPhase {
    /// 実行権を待っている。
    Ready,
    /// 実行権を貸している。
    Running,
    /// Personality が処理している。
    Servicing,
    /// 待機している。
    Blocked,
}

/// スレッドが作られたときに返すもの: スレッドと、終了時に数が 1 になる資源 (数は kome が決める)。
pub type ThreadCreated = (ThreadId, ObjectId);

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Thread {
    pub(crate) process: ProcessId,
    pub(crate) exit_signal: ObjectId,
    pub(crate) run: Run,
    pub(crate) suspend: u32,
    pub(crate) kill: Option<ExitCode>,
    /// 実行権を貸した回数。貸すたびに進む。
    pub(crate) run_gen: u64,
    /// 実行した量の累計。
    pub(crate) executed: u64,
    pub(crate) priority: Priority,
    /// 実行待ちになった順番。同じ優先度の中で、小さいものから貸す。
    pub(crate) turn: u64,
    /// 実行待ちの列 ([`crate::runq`]) の中の位置。列に無ければ `None`。
    pub(crate) queued: Option<usize>,
    /// 前の待機が使った対象の列 (中身は空)。次の待機が、その容量を使い回す。
    pub(crate) spare: List<ObjectId>,
}

impl Kernel {
    /// スレッドと、その終了時に数が 1 になる資源を作る。資源の数は kome が決める: `signal` でも、タイマや
    /// I/O の通知先としても変えられない (`Refused(DrivenObject)`。終わっていないスレッドを終わったと見せる、
    /// 終わったスレッドの通知を下ろす、のどちらもできない)。資源は誰も保持しない状態で作るので、終了を
    /// 待つプロセスへは [`Kernel::retain_object`] で保持を渡す (保持していない資源の待機は `Refused(NotHeld)`)。
    ///
    /// # 契約
    /// - 拒む: `process` が生きていなければ `Stale`/`Foreign`、終了中なら `Refused`。プロセスのスレッドが割り当てに達していれば `Exhausted(ProcessThreads)`。表・実行待ちの列・`Effect` の席が取れなければ `Exhausted(..)` @test(limits_are_refusals) @test(a_quota_bounds_one_process_and_leaves_the_others_alone)
    /// - 後: `process` に属する新しいスレッドと、終了時に数が 1 になる、kome が数を決める資源を返す @test(an_exit_signal_moves_only_with_the_exit)。`Start::Ready` なら実行待ちの列に入り、`Start::Suspended` なら停止要求を一つ持つ @test(process_is_created_run_exited_and_reclaimed) @test(suspension_combines_with_every_run_state)
    /// - 変える: self.processes, self.threads, self.objects, self.ready, self.seq, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 終了の通知 `ThreadExited` と資源の破棄の席を、作るときに予約する @test(a_full_effect_queue_refuses_before_accepting)
    /// - 不変: プロセスとスレッドの所属は相互に一致する @inv(PROC-1) @inv(RUN-2) @inv(OBJ-1) @inv(FX-1)
    pub fn create_thread(&mut self, process: ProcessId, start: Start) -> Result<ThreadCreated, Error> {
        let count = wide(self.alive(process)?.threads.len());
        self.ceiling(process, Metered::Threads).admit(count, count.saturating_add(1), Resource::ProcessThreads)?;
        let owner = self.alive_mut(process)?;
        owner.threads.reserve(1)?;
        self.threads.reserve()?;
        self.objects.reserve()?;
        let total = usize::try_from(self.threads.len()).unwrap_or(usize::MAX).saturating_add(1);
        self.ready.reserve_total(total)?;
        // 終了通知の資源の破棄と、スレッドの終了と、実行中のスレッドへの中断の要求 (スレッドが生きて
        // いる間ずっと持つ。貸すときに取ると、資源で席が尽きたときに貸せなくなる。レビュー e1a4c2c §2.5)。
        self.effects.promise(3)?;
        let exit_signal = self.objects.insert_reserved(Object::driven(false))?;
        let suspend = match start {
            Start::Ready => 0,
            Start::Suspended => 1,
        };
        let thread = self.threads.insert_reserved(Thread {
            process,
            exit_signal,
            run: Run::Ready,
            suspend,
            kill: None,
            run_gen: 0,
            executed: 0,
            priority: Priority::DEFAULT,
            turn: 0,
            queued: None,
            spare: List::new(),
        })?;
        let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        owner.threads.push_reserved(thread, Invariant::ProcessTree)?;
        if suspend == 0 {
            self.enqueue(thread)?;
        }
        Ok((thread, exit_signal))
    }

    /// サービス中のスレッドを実行待ちへ戻す。
    ///
    /// # 契約
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`、サービス中でなければ `Refused(NotServicing)` @test(continue_requires_a_servicing_thread)
    /// - 後: スレッドが実行待ちになり、停止要求が無ければ列の末尾に入る @test(continue_requires_a_servicing_thread) @test(threads_run_in_fifo_order_and_a_preempted_thread_goes_to_the_back)
    /// - 変える: self.threads, self.ready, self.seq
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 同じ優先度のスレッドは実行待ちになった順に貸す @test(threads_run_in_fifo_order_and_a_preempted_thread_goes_to_the_back)
    /// - 不変: 列はいま貸せるスレッドをちょうど一度ずつ含む @inv(RUN-2)
    pub fn continue_thread(&mut self, thread: ThreadId) -> Result<(), Error> {
        let entry = self.threads.find_mut(thread, &self.lineage)?;
        if entry.run != Run::Servicing {
            return Err(Error::Refused(Refusal::NotServicing));
        }
        entry.run = Run::Ready;
        if entry.suspend == 0 { self.enqueue(thread) } else { Ok(()) }
    }

    /// 停止要求を一つ増やす。増やす前の数を返す。
    ///
    /// 実行中のスレッドには中断を要求する。止まるのは実行権が返った時点である。
    ///
    /// # 契約
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`、停止要求の数が溢れれば `Refused(SuspendOverflow)` @test(a_foreign_id_is_refused_in_every_position)
    /// - 後: 増やす前の数を返し、停止要求が一つ増える。実行待ちなら列から外れ、実行中なら中断を一度だけ要求する @test(suspension_combines_with_every_run_state) @test(a_second_suspension_of_a_waiting_to_run_thread_only_counts)
    /// - 変える: self.threads, self.ready, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 実行中のスレッドが止まるのは実行権が返った時点 @test(each_stop_reason_decides_where_the_thread_goes)
    /// - 不変: 停止要求のあるスレッドは列に無い @inv(RUN-2) @inv(FX-1)
    pub fn suspend_thread(&mut self, thread: ThreadId) -> Result<u32, Error> {
        let entry = self.threads.find_mut(thread, &self.lineage)?;
        let previous = entry.suspend;
        entry.suspend = previous.checked_add(1).ok_or(Error::Refused(Refusal::SuspendOverflow))?;
        let (process, queued) = (entry.process, entry.queued);
        match entry.run {
            Run::Ready if previous == 0 => self.leave(thread, process, queued)?,
            Run::Running { .. } => self.interrupt(thread)?,
            Run::Ready | Run::Servicing | Run::Blocked(_) => {}
        }
        Ok(previous)
    }

    /// 停止要求を一つ減らす。減らす前の数を返す。
    ///
    /// # 契約
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`、停止要求が無ければ `Refused(NotSuspended)` @test(suspension_combines_with_every_run_state)
    /// - 後: 減らす前の数を返し、停止要求が一つ減る。0 になった実行待ちのスレッドは列の末尾に入る @test(suspension_combines_with_every_run_state) @test(threads_held_back_by_old_runs_return_in_their_original_order)
    /// - 変える: self.threads, self.ready, self.seq
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: なし
    /// - 不変: 列はいま貸せるスレッドをちょうど一度ずつ含む @inv(RUN-2)
    pub fn unsuspend_thread(&mut self, thread: ThreadId) -> Result<u32, Error> {
        let entry = self.threads.find_mut(thread, &self.lineage)?;
        let previous = entry.suspend;
        entry.suspend = previous.checked_sub(1).ok_or(Error::Refused(Refusal::NotSuspended))?;
        if entry.suspend == 0 && entry.run == Run::Ready {
            self.enqueue(thread)?;
        }
        Ok(previous)
    }

    /// スレッドを終了させる。実行中なら、実行権が返った時点で終了する。
    ///
    /// プロセスの最後のスレッドが終了すると、プロセスも同じ終了コードで終了する。
    ///
    /// # 契約
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign` @test(a_foreign_id_is_refused_in_every_position)
    /// - 後: 実行中でなければすぐ終わり、待機・列から外れ、終了の資源の数が 1 になり `ThreadExited` を出す。最後のスレッドならプロセスも同じ終了コードで終わる。実行中なら終了を要求し、中断を一度だけ求める @test(terminating_a_blocked_thread_removes_its_wait) @test(process_is_created_run_exited_and_reclaimed) @test(each_stop_reason_decides_where_the_thread_goes)
    /// - 変える: self.threads, self.processes, self.objects, self.ready, self.due, self.effects, self.ios, self.channels, self.channel_bytes, self.backings, self.backing_bytes, self.timers
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 実行中のスレッドは実行権が返った時点で終わり、終わるのは一度だけ @test(each_stop_reason_decides_where_the_thread_goes) @tla(ProcessExit:KilledAreInterrupted)
    /// - 不変: 終了したスレッドは所属・待機・列のどこにも残らない @inv(PROC-1) @inv(WAIT-1) @inv(RUN-1) @inv(RUN-2) @inv(OBJ-1) @inv(FX-1)
    pub fn terminate_thread(&mut self, thread: ThreadId, code: ExitCode) -> Result<(), Error> {
        let entry = self.threads.find_mut(thread, &self.lineage)?;
        match entry.run {
            Run::Running { .. } => {
                entry.kill = entry.kill.or(Some(code));
                self.interrupt(thread)
            }
            Run::Ready | Run::Servicing | Run::Blocked(_) => self.exit_thread_now(thread, code),
        }
    }

    /// スレッドの実行の状態。
    ///
    /// # 契約
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`
    /// - 後: 実行の状態 (実行待ち・実行中・サービス中・待機中) @test(suspension_combines_with_every_run_state)
    /// - 順序: なし
    pub fn thread_phase(&self, thread: ThreadId) -> Result<ThreadPhase, Error> {
        let entry = self.threads.find(thread, &self.lineage)?;
        Ok(match entry.run {
            Run::Ready => ThreadPhase::Ready,
            Run::Running { .. } => ThreadPhase::Running,
            Run::Servicing => ThreadPhase::Servicing,
            Run::Blocked(_) => ThreadPhase::Blocked,
        })
    }

    /// 停止要求の数。
    ///
    /// # 契約
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`
    /// - 後: 停止要求の数 @test(a_second_suspension_of_a_waiting_to_run_thread_only_counts)
    /// - 順序: なし
    pub fn suspend_count(&self, thread: ThreadId) -> Result<u32, Error> {
        Ok(self.threads.find(thread, &self.lineage)?.suspend)
    }

    /// スレッドが所属するプロセス。
    ///
    /// # 契約
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`
    /// - 後: スレッドが所属するプロセス @test(continue_requires_a_servicing_thread)
    /// - 順序: なし
    pub fn process_of(&self, thread: ThreadId) -> Result<ProcessId, Error> {
        Ok(self.threads.find(thread, &self.lineage)?.process)
    }

    /// スレッドが実行した量の累計。
    ///
    /// # 契約
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`
    /// - 後: 実行した量の累計 @test(threads_run_in_fifo_order_and_a_preempted_thread_goes_to_the_back)
    /// - 順序: 値は減らない @test(every_property_holds_for_any_operation_sequence)
    pub fn executed(&self, thread: ThreadId) -> Result<u64, Error> {
        Ok(self.threads.find(thread, &self.lineage)?.executed)
    }

    /// 実行中のスレッドの worker へ中断を要求する。一度の実行につき一度だけ出す。
    ///
    /// # 契約
    /// - 前: 中断の `Effect` の席はスレッドを作るときに予約してあり、スレッドが終わるまで持つ @caller
    /// - 拒む: `thread` が無ければ `Broken(RunOnePermit)`
    /// - 後: 実行中でまだ中断を求めていなければ、求めた印を付けて `Interrupt` を一度出す。他の状態なら何もしない @test(an_interrupt_reaches_the_running_worker_without_the_lock)
    /// - 変える: self.threads, self.effects
    /// - 失敗: 何も変えない
    /// - 不変: 一度の実行につき中断は一度だけ出す @inv(RUN-1) @inv(FX-1)
    pub(crate) fn interrupt(&mut self, thread: ThreadId) -> Result<(), Error> {
        let entry = self.threads.get_mut(thread).ok_or(Error::Broken(Invariant::RunOnePermit))?;
        let run = crate::sched::RunGen::new(entry.run_gen);
        match &mut entry.run {
            Run::Running { worker, interrupted, .. } if !*interrupted => {
                *interrupted = true;
                let worker = *worker;
                // 席はスレッドを作るときに予約してある。
                self.effects.emit_interrupt(worker, thread, run)
            }
            Run::Running { .. } | Run::Ready | Run::Servicing | Run::Blocked(_) => Ok(()),
        }
    }

    /// 実行中でないスレッドを終了させ、記録を回収する。
    ///
    /// # 契約
    /// - 前: `thread` は実行中でない
    /// - 拒む: `thread` が無いか実行中なら `Broken(RunOnePermit)`。所属の記録が食い違えば `Broken(ProcessTree)`。他は呼んだ関数の `Broken`
    /// - 後: スレッドの記録を消し、列・待機から外し、終了の資源を立てて固定を外し、`ThreadExited` を出す。最後のスレッドならプロセスを終わらせる @test(terminating_a_blocked_thread_removes_its_wait) @test(process_is_created_run_exited_and_reclaimed)
    /// - 変える: self.threads, self.processes, self.objects, self.ready, self.due, self.effects, self.ios, self.channels, self.channel_bytes, self.backings, self.backing_bytes, self.timers
    /// - 失敗: 何も変えない
    /// - 不変: 終了したスレッドは所属・待機・列のどこにも残らない @inv(PROC-1) @inv(WAIT-1) @inv(RUN-2) @inv(OBJ-1) @inv(FX-1)
    pub(crate) fn exit_thread_now(&mut self, thread: ThreadId, code: ExitCode) -> Result<(), Error> {
        if matches!(self.threads.get(thread).map(|entry| &entry.run), Some(Run::Running { .. }) | None) {
            return Err(Error::Broken(Invariant::RunOnePermit));
        }
        let entry = self.threads.remove(thread).ok_or(Error::Broken(Invariant::ProcessTree))?;
        match entry.run {
            Run::Ready => {
                if entry.suspend == 0 {
                    self.leave(thread, entry.process, entry.queued)?;
                }
            }
            Run::Blocked(wait) => {
                self.detach_wait(thread, &wait)?;
                self.effects.forgo(1)?;
            }
            Run::Servicing => {}
            Run::Running { .. } => return Err(Error::Broken(Invariant::RunOnePermit)),
        }
        // 中断の要求の席。実行中でないスレッドの要求はキューに無い (実行の終わりに外してある)。
        self.effects.forgo(1)?;
        let process = entry.process;
        let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        owner.threads.remove_first(|member| *member == thread).ok_or(Error::Broken(Invariant::ProcessTree))?;
        let last = owner.threads.is_empty();
        if last && owner.life == Life::Alive {
            owner.life = Life::Exiting(code);
        }
        self.raise(entry.exit_signal)?;
        self.unpin(entry.exit_signal)?;
        self.effects.emit(Effect::ThreadExited { thread, process, code })?;
        if last { self.finish_process(process) } else { Ok(()) }
    }
}

persist_record!(Thread { 1 => process, 2 => exit_signal, 3 => run, 4 => suspend, 5 => kill, 6 => run_gen, 7 => executed, 8 => priority, 9 => turn } derived { queued: None, spare: List::new() });

/// 実行中のスレッドは保存しない。保存は実行権を貸していないときだけ受け付ける。
impl Persist for Run {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        match self {
            Run::Ready => out.field(1, &None::<Wait>),
            Run::Running { .. } => Err(Error::Broken(Invariant::RunOnePermit)),
            Run::Servicing => out.field(2, &None::<Wait>),
            Run::Blocked(wait) => {
                out.number(3)?;
                out.chunk(|out| wait.save(out))
            }
        }
    }
}

impl Restore for Run {
    fn load(input: &[u8]) -> Result<Run, LoadError> {
        match variant(input)? {
            (1, []) => Ok(Run::Ready),
            (2, []) => Ok(Run::Servicing),
            (3, wait) => Wait::load(wait).map(Run::Blocked),
            (1 | 2, [..]) => Err(LoadError::Malformed),
            (0 | 4..=u64::MAX, [..]) => Err(LoadError::Newer),
        }
    }
}
