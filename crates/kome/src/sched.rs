//! 実行権: ゲスト命令を実行する worker へ貸す、複製できない資格。
//!
//! 制御状態を更新するのは単一 writer だが、ゲストの命令実行とメモリアクセスは worker が
//! 行う。kome は worker に [`RunPermit`] を貸し、貸し出しを自分でも記録する。worker は
//! 理由を付けて実行権を返す。kome は対象と世代を照合し、二重実行と古い実行結果の受理を
//! 防ぐ (台帳 RUN-1)。
//!
//! 実行権は複製できない。下の二つは `Budget` (複製できる) か `RunPermit` かだけが違う。
//!
//! ```
//! fn twice(budget: kome::Budget) -> (kome::Budget, kome::Budget) { (budget.clone(), budget) }
//! ```
//!
//! ```compile_fail
//! fn twice(permit: kome::RunPermit) -> (kome::RunPermit, kome::RunPermit) { (permit.clone(), permit) }
//! ```
//!
//! 実行権は kome の外では作れない。
//!
//! ```compile_fail
//! fn forge(other: &kome::RunPermit) -> kome::RunPermit { kome::RunPermit { ..*other } }
//! ```
//!
//! 返した実行権は二度使えない。拒否された実行権だけは、返ってきた値から取り戻せる
//! ([`NotRelinquished`])。下の二つは二度目の呼び出しの有無だけが違う。
//!
//! ```
//! fn once(kernel: &mut kome::Kernel, permit: kome::RunPermit) {
//!     let zero = kome::Budget::new(0);
//!     let _ = kernel.relinquish(permit, kome::Stop::Trap, zero);
//! }
//! ```
//!
//! ```compile_fail
//! fn twice(kernel: &mut kome::Kernel, permit: kome::RunPermit) {
//!     let zero = kome::Budget::new(0);
//!     let _ = kernel.relinquish(permit, kome::Stop::Trap, zero);
//!     let _ = kernel.relinquish(permit, kome::Stop::Trap, zero);
//! }
//! ```

use crate::error::{Error, Invariant, Refusal, Resource};
use crate::id::{ProcessId, ThreadId};
use crate::kernel::{InstanceId, Kernel, Lent};
use crate::mem::{MapGen, MemFault};
use crate::process::ExitCode;
use crate::thread::Run;

/// 実行量。単位はゲスト命令数など、最適化で変わらないものを実行器が選ぶ。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Budget(u64);

impl Budget {
    /// 数値から作る。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実行量が `units` @test(each_stop_reason_decides_where_the_thread_goes)
    #[must_use]
    pub const fn new(units: u64) -> Budget {
        Budget(units)
    }

    /// 実行量の数値。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実行量の数値 @test(each_stop_reason_decides_where_the_thread_goes)
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// ゲスト命令を実行するホスト側の worker の識別。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WorkerId(u32);

impl WorkerId {
    /// 数値から作る。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数値が `value` の worker の識別 @test(a_worker_holds_one_permit_and_a_thread_is_lent_once)
    #[must_use]
    pub const fn new(value: u32) -> WorkerId {
        WorkerId(value)
    }

    /// 識別の数値。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 識別の数値 @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// 一回の実行 (実行権を貸してから返すまで) の番号。一つの `Kernel` の中で、スレッドをまたいで
/// 一意である。worker へ届く中断の要求 ([`crate::Effect::Interrupt`]) は、この番号だけで実行を名指しできる。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RunGen(u64);

impl RunGen {
    /// # 契約
    /// - 前: `value` はこの `Kernel` が貸した実行の通し番号
    /// - 後: その番号の実行
    pub(crate) const fn new(value: u64) -> RunGen {
        RunGen(value)
    }

    /// 記録と診断のための数値。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実行の番号。一つの `Kernel` の中でスレッドをまたいで一意 @test(run_counts_follow_grants)
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// 一つのスレッドを一度だけ実行する資格。複製できず、kome の外では作れない。
#[must_use = "実行権は Kernel::relinquish で返さなければならない"]
#[derive(Debug, PartialEq, Eq)]
pub struct RunPermit {
    instance: InstanceId,
    thread: ThreadId,
    process: ProcessId,
    worker: WorkerId,
    run: RunGen,
    map: MapGen,
    budget: Budget,
}

impl RunPermit {
    /// 貸した実行インスタンス。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 貸した実行インスタンス @test(a_permit_given_to_the_wrong_kernel_comes_back)
    #[must_use]
    pub const fn instance(&self) -> InstanceId {
        self.instance
    }

    /// 実行するスレッド。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実行するスレッド @test(a_worker_holds_one_permit_and_a_thread_is_lent_once)
    #[must_use]
    pub const fn thread(&self) -> ThreadId {
        self.thread
    }

    /// スレッドのプロセス (アドレス空間の持ち主)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: スレッドのプロセス @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn process(&self) -> ProcessId {
        self.process
    }

    /// 実行を担当する worker。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実行を担当する worker @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn worker(&self) -> WorkerId {
        self.worker
    }

    /// このスレッドの何回目の実行か。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: この実行の番号 @test(run_counts_follow_grants)
    #[must_use]
    pub const fn run(&self) -> RunGen {
        self.run
    }

    /// 貸した時点のアドレス空間の世代。実行器はこの世代で検証したマッピングだけを使う。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 貸した時点のアドレス空間の世代 @test(the_map_generation_counts_changes)
    #[must_use]
    pub const fn map(&self) -> MapGen {
        self.map
    }

    /// 実行してよい量。実行器は区切りごとに検査し、使い切ったら実行権を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実行してよい量 (`Limits::quantum`) @test(each_stop_reason_decides_where_the_thread_goes)
    #[must_use]
    pub const fn budget(&self) -> Budget {
        self.budget
    }
}

/// 実行の優先度。値が大きいスレッドへ先に実行権を貸す。同じ値の中では、先に実行待ちに
/// なったものから貸す。
///
/// kome が持つのは、この固定の順序だけである。値をいつ上げ下げするか、実行中のスレッドを
/// いつ止めて譲らせるか ([`Kernel::preempt_thread`]) は Personality が決める。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Priority(u8);

impl Priority {
    /// 作った直後のスレッドの優先度 (中央の値)。
    pub const DEFAULT: Priority = Priority(128);

    /// 数値から作る。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 値が `level` の優先度 @test(the_highest_priority_runs_first_and_equals_run_in_order)
    #[must_use]
    pub const fn new(level: u8) -> Priority {
        Priority(level)
    }

    /// 優先度の数値。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 優先度の数値 @test(the_highest_priority_runs_first_and_equals_run_in_order)
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// 実行器が止まって、実行権を返す理由。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// 貸した実行量を使い切った。スレッドは実行待ちの末尾へ戻る。
    /// 実行した量が貸した量に届いていなければ拒否する。
    BudgetExhausted,
    /// ゲストが実行を譲った。スレッドは実行待ちの末尾へ戻る。
    Yielded,
    /// 中断の要求 ([`crate::Effect::Interrupt`]) に応じた。スレッドは実行待ちへ戻る
    /// (停止要求があれば貸さず、終了要求があれば終了する)。要求していない実行なら拒否する。
    Interrupted,
    /// API 呼び出し、停止命令、メモリ以外の例外など、Personality の処理が必要になった。
    Trap,
    /// ゲストのメモリアクセスが失敗した。Personality が配送を決める。
    Fault(MemFault),
    /// ゲストがスレッドの終了まで実行した。スレッドはこの終了コードで終了する。
    Exited(ExitCode),
}

/// 実行権を返した後に、スレッドをどうするか。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// 実行待ちの末尾へ戻す。
    Requeue,
    /// サービス中にする。
    Service,
    /// 終了させる。
    Exit(ExitCode),
}

/// その理由で実行権を返してよいか。受理する前の検査で、整数だけで決まる。
///
/// # 契約
/// - 前: なし
/// - 拒む: 使い切っていないのに `BudgetExhausted` なら `BudgetRemains`、中断を求めていないのに `Interrupted` なら `NotInterrupted`
/// - 後: 他の理由は受け付ける @kani(a_stop_reason_is_accepted_only_when_it_fits)
pub(crate) const fn stop_allowed(stop: Stop, interrupted: bool, lent: Budget, consumed: Budget) -> Result<(), Refusal> {
    match stop {
        Stop::BudgetExhausted if consumed.0 < lent.0 => Err(Refusal::BudgetRemains),
        Stop::Interrupted if !interrupted => Err(Refusal::NotInterrupted),
        Stop::BudgetExhausted | Stop::Yielded | Stop::Interrupted | Stop::Trap | Stop::Fault(_) | Stop::Exited(_) => Ok(()),
    }
}

/// 受理した後のスレッドの行き先。実行中に受けた終了要求 `kill` が、どの理由よりも先に効く。
///
/// # 契約
/// - 前: なし
/// - 後: 終了要求があればその終了。なければ `Exited` は終了、`Trap` と `Fault` はサービス中、他は実行待ち @test(each_stop_reason_decides_where_the_thread_goes)
pub(crate) const fn after_stop(stop: Stop, kill: Option<ExitCode>) -> Next {
    match (kill, stop) {
        (Some(code), _) | (None, Stop::Exited(code)) => Next::Exit(code),
        (None, Stop::Trap | Stop::Fault(_)) => Next::Service,
        (None, Stop::BudgetExhausted | Stop::Yielded | Stop::Interrupted) => Next::Requeue,
    }
}

/// 実行権の返却が成功しなかった理由。受理する前の拒否と、受理した後の障害を区別する。
///
/// 受理する前に拒否した実行権は消費しない。届け先を間違えた実行権は、ここから取り出して
/// 正しい実行インスタンスへ返せる。
#[must_use = "拒否された実行権は into_permit で取り戻す"]
#[derive(Debug, PartialEq, Eq)]
pub enum NotRelinquished {
    /// 受理する前に拒否した。状態は変わっていない。実行権は消費していない。
    Rejected(RunPermit, Error),
    /// 受理して状態を更新する途中で、内部の障害を見つけた。実行権は消費した。
    Failed(Error),
}

impl NotRelinquished {
    /// 理由。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 拒否か障害の理由 @test(a_stop_that_does_not_fit_the_run_is_refused_and_the_permit_comes_back)
    #[must_use]
    pub const fn error(&self) -> Error {
        match self {
            NotRelinquished::Rejected(_, error) | NotRelinquished::Failed(error) => *error,
        }
    }

    /// 拒否された実行権を取り戻す。受理した後の障害なら、実行権は消費済みで `None`。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 受理した後の障害なら `None` (実行権は消費済み) @test(a_failure_after_acceptance_consumes_the_permit)
    /// - 後: 受理する前に拒否した実行権 @test(a_permit_given_to_the_wrong_kernel_comes_back)
    #[must_use]
    pub fn into_permit(self) -> Option<RunPermit> {
        match self {
            NotRelinquished::Rejected(permit, _) => Some(permit),
            NotRelinquished::Failed(_) => None,
        }
    }
}

/// 実行権を返した後のスレッド。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadFate {
    /// 実行待ちへ戻った (停止要求があれば、解除されるまで実行権は貸さない)。
    Ready,
    /// サービス中になった。Personality が処理して [`Kernel::continue_thread`] などを呼ぶ。
    Servicing,
    /// 終了した。実行中に受けた終了要求によるか、ゲストが終了まで実行した ([`Stop::Exited`])。
    Exited(ExitCode),
}

impl Kernel {
    /// 貸せるスレッドがあれば、優先度が最も高いものの中で、最も先に実行待ちになったものの
    /// 実行権を `worker` へ貸す。
    ///
    /// 権限を減らす変更の後、古い世代で実行中のスレッドが残っているプロセスの
    /// スレッドへは貸さない (台帳 MEM-3)。手数は、実行待ちのスレッドの数の対数で済む。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `worker` が実行権を持っていれば `Refused(WorkerBusy)`、worker の数が上限なら `Exhausted(Workers)`。実行の番号が尽きれば `Exhausted(..)`。`Effect` の席が尽きていても拒まない (中断の席はスレッドを作ったときに確保してある) @test(a_worker_holds_one_permit_and_a_thread_is_lent_once) @test(creating_objects_until_the_seats_run_out_never_stops_a_grant) @test(lending_without_room_in_the_table_changes_nothing)
    /// - 後: 貸せるスレッドが無ければ `None`。あれば優先度が最も高い中で最も先に実行待ちになったスレッドを実行中にし、その実行権を返す @test(the_highest_priority_runs_first_and_equals_run_in_order) @test(threads_run_in_fifo_order_and_a_preempted_thread_goes_to_the_back)
    /// - 変える: self.ready, self.threads, self.running, self.seq
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 一つのスレッドに実行権は一つ、一つの worker にも一つ。古い世代の実行が残るプロセスへは貸さない @tla(RunPermits:OneWorkerOnePermit) @tla(RunPermits:NoOvertake) @tla(MemBarrier:NoLendBehindBarrier)
    /// - 不変: 実行権の数は実行中のスレッドと一致する @inv(RUN-1) @inv(RUN-2) @inv(MEM-3) @inv(FX-1)
    pub fn grant(&mut self, worker: WorkerId) -> Result<Option<RunPermit>, Error> {
        self.worker_free(worker)?;
        // 列の先頭が、貸せるスレッドの中で最も先に貸すものである ([`crate::runq`])。
        let at = 0;
        if self.ready.is_empty() {
            return Ok(None);
        }
        self.lend(worker, at).map(Some)
    }

    /// 実行待ちの `thread` を名指しして、実行権を `worker` へ貸す。
    ///
    /// 順序をホストが決める実行 (決まった順序の再現、順序の探索) に使う。優先度と待ち順は
    /// 見ない。貸せる状態でなければ `Refused(NotReady)`、古い世代の実行が残るプロセスなら
    /// `Refused(Barrier)` (台帳 MEM-3)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`。`worker` が実行権を持っていれば `Refused(WorkerBusy)`、worker の数が上限なら `Exhausted(Workers)`。実行待ちでないか停止要求があれば `Refused(NotReady)`、古い世代の実行が残るプロセスなら `Refused(Barrier)`。番号が尽きれば `Exhausted(..)` @test(a_named_grant_ignores_the_order_but_not_the_rules)
    /// - 後: `thread` を実行中にし、その実行権を返す。優先度と待ち順は見ない @test(a_named_grant_ignores_the_order_but_not_the_rules)
    /// - 変える: self.ready, self.threads, self.running, self.seq
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 一つのスレッドに実行権は一つ @tla(RunPermits:LentWhileRunning)
    /// - 不変: 実行権の数は実行中のスレッドと一致する @inv(RUN-1) @inv(RUN-2) @inv(MEM-3) @inv(FX-1)
    pub fn grant_thread(&mut self, worker: WorkerId, thread: ThreadId) -> Result<RunPermit, Error> {
        let entry = self.threads.find(thread, &self.lineage)?;
        self.worker_free(worker)?;
        if entry.run != Run::Ready || entry.suspend != 0 {
            return Err(Error::Refused(Refusal::NotReady));
        }
        // 貸せる状態で列に無いのは、プロセスに古い世代の実行が残っているときだけである。
        let at = entry.queued.ok_or(Error::Refused(Refusal::Barrier))?;
        self.lend(worker, at)
    }

    /// いま貸せるスレッドの `at` 番目。0 番目は [`Kernel::grant`] が次に貸すスレッドである。
    /// 1 番目から後の並びは、同じ入力列なら同じだが、貸す順でも待った順でもない。
    /// 順序をホストが決めるときに、貸す候補を数えるのに使う。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `at` が貸せるスレッドの数以上なら `None`
    /// - 後: いま貸せるスレッドの `at` 番目。0 番目は `grant` が次に貸すスレッド @test(the_run_queue_lends_in_the_same_order_as_a_scan_of_every_thread)
    /// - 順序: なし
    #[must_use]
    pub fn ready_thread(&self, at: usize) -> Option<ThreadId> {
        self.ready.get(at).map(|waiting| waiting.thread)
    }

    /// 実行中の `thread` へ中断を要求する (優先度の高いスレッドへ譲らせる、時間切れにする)。
    /// 一度の実行につき、中断の要求は一度だけ出る。実行中でなければ `Refused(NotRunning)`。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`、実行中でなければ `Refused(NotRunning)`
    /// - 後: まだ求めていなければ `Interrupt` を一度出す @test(threads_run_in_fifo_order_and_a_preempted_thread_goes_to_the_back)
    /// - 変える: self.threads, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 一度の実行につき中断の要求は一度だけ @tla(RunPermits:InterruptOnce)
    /// - 不変: 中断の席はスレッドを作るときに予約してあり、スレッドが終わるまで持つ (貸すときには確保しない) @inv(FX-1) @inv(RUN-1)
    pub fn preempt_thread(&mut self, thread: ThreadId) -> Result<(), Error> {
        match self.threads.find(thread, &self.lineage)?.run {
            Run::Running { .. } => self.interrupt(thread),
            Run::Ready | Run::Servicing | Run::Blocked(_) => Err(Error::Refused(Refusal::NotRunning)),
        }
    }

    /// 優先度を変える。変える前の値を返す。実行待ちになった順番は変えない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`
    /// - 後: 変える前の優先度を返し、優先度が `priority` になり、列の中なら正しい位置へ動く。待ち順は変えない @test(the_highest_priority_runs_first_and_equals_run_in_order)
    /// - 変える: self.threads, self.ready
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: なし
    /// - 不変: 列の先頭が最も先に貸すスレッド @inv(RUN-2)
    pub fn set_priority(&mut self, thread: ThreadId, priority: Priority) -> Result<Priority, Error> {
        let entry = self.threads.find_mut(thread, &self.lineage)?;
        let previous = core::mem::replace(&mut entry.priority, priority);
        let queued = entry.queued;
        if let Some(at) = queued {
            self.requeue(at, priority)?;
        }
        Ok(previous)
    }

    /// 優先度。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `thread` が生きていなければ `Stale`/`Foreign`
    /// - 後: いまの優先度 @test(the_highest_priority_runs_first_and_equals_run_in_order)
    /// - 順序: なし
    pub fn priority(&self, thread: ThreadId) -> Result<Priority, Error> {
        Ok(self.threads.find(thread, &self.lineage)?.priority)
    }

    /// `worker` が実行権を持っておらず、worker の数に空きがあるか。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `worker` が実行権を持っていれば `Refused(WorkerBusy)`、worker の数が上限なら `Exhausted(Workers)` @test(a_worker_holds_one_permit_and_a_thread_is_lent_once)
    /// - 後: `worker` に実行権を貸せる
    fn worker_free(&self, worker: WorkerId) -> Result<(), Error> {
        if self.running.iter().any(|lent| lent.worker == worker) {
            return Err(Error::Refused(Refusal::WorkerBusy));
        }
        if u64::try_from(self.running.len()).unwrap_or(u64::MAX) >= u64::from(self.limits.workers()) {
            return Err(Error::Exhausted(Resource::Workers));
        }
        Ok(())
    }

    /// 実行待ちの列の `at` 番目のスレッドの実行権を貸す。貸す相手を選ぶ二つの入口が共に通る。
    ///
    /// # 契約
    /// - 前: `worker` は空いている
    /// - 拒む: 実行の番号が尽きれば `Exhausted(..)`。列か記録が食い違うか、実行中の表に空きが無ければ `Broken(..)` @test(lending_without_room_in_the_table_changes_nothing)
    /// - 後: 列の `at` 番目のスレッドを列から外して実行中にし、新しい番号と、貸した時点の世代を持つ実行権を返す。中断の席はスレッドを作ったときに確保してあり、ここでは確保しない @test(run_counts_follow_grants) @test(creating_objects_until_the_seats_run_out_never_stops_a_grant)
    /// - 変える: self.ready, self.threads, self.running, self.seq
    /// - 失敗: 何も変えない
    /// - 不変: 一つのスレッドに実行権は一つ @inv(RUN-1) @inv(RUN-2) @inv(FX-1)
    fn lend(&mut self, worker: WorkerId, at: usize) -> Result<RunPermit, Error> {
        let thread = self.ready.get(at).ok_or(Error::Broken(Invariant::RunQueue))?.thread;
        let entry = self.threads.get(thread).ok_or(Error::Broken(Invariant::RunQueue))?;
        let process = entry.process;
        // 実行の番号は、この Kernel の通し番号から取る。スレッドごとに数えると、別のスレッドの
        // 同じ回数めの実行と区別できず、worker へ届いた前の実行への中断が次の実行に当たる。
        let run_gen = self.seq;
        let seq = self.seq.checked_add(1).ok_or(Error::Exhausted(Resource::Identifiers))?;
        let map = self.processes.get(process).ok_or(Error::Broken(Invariant::ProcessTree))?.space.generation();
        // 貸し出しの記録は、確保済みの容量へ置く。容量が無いのは内部の障害で、何も変えずに返す。
        if self.running.len() >= self.running.capacity() {
            return Err(Error::Broken(Invariant::RunOnePermit));
        }
        // この実行への中断要求の席は、スレッドを作るときに予約してある (Effect の席では失敗しない)。
        self.unqueue(at)?;
        self.seq = seq;
        self.running.push_within(Lent { worker, thread }).map_err(|_| Error::Broken(Invariant::RunOnePermit))?;
        let entry = self.threads.get_mut(thread).ok_or(Error::Broken(Invariant::RunQueue))?;
        entry.run_gen = run_gen;
        entry.run = Run::Running { worker, stale: false, interrupted: false };
        Ok(RunPermit {
            instance: self.lineage.instance(),
            thread,
            process,
            worker,
            run: RunGen(run_gen),
            map,
            budget: self.limits.quantum(),
        })
    }

    /// 実行権を受け取り、スレッドの次の状態を決める。
    ///
    /// `consumed` は実際に実行した量。区切りごとの検査なので、貸した量を超えてよい。
    /// 古い実行権、別インスタンスの実行権、状況と合わない理由 (実行量が残っているのに
    /// [`Stop::BudgetExhausted`]、要求していないのに [`Stop::Interrupted`]) は、状態を変えずに
    /// 拒否し、実行権を [`NotRelinquished::Rejected`] に入れて返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 別のインスタンスの実行権なら `Foreign`、返し済みなら `Refused(StalePermit)`、理由が実行と合わなければ `Refused(BudgetRemains)`/`Refused(NotInterrupted)`。どれも実行権を `Rejected` で返す。受理した後の障害は `Failed` で、実行権は消費する @test(a_stop_that_does_not_fit_the_run_is_refused_and_the_permit_comes_back) @test(a_stale_or_foreign_permit_changes_nothing) @test(a_failure_after_acceptance_consumes_the_permit)
    /// - 後: 実行した量を足し、スレッドを理由と要求で決まる行き先 (実行待ち・サービス中・終了) へ進めて返す。古い世代の最後の実行なら保留を手放してプロセスを列へ戻す @test(each_stop_reason_decides_where_the_thread_goes) @test(a_reducing_change_bars_the_process_until_old_runs_stop)
    /// - 変える: self.threads, self.running, self.ready, self.seq, self.processes, self.objects, self.due, self.effects, self.ios, self.channels, self.channel_bytes, self.backings, self.backing_bytes, self.timers
    /// - 失敗: 何も変えない @test(a_stale_or_foreign_permit_changes_nothing) @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 一つの実行権は一度だけ返る @tla(RunPermits:LentWhileRunning) @test(a_worker_holds_one_permit_and_a_thread_is_lent_once)
    /// - 不変: 実行権の数は実行中のスレッドと一致し、古い世代の数は実際の実行と一致する @inv(RUN-1) @inv(RUN-2) @inv(MEM-3) @inv(MEM-1) @inv(FX-1)
    pub fn relinquish(
        &mut self,
        permit: RunPermit,
        stop: Stop,
        consumed: Budget,
    ) -> Result<ThreadFate, NotRelinquished> {
        let admitted = self.admit(&permit).and_then(|(stale, interrupted)| {
            stop_allowed(stop, interrupted, permit.budget, consumed).map_err(Error::Refused)?;
            Ok((stale, interrupted))
        });
        match admitted {
            Ok((stale, interrupted)) => {
                self.take_back(permit.thread, stale, interrupted, stop, consumed).map_err(NotRelinquished::Failed)
            }
            Err(reason) => Err(NotRelinquished::Rejected(permit, reason)),
        }
    }

    /// 返ってこない実行を、貸した側から終わらせる。`worker` に貸した実行 `run` を、実行権を
    /// [`Stop::Trap`] で返されたのと同じに扱う (実行した量は 0)。
    ///
    /// 実行権は複製できないが、落とすこと (drop) は型で防げない。実行器が panic して巻き戻したとき、
    /// ホストの誤りで実行権を失ったときに、これを呼ばないとスレッドは実行中のまま残り、終了の要求も
    /// プロセスの終了も写しの復元も進まない (レビュー e1a4c2c §2.1)。取り戻した後、元の実行権は
    /// 返し済みと同じ扱いで、`relinquish` も `start_run` も `Refused(StalePermit)` で拒む。
    ///
    /// 実行の文脈は戻らない。[`crate::Contexts`] に取り出したままの記録が残るので、そのスレッドを
    /// 続けるには Personality が文脈を作り直すか、スレッドを終えて記録を取り除く。
    ///
    /// kome は実行器が本当に止まったかを確かめられない。取り戻すと、その実行が古い世代の最後の実行なら
    /// 保留していた実体を手放し、`BackingReclaimed` を出しうる (台帳 MEM-1、MEM-3)。だから呼んでよいのは、
    /// 実行器がその実行のゲストの命令とメモリへのアクセスを止め、二度と再開しないと分かったときだけである
    /// (panic を `catch_unwind` で捕まえた、実行器のスレッドが終わった)。まだ動いている実行器を止めるには
    /// [`Kernel::preempt_thread`] で中断を求め、実行権が返るのを待つ (レビュー 38ccff8 §A1。TLA+ の
    /// RunPermits でも、取り戻し (`Abandon`) は実行権を失った (`Lose`) 後にだけ起きる)。
    ///
    /// # 契約
    /// - 前: `worker` の実行器は実行 `run` のゲストの命令とメモリへのアクセスを止めていて、再開しない @caller
    /// - 拒む: `worker` に貸している実行が無ければ `Refused(NotRunning)`、貸している実行が `run` でなければ `Refused(StalePermit)`。どちらも何も変えない @test(an_abandoned_run_frees_its_thread_and_its_worker) @test(abandoning_a_run_the_worker_does_not_hold_changes_nothing)
    /// - 後: `Stop::Trap` で返されたのと同じく、スレッドをサービス中にする (終了の要求があれば終了させる)。worker は空き、取り出されていない中断の要求は外れ、古い世代の最後の実行なら保留を手放す。元の実行権は以後 `Refused(StalePermit)` @test(an_abandoned_run_frees_its_thread_and_its_worker) @test(an_abandoned_run_lets_the_process_exit_and_the_state_be_restored)
    /// - 変える: self.threads, self.running, self.ready, self.seq, self.processes, self.objects, self.due, self.effects, self.ios, self.channels, self.channel_bytes, self.backings, self.backing_bytes, self.timers
    /// - 失敗: 何も変えない @test(abandoning_a_run_the_worker_does_not_hold_changes_nothing) @test(every_property_holds_for_any_operation_sequence)
    /// - 順序: 取り戻した実行権は二度と受け付けない @tla(RunPermits:LostOnlyWhileLent) @tla(RunPermits:LostReclaimable)
    /// - 不変: 実行権の数は実行中のスレッドと一致する @inv(RUN-1) @inv(MEM-3) @inv(FX-1)
    pub fn abandon_run(&mut self, worker: WorkerId, run: RunGen) -> Result<ThreadFate, Error> {
        let lent = self.running.iter().find(|lent| lent.worker == worker).ok_or(Error::Refused(Refusal::NotRunning))?;
        let thread = lent.thread;
        let entry = self.threads.get(thread).ok_or(Error::Broken(Invariant::RunOnePermit))?;
        let (stale, interrupted) = match entry.run {
            Run::Running { worker: holder, stale, interrupted } if holder == worker => (stale, interrupted),
            Run::Running { .. } | Run::Ready | Run::Servicing | Run::Blocked(_) => {
                return Err(Error::Broken(Invariant::RunOnePermit));
            }
        };
        if entry.run_gen != run.0 {
            return Err(Error::Refused(Refusal::StalePermit));
        }
        self.take_back(thread, stale, interrupted, Stop::Trap, Budget(0))
    }

    /// 実行権が、この `Kernel` が貸していて、まだ返っていないものかを確かめる。状態は変えない。
    ///
    /// 別の実行インスタンスの実行権なら `Foreign`、返し済みなら `Refused(StalePermit)`。実行器は、
    /// これを通った実行権でだけ実行を始める ([`crate::start_run`])。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 別のインスタンスの実行権なら `Foreign`、返し済みなら `Refused(StalePermit)` @test(a_permit_of_another_kernel_never_runs_and_comes_back_whole)
    /// - 後: 実行権はこの `Kernel` が貸していて、まだ返っていない @test(a_restored_state_refuses_a_permit_lent_by_the_original)
    /// - 順序: なし
    pub fn lent(&self, permit: &RunPermit) -> Result<(), Error> {
        self.admit(permit).map(|_| ())
    }

    /// 実行権が、この状態が貸していて、まだ返っていないものかを確かめる。状態は変えない。
    /// 貸した実行の (古い世代か, 中断を要求済みか) を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 別のインスタンスの実行権なら `Foreign`、返し済みなら `Refused(StalePermit)` @test(a_stale_or_foreign_permit_changes_nothing)
    /// - 後: 貸した実行の (古い世代か, 中断を求めたか)
    fn admit(&self, permit: &RunPermit) -> Result<(bool, bool), Error> {
        if permit.instance != self.lineage.instance() {
            return Err(Error::Foreign);
        }
        let stale_permit = Error::Refused(Refusal::StalePermit);
        let entry = self.threads.get(permit.thread).ok_or(stale_permit)?;
        match entry.run {
            Run::Running { worker, stale, interrupted }
                if worker == permit.worker && entry.run_gen == permit.run.0 =>
            {
                Ok((stale, interrupted))
            }
            Run::Running { .. } | Run::Ready | Run::Servicing | Run::Blocked(_) => Err(stale_permit),
        }
    }

    /// 受理した実行権のスレッドを、次の状態へ進める。
    ///
    /// # 契約
    /// - 前: 実行権は `admit` と `stop_allowed` を通った
    /// - 拒む: 記録が食い違えば `Broken(..)`
    /// - 後: 実行した量を足し、実行中の記録を外し、この実行への中断の要求がキューに残っていれば外し (席はスレッドの予約に残る)、行き先へ進める。古い世代の最後の実行なら保留を手放してプロセスを列へ戻す @test(each_stop_reason_decides_where_the_thread_goes)
    /// - 変える: self.threads, self.running, self.ready, self.seq, self.processes, self.objects, self.due, self.effects, self.ios, self.channels, self.channel_bytes, self.backings, self.backing_bytes, self.timers
    /// - 失敗: 何も変えない
    /// - 不変: 実行権の数は実行中のスレッドと一致する @inv(RUN-1) @inv(MEM-3) @inv(FX-1)
    fn take_back(
        &mut self,
        thread: ThreadId,
        stale: bool,
        interrupted: bool,
        stop: Stop,
        consumed: Budget,
    ) -> Result<ThreadFate, Error> {
        let entry = self.threads.get_mut(thread).ok_or(Error::Broken(Invariant::RunOnePermit))?;
        entry.executed = entry.executed.saturating_add(consumed.0);
        entry.run = Run::Servicing;
        let kill = entry.kill;
        let suspended = entry.suspend != 0;
        let process = entry.process;
        let run = RunGen(entry.run_gen);
        if interrupted {
            // 終わった実行への、まだ取り出されていない中断の要求は、もう止める相手がいない。外せば
            // 席はスレッドの予約へ戻る (取り出し済みなら、取り出したときに戻っている)。
            self.effects.cancel_interrupt(run);
        }
        self.running
            .remove_first(|lent| lent.thread == thread)
            .ok_or(Error::Broken(Invariant::RunOnePermit))?;
        if stale {
            let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
            owner.stale_runners = owner.stale_runners.checked_sub(1).ok_or(Error::Broken(Invariant::MemBarrier))?;
            if owner.stale_runners == 0 {
                self.flush_limbo(process)?;
                self.let_in(process)?;
            }
        }
        match after_stop(stop, kill) {
            Next::Exit(code) => {
                self.exit_thread_now(thread, code)?;
                Ok(ThreadFate::Exited(code))
            }
            Next::Service => Ok(ThreadFate::Servicing),
            Next::Requeue => {
                let entry = self.threads.get_mut(thread).ok_or(Error::Broken(Invariant::RunOnePermit))?;
                entry.run = Run::Ready;
                if !suspended {
                    self.enqueue(thread)?;
                }
                Ok(ThreadFate::Ready)
            }
        }
    }

    /// 実行権を貸している worker の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実行権を貸している worker の数 @test(run_counts_follow_grants)
    /// - 順序: なし
    #[must_use]
    pub fn running_count(&self) -> usize {
        self.running.len()
    }

    /// いま貸せるスレッドの数。実行待ちでも、停止要求があるスレッドと、古い世代の実行が
    /// 残っているプロセスのスレッドは数えない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: いま貸せるスレッドの数 @test(the_run_queue_lends_in_the_same_order_as_a_scan_of_every_thread)
    /// - 順序: なし
    #[must_use]
    pub fn ready_count(&self) -> usize {
        self.ready.len()
    }
}
