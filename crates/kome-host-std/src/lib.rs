//! kome の参照ホスト。
//!
//! kome の状態 ([`Kernel`]) は一つの書き手しか持てない。このホストは、状態を一つの錠の中に置き、
//! 実スレッドの worker が次の順で動く。
//!
//! 1. 錠を取り、実行権を借り、スレッドの文脈を置き場から取り出す。
//! 2. 錠を放し、ゲストを実行する (ここだけが並行に進む)。
//! 3. 錠を取り、文脈を戻し、止まった理由を添えて実行権を返し、Personality に続きを任せる。
//!
//! ゲストを実行している間は誰も `Kernel` を借りていないので、worker の数だけゲストが同時に進む。
//! 状態を変えるのは常に錠の中の一人で、kome から見れば呼び出しは一列に並ぶ。
//!
//! この順序が、取りこぼした通知や二重の実行を起こさないことは、Loom がスレッドの進み方を
//! 全て試して確かめる (`tests/loom.rs`)。
//!
//! ホストの段階 ([`Phase`]) は三つある。開いている (`Open`)、終わるよう求められた (`Closing`)、
//! kome か Personality が失敗した (`Failed`)。`Closing` では新しい実行を始めないが、進行中の実行の
//! 返却と頼まれた仕事は、これまでどおり Personality に任せる。`Failed` では Personality を二度と
//! 呼ばない: [`Personality`] の契約は、途中まで状態を変えてから失敗することを認めているからである
//! (レビュー d39ef85 §1.1)。失敗は、失敗を見つけたのと同じ錠の中で `Failed` に確定する。
//!
//! `Failed` の後もホストが自分で行うのは、ホストの内側の後始末だけである。
//!
//! - 実行中だった worker が戻れば、文脈を置き場へ戻し、実行権を `Kernel` へ返す (止まった理由は
//!   kome が確かめる)。Personality の `stopped` は呼ばない。
//! - 実行中の worker への割り込み ([`Effect::Interrupt`]) は届ける (外から [`Host::with`] で
//!   `preempt_thread` を呼べば、実行中のゲストを止めて実行権を返させられる)。
//! - 終了したスレッドの文脈 ([`Effect::ThreadExited`]) を置き場から捨てる。
//! - 時計は進めない (期限を処理すると、Personality に渡せない仕事が増えるだけだからである)。
//!
//! それ以外の頼まれた仕事 (外の I/O の開始と取り消し、実体・資源の回収の知らせ、待機の結果、
//! 終了の知らせ) は、Personality にもホストにも処理されないまま、kome が出した順に
//! [`State::unhandled`] に残る。外の I/O を始めた者や実体の中身を持つ者 (ホストの持ち主) は、
//! [`Host::take_unhandled`] で取り出して自分の資源を片付ける。最初の失敗は [`Phase::Failed`] に残る。

mod stage;
mod store;
mod sync;

use std::time::Duration;

use kome::{
    Contexts, Effect, Error, Executor, Instant, Kernel, Ran, Refusal, RunGen, RunPermit, ThreadFate, WorkerId, finish_run, start_run,
};

use stage::Stage;
pub use store::{FlatStore, fault};
use sync::{Arc, AssertUnwindSafe, AtomicBool, AtomicU64, Condvar, Mutex, MutexGuard, Ordering, catch_unwind, panicking, yield_now, TurnAtomic};

/// ゲスト OS の側。呼ばれるのは常に錠の中で、`Kernel` を変えられるのはその間だけである。
pub trait Personality<C> {
    /// ゲストが止まった後に呼ばれる。サービス中になったスレッド ([`kome::ThreadFate::Servicing`]) は、
    /// ここで処理して [`Kernel::continue_thread`] などを呼ぶ。
    ///
    /// # 契約
    /// - 前: 錠の中で、`ran` を返した直後に呼ばれる @caller
    /// - 拒む: 実装が返す失敗。ホストはそれを返し、同じ錠の中で段階を [`Phase::Failed`] に確定して、この Personality を二度と呼ばない @test(a_failing_stopped_is_final_for_every_worker)
    /// - 後: サービス中になったスレッドを、実装が続けるか終える @test(workers_run_every_thread_to_its_end)
    /// - 変える: kernel, contexts
    /// - 失敗: 変えうる kernel, contexts — 実装の途中で失敗しうる。ホストは続けない (Personality を呼ばず、ホストの内側の後始末だけをする) @test(a_failing_stopped_is_final_for_every_worker)
    fn stopped(&mut self, kernel: &mut Kernel, contexts: &mut Contexts<C>, ran: &Ran) -> Result<(), Error>;

    /// kome が外へ頼んだ仕事。実行中の worker への割り込み ([`Effect::Interrupt`]) だけは
    /// ホストが先に処理するので、ここへは来ない。
    ///
    /// # 契約
    /// - 前: 錠の中で、`Effect::Interrupt` の他の、`poll_effect` が返した順に呼ばれる @caller
    /// - 拒む: 実装が返す失敗。ホストはそれを返し、同じ錠の中で段階を [`Phase::Failed`] に確定して、この Personality を二度と呼ばない。残りの頼まれた仕事は [`State::unhandled`] に残る @test(a_failed_personality_is_never_called_again)
    /// - 後: 実装が `effect` を処理する @test(workers_run_every_thread_to_its_end)
    /// - 変える: kernel
    /// - 失敗: 変えうる kernel — 実装の途中で失敗しうる。ホストは続けない (Personality を呼ばず、ホストの内側の後始末だけをする) @test(a_failed_personality_is_never_called_again)
    fn effect(&mut self, kernel: &mut Kernel, effect: Effect) -> Result<(), Error>;

    /// 仕事が全て終わったか。真を返すと、ホストは自分を閉じ (`Closing`)、worker は戻る。
    /// 段階が `Open` の間、状態が変わるたびに錠の中で呼ばれる。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ばれる @caller
    /// - 後: 真ならホストは自分を閉じ、worker は戻る @test(the_host_closes_itself_when_the_personality_is_finished) @test(kome-host-std::host a_host_finished_from_the_start_lets_its_workers_go) @test(kome-host-std::loom a_host_finished_from_the_start_lets_its_workers_go)
    fn finished(&self) -> bool {
        false
    }
}

/// ホストの段階。`Open` から `Closing` か `Failed` へ、`Closing` から `Failed` へだけ進み、戻らない。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// 開いている。worker は実行権を借りて実行する。
    Open,
    /// 終わるよう求められた ([`Host::close`]、[`Personality::finished`]、ホストの外のコードの panic)。
    /// 新しい実行は始めない。進行中の実行の返却と頼まれた仕事は、Personality に任せる。
    Closing,
    /// kome か Personality が失敗した。最初の失敗を持つ。Personality は二度と呼ばない。
    Failed(HostFault),
}

/// ホストの失敗。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostFault {
    /// kome または Personality が返した失敗。
    Kernel(Error),
    /// 錠を持ったスレッドがパニックした。状態が途中かもしれないので、続けない。
    Poisoned,
    /// その番号の worker は、このホストに無い。
    NoWorker,
    /// その番号の worker は、既に [`Host::work`] の中にいる。
    WorkerBusy,
    /// 実行器が panic した。その実行の実行権と文脈は失われたので、実行は kome から取り戻し
    /// ([`Kernel::abandon_run`])、続けない (レビュー e1a4c2c §2.1)。
    ExecutorPanicked,
    /// このホストの時計は実時間で進む ([`Clock::elapsed`]) ので、手では進められない
    /// ([`Host::advance_clock`] はホストを閉じずに拒む)。
    RealTimeClock,
}

/// 実行権は、このホストの `Kernel` から借りて同じ `Kernel` へ返す。拒否されるのは内部の誤りである。
impl From<kome::NotStarted> for HostFault {
    fn from(refused: kome::NotStarted) -> HostFault {
        HostFault::Kernel(refused.error())
    }
}

impl<C> From<kome::NotFinished<C>> for HostFault {
    fn from(refused: kome::NotFinished<C>) -> HostFault {
        HostFault::Kernel(refused.error())
    }
}

impl From<Error> for HostFault {
    fn from(error: Error) -> HostFault {
        HostFault::Kernel(error)
    }
}

/// ホストの時計。単調に進む。
///
/// 作ってからの実時間 ([`Clock::elapsed`]) か、ホストが手で進める時刻 ([`Clock::manual`]) のどちらかである。
/// 手で進める時計は [`Host::advance_clock`] だけが進める。進める操作がホストを通るので、進めた時刻までの
/// 期限は同じ錠の中で処理され、眠っている worker は起こされる (針だけを進めて、期限を待って眠る worker を
/// 実時間で眠らせたままにすることは無い。レビュー e1a4c2c §2.6)。
///
/// 手で進める時計を、ホストの外で進める針は無い:
///
/// ```compile_fail
/// let (_clock, _hand) = kome_host_std::Clock::manual(kome::Instant::ZERO);
/// ```
///
/// ```compile_fail
/// fn advance(hand: &kome_host_std::Hand) {}
/// ```
///
/// 時計は一つのホストが持ち、複製できない。手で進める時計を二つのホストで共有すると、片方の
/// [`Host::advance_clock`] は共有した時刻を進めても、もう片方のホストで期限を待って眠る worker を起こさない
/// (起こす仕組みはホストごとにある。レビュー 40582d5 §3)。同じ時計を複数の所から使うときは、ホストを複製する
/// (ホストの複製は、状態と起こす仕組みも共有する):
///
/// ```compile_fail
/// let clock = kome_host_std::Clock::manual(kome::Instant::ZERO);
/// let shared = clock.clone();
/// ```
#[derive(Debug)]
pub struct Clock {
    source: Source,
}

#[derive(Debug)]
enum Source {
    /// `origin` からの経過時間に、`shift` ナノ秒を足した時刻。`shift` は、時計が `Kernel` の時刻より
    /// 遅れていたときに追いつかせた量 (写しから復元した `Kernel` を載せたとき。自前レビュー 538391c H1)。
    Elapsed { origin: std::time::Instant, shift: AtomicU64 },
    /// [`Host::advance_clock`] が進める時刻 (ナノ秒)。時計を持つホストだけが進める。
    Manual(AtomicU64),
}

impl Clock {
    /// 今を 0 として、実時間で進む時計。ホストは、時計が `Kernel` の時刻より遅れていれば `Kernel` の時刻まで
    /// 追いつかせてから読む (`Clock::at_least`) ので、写しから復元した `Kernel` (時刻は元の経過時間) を載せても、
    /// 期限はその時刻から実時間で来る。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 0 から実時間で進む時計 @test(an_idle_worker_wakes_for_the_next_deadline) @test(a_restored_kernel_keeps_its_deadlines_under_the_real_clock)
    #[must_use]
    pub fn elapsed() -> Clock {
        Clock { source: Source::Elapsed { origin: std::time::Instant::now(), shift: AtomicU64::new(0) } }
    }

    /// `start` から、この時計を持つホストの [`Host::advance_clock`] で進めたときだけ進む時計。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 今の時刻が `start` の、ホストが手で進める時計 @test(a_deadline_at_the_current_time_fires_once_without_the_clock_moving) @test(advancing_a_manual_clock_wakes_the_worker_sleeping_until_then)
    #[must_use]
    pub fn manual(start: Instant) -> Clock {
        Clock { source: Source::Manual(AtomicU64::new(start.nanos())) }
    }

    /// 今の時刻。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 前に返した時刻より前ではない @test(an_idle_worker_wakes_for_the_next_deadline) @test(any_schedule_of_the_storm_runs_every_thread_to_its_end)
    #[must_use]
    pub fn now(&self) -> Instant {
        match &self.source {
            Source::Elapsed { origin, shift } => {
                let elapsed = u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX);
                Instant::from_nanos(elapsed.saturating_add(shift.load(Ordering::SeqCst)))
            }
            Source::Manual(nanos) => Instant::from_nanos(nanos.load(Ordering::SeqCst)),
        }
    }

    /// 今の時刻。`floor` より前なら、時計を `floor` まで進めてから `floor` を返す (以後もそこから進む)。
    /// ホストは `Kernel` の時刻を `floor` に渡すので、時計が `Kernel` より遅れたまま期限が止まることは無い。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `floor` 以上で、前に返した時刻より前ではない時刻。時計は返した時刻から進む @test(a_restored_kernel_keeps_its_deadlines_under_the_real_clock) @test(a_restored_kernel_keeps_its_deadlines_under_a_manual_clock)
    fn at_least(&self, floor: Instant) -> Instant {
        let now = self.now();
        if now >= floor {
            return now;
        }
        match &self.source {
            Source::Elapsed { shift, .. } => {
                // 足りない分だけずらす。同時に読んだ者がずらしていれば、その分も含めて読み直す。
                shift.fetch_add(floor.nanos().saturating_sub(now.nanos()), Ordering::SeqCst);
            }
            Source::Manual(nanos) => {
                nanos.fetch_max(floor.nanos(), Ordering::SeqCst);
            }
        }
        self.now().max(floor)
    }
}

/// 錠の中にあるもの。
#[derive(Debug)]
pub struct State<C, P> {
    /// kome の状態。
    pub kernel: Kernel,
    /// 実行していないスレッドの文脈。
    pub contexts: Contexts<C>,
    /// 段階とゲスト OS の側 (Personality)。ホストは、段階が `Failed` でない間だけ、その呼び口
    /// (`stopped`、`effect`、`finished`) を呼ぶ ([`Live`] を通す。`Live` は [`Stage::live`] からしか作れない)。
    stage: Stage<P>,
    /// `Failed` の後に、Personality に渡さなかった頼まれた仕事 (出た順)。
    unhandled: Vec<Effect>,
    /// 貸せるスレッドを待って眠っている worker の数。
    idle: u32,
    /// [`Host::wait_until`] で待っている者の数。
    watchers: u32,
}

impl<C, P: Personality<C>> State<C, P> {
    /// ホストの段階。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 今の段階。`Failed` なら最初の失敗を持つ @test(a_failed_personality_is_never_called_again)
    #[must_use]
    pub const fn phase(&self) -> Phase {
        self.stage.phase()
    }

    /// ゲスト OS の側 (Personality) を読む。書き換えはホストだけが、段階が `Failed` でない間に行う。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: Personality への読むだけの参照 @test(workers_run_every_thread_to_its_end)
    #[must_use]
    pub const fn personality(&self) -> &P {
        self.stage.personality()
    }

    /// `Failed` の後に Personality に渡さなかった頼まれた仕事 (出た順)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 取り出していない、Personality に渡さなかった頼まれた仕事。`Failed` になる前は空 @test(a_failed_personality_is_never_called_again)
    #[must_use]
    pub fn unhandled(&self) -> &[Effect] {
        &self.unhandled
    }

    /// `Failed` の後に Personality に渡さなかった頼まれた仕事を、出た順に取り出す。外から取り出す口は
    /// [`Host::take_unhandled`] だけで、それが同じ錠の中で先に頼まれた仕事を `unhandled` へ移してから呼ぶ
    /// (錠の中の順序を呼び出し側に知らせない。レビュー 40582d5 §5)。
    ///
    /// # 契約
    /// - 前: 錠の中で、[`Host::settle`] の後に呼ぶ @caller
    /// - 後: 取り出していなかった頼まれた仕事を出た順に返し、残りは空になる @test(a_failed_personality_is_never_called_again)
    /// - 変える: self.unhandled
    fn take_unhandled(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.unhandled)
    }

    /// Personality の呼び口。段階が `Failed` なら `None` で、ホストは Personality を呼ばない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 段階が `Failed` なら `None` @test(a_failed_personality_is_never_called_again)
    /// - 後: `Kernel`、文脈の置き場、Personality を借りた呼び口 @test(workers_run_every_thread_to_its_end)
    /// - 変える: self.kernel, self.contexts, self.stage
    fn live(&mut self) -> Option<Live<'_, C, P>> {
        let personality = self.stage.live()?;
        Some(Live { kernel: &mut self.kernel, contexts: &mut self.contexts, personality })
    }

    /// 終わるよう求める。開いていれば `Closing` にする。`Closing` と `Failed` は変えない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 段階が `Open` なら `Closing`、他はそのまま @test(workers_run_every_thread_to_its_end) @test(a_failed_host_keeps_its_first_failure)
    /// - 変える: self.stage
    fn close(&mut self) {
        self.stage.close();
    }

    /// 失敗を確定する。最初の失敗だけを残し、渡された失敗をそのまま返す。錠の中でしか呼べない
    /// (`&mut State` は錠の中にしか無い) ので、失敗を見つけた者と同じ錠の中で確定する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 段階が `Failed` でなければ `Failed(fault)`、`Failed` なら最初の失敗のまま。`fault` を返す @test(a_failed_personality_is_never_called_again) @test(a_failing_worker_closes_the_host_for_the_others)
    /// - 変える: self.stage
    fn fail(&mut self, fault: HostFault) -> HostFault {
        self.stage.fail(fault)
    }

    /// 錠の中で得た結果の失敗を、同じ錠の中で確定してから返す。
    ///
    /// `host_fail_late` は、失敗を錠を放した後に確定する誤り (レビュー d39ef85 §1.1 の前の形) を、
    /// Loom が見つけることを確かめるためだけにある (`scripts/ci/loom.sh`)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `result` の失敗。段階を `Failed` に確定してから返す @test(a_failed_personality_is_never_called_again) @test(kome-host-std::loom a_failed_personality_is_never_called_again_by_another_worker)
    /// - 後: `result` の値
    /// - 変える: self.stage
    /// - 失敗: 変えうる self.stage — 最初の失敗なら `Failed` に確定している
    fn checked<R, E: Into<HostFault>>(&mut self, result: Result<R, E>) -> Result<R, HostFault> {
        let late = cfg!(host_fail_late);
        result.map_err(|error| if late { error.into() } else { self.fail(error.into()) })
    }
}

/// Personality の呼び口。段階が `Failed` でないときだけ [`State::live`] が作るので、失敗した
/// Personality をホストが呼ぶ経路は型の上で無い。
struct Live<'a, C, P> {
    kernel: &'a mut Kernel,
    contexts: &'a mut Contexts<C>,
    personality: &'a mut P,
}

impl<C, P: Personality<C>> Live<'_, C, P> {
    /// # 契約
    /// - 前: 段階が `Failed` でない @caller
    /// - 拒む: Personality の失敗
    /// - 後: Personality が止まった実行を処理した @test(workers_run_every_thread_to_its_end)
    /// - 変える: self.kernel, self.contexts, self.personality
    /// - 失敗: 変えうる self.kernel, self.contexts, self.personality — Personality の途中で失敗しうる。呼んだ側が同じ錠の中で `Failed` に確定する
    fn stopped(&mut self, ran: &Ran) -> Result<(), Error> {
        self.personality.stopped(&mut *self.kernel, &mut *self.contexts, ran)
    }

    /// # 契約
    /// - 前: 段階が `Failed` でない @caller
    /// - 拒む: Personality の失敗
    /// - 後: Personality が頼まれた仕事を処理した @test(workers_run_every_thread_to_its_end)
    /// - 変える: self.kernel, self.personality
    /// - 失敗: 変えうる self.kernel, self.personality — Personality の途中で失敗しうる。呼んだ側が同じ錠の中で `Failed` に確定する
    fn effect(&mut self, effect: Effect) -> Result<(), Error> {
        self.personality.effect(&mut *self.kernel, effect)
    }

    /// # 契約
    /// - 前: 段階が `Failed` でない @caller
    /// - 後: Personality の答え @test(the_host_closes_itself_when_the_personality_is_finished)
    fn finished(&self) -> bool {
        self.personality.finished()
    }
}

/// 割り込みが求められていないことを表す値 (実行の番号はここまで進まない)。
const NO_INTERRUPT: u64 = u64::MAX;

/// 一つの worker への割り込みの求めの置き場。
///
/// 求めは実行の番号 ([`RunGen`]) を名指しする。番号は `Kernel` の中でスレッドをまたいで一意なので、
/// 前の実行への求めが残っていても、同じ worker が次に実行する別のスレッドを止めることは無い。
/// 決定的シミュレーション (`kome-testkit`) も、この置き場を通して同じ表現を確かめる。
#[derive(Debug)]
pub struct InterruptSlot {
    wanted: Arc<AtomicU64>,
}

impl InterruptSlot {
    /// 何も求められていない置き場。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 何も求めていない置き場。どの実行権にも `requested` は偽 @test(kome-host-std::host an_interrupt_for_one_run_never_stops_the_next_thread_on_the_same_worker) @test(kome-host-std::loom an_interrupt_for_one_run_never_stops_the_next_thread_on_the_same_worker)
    #[must_use]
    pub fn new() -> InterruptSlot {
        InterruptSlot { wanted: Arc::new(AtomicU64::new(NO_INTERRUPT)) }
    }

    /// 実行 `run` を止めるよう求める ([`Effect::Interrupt`] を受け取ったとき)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: この置き場を見る全ての口で、`run` の実行権にだけ `requested` が真になり、前の求めは消える @test(an_interrupt_reaches_the_running_worker_without_the_lock) @test(kome-host-std::host an_interrupt_for_one_run_never_stops_the_next_thread_on_the_same_worker) @test(kome-host-std::loom an_interrupt_for_one_run_never_stops_the_next_thread_on_the_same_worker)
    /// - 変える: self.wanted
    pub fn ask(&self, run: RunGen) {
        self.wanted.store(run.get(), Ordering::SeqCst);
    }

    /// 求めを見る口。実行器に持たせる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: この置き場の求めを、錠を取らずに見る口 @test(an_interrupt_reaches_the_running_worker_without_the_lock)
    #[must_use]
    pub fn watch(&self) -> Interrupt {
        Interrupt { wanted: Arc::clone(&self.wanted) }
    }
}

impl Default for InterruptSlot {
    fn default() -> InterruptSlot {
        InterruptSlot::new()
    }
}

/// worker への割り込みの求め。実行器が、ゲストを実行しながら錠を取らずに見る。
#[derive(Clone, Debug)]
pub struct Interrupt {
    wanted: Arc<AtomicU64>,
}

impl Interrupt {
    /// この実行権での実行を止めるよう求められているか。前の実行への求めには、偽を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 最後の求めが `permit` の実行を名指すときだけ真 @test(kome-host-std::host an_interrupt_for_one_run_never_stops_the_next_thread_on_the_same_worker) @test(kome-host-std::loom an_interrupt_for_one_run_never_stops_the_next_thread_on_the_same_worker)
    #[must_use]
    pub fn requested(&self, permit: &RunPermit) -> bool {
        self.wanted.load(Ordering::SeqCst) == permit.run().get()
    }
}

/// 一つの worker の席: 割り込みの求めの置き場と、[`Host::work`] の中に誰かいるかの印。
struct Seat {
    interrupt: InterruptSlot,
    /// 真の間、この番号の worker は [`Host::work`] の中にいる。二人目は入口で拒む (レビュー e1a4c2c §2.3)。
    taken: AtomicBool,
}

/// [`Host::work`] の中にいる間、worker の席を持つ。抜けるとき (巻き戻しでも) 席を放す。
struct Taken<'a> {
    seat: &'a Seat,
}

impl Drop for Taken<'_> {
    /// # 契約
    /// - 前: 席はこの値が取った @caller
    /// - 後: 席が空く @test(a_worker_number_works_once_at_a_time)
    /// - 変える: self.seat
    fn drop(&mut self) {
        self.seat.taken.store(false, Ordering::SeqCst);
    }
}

struct Inner<C, P> {
    state: Mutex<State<C, P>>,
    /// 眠っている worker を起こす。
    work: Condvar,
    /// [`Host::wait_until`] で待っている者を起こす。
    watch: Condvar,
    /// worker の席。数は `Kernel` の worker の上限 ([`kome::Limits::workers`]) と同じ。
    seats: Vec<Seat>,
    clock: Clock,
    /// 錠の入口の数え。錠を譲るとき ([`Host::hand_over`]) に、待っていた誰かが取ったことを見る。
    turnstile: Turnstile,
}

/// 錠の入口の数え ([`Host::lock`] だけが進める)。
#[derive(Debug, Default)]
struct Turnstile {
    /// 錠を待っている数。
    queued: TurnAtomic,
    /// 錠を取った回数。
    entries: TurnAtomic,
}

impl Turnstile {
    /// 錠を待ち始めた。
    ///
    /// # 契約
    /// - 前: 錠を取る直前に呼ぶ @caller
    /// - 後: 待っている数が一つ増えた @test(settling_in_turns_lets_another_entry_take_the_lock_between_batches)
    /// - 変える: self.queued
    /// - 失敗: 何も変えない
    fn arrive(&self) {
        self.queued.fetch_add(1, Ordering::SeqCst);
    }

    /// 錠を取った (壊れていて取れなかったときも呼ぶ)。
    ///
    /// # 契約
    /// - 前: `arrive` の後、錠を取ったところで呼ぶ @caller
    /// - 後: 待っている数が一つ減り、取った回数が一つ増えた @test(settling_in_turns_lets_another_entry_take_the_lock_between_batches)
    /// - 変える: self.queued, self.entries
    /// - 失敗: 何も変えない
    fn entered(&self) {
        self.queued.fetch_sub(1, Ordering::SeqCst);
        self.entries.fetch_add(1, Ordering::SeqCst);
    }

    /// 錠を放した後、そのとき待っていた者がいれば、取った回数が `seen` から進むまで譲る。
    ///
    /// # 契約
    /// - 前: `seen` は錠を放す前に読んだ取った回数で、錠は放してある @caller
    /// - 後: 待っている者がいないか、`seen` の後に誰かが錠を取った @test(yielding_waits_until_the_queued_entry_has_taken_the_lock) @test(settling_in_turns_lets_another_entry_take_the_lock_between_batches)
    fn yield_to_queued(&self, seen: u64) {
        while self.queued.load(Ordering::SeqCst) != 0 && self.entries.load(Ordering::SeqCst) == seen {
            yield_now();
        }
    }
}

/// 参照ホスト。複製は同じホストを指す。
pub struct Host<C, P> {
    inner: Arc<Inner<C, P>>,
}

impl<C, P> Clone for Host<C, P> {
    fn clone(&self) -> Host<C, P> {
        Host { inner: Arc::clone(&self.inner) }
    }
}

type Guard<'a, C, P> = MutexGuard<'a, State<C, P>>;

/// [`Host::settle_in_turns`] の結果: 取り直した錠と、settle の結果。
type Turns<'a, C, P> = (Guard<'a, C, P>, Result<bool, HostFault>);

/// [`Host::lock`] の結果。中の錠は [`Host::admit`] だけが取り出すので、入口の数えを終えずに錠を使うことはできない
/// (レビュー 3c0c986 §4 の arrive → lock → admit)。
#[must_use = "Host::admit へ渡す。渡さないと、錠を待っている数が戻らない"]
struct Waited<'a, C, P>(Result<Guard<'a, C, P>, HostFault>);

/// 錠を待ち始めたことを数えた印 ([`Host::arrive`] だけが作る)。
#[must_use = "Host::lock へ渡す。捨てると、待っている数が戻らない"]
struct Arrived(());

/// [`Host::fire_due`] の結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fired {
    /// 期限が来たか。
    fired: bool,
    /// 今の時刻までの期限がまだ残っているか (kome の advance が区切って返った)。
    more: bool,
}

/// [`Host::settle`] の結果。
#[must_use = "more が真なら期限が残っている。錠を取り直して settle をもう一度呼ぶ"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Settled {
    /// 期限が来たか、頼まれた仕事があったか、閉じたか。
    changed: bool,
    /// 今の時刻までの期限がまだ残っているか。
    more: bool,
}

/// 外のコード (呼び出し側の関数、Personality、実行器) を動かす入口が、巻き戻し (panic) で抜ける
/// ときに、ホストを閉じ、眠っている worker と待っている者を全て起こす。
///
/// 入口は錠を取る前にこれを作る。巻き戻しでは錠が先に放され (壊れた錠になる)、その後でこれが
/// 起こすので、既に眠っていた者も起きて、壊れた錠を見て `Poisoned` で戻るか、閉じたホストを見て
/// 戻る。錠を持たずに巻き戻した (実行器の中の panic) ときは、錠を取ってホストを閉じる。
struct WakeOnUnwind<'a, C, P: Personality<C>> {
    host: &'a Host<C, P>,
}

impl<C, P: Personality<C>> Drop for WakeOnUnwind<'_, C, P> {
    /// # 契約
    /// - 前: 作った入口の錠は放してある (錠より先に作る) @caller
    /// - 後: 巻き戻しの途中なら、錠が壊れていなければホストを閉じ、待っている全員を起こす。そうでなければ何もしない @test(a_panic_wakes_those_already_asleep_in_every_entry)
    /// - 変える: self.host
    fn drop(&mut self) {
        if !panicking() {
            return;
        }
        // 入口の数えを通して取る。数えずに待つと、区切りで錠を譲る側から見えず、区切りの間に入れない。
        if let Ok(mut guard) = self.host.admit(self.host.lock(self.host.arrive())) {
            guard.close();
        }
        self.host.wake_everyone();
    }
}

impl<C, P: Personality<C>> Host<C, P> {
    /// `Kernel` の worker の上限 ([`kome::Limits::workers`]) と同じ数の worker を持つホストを作る。
    /// 時刻は `clock` から読む。
    ///
    /// worker の数を別に受け取らないので、ホストの worker が `Kernel` の上限より多くなることは無い
    /// (多いと、worker が重なった瞬間に `grant` が `Exhausted(Workers)` で失敗する。レビュー e1a4c2c §2.2)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 閉じていない、`kernel.limits().workers()` 個の worker の席を持つホスト @test(workers_run_every_thread_to_its_end) @test(the_host_has_as_many_workers_as_the_kernel_allows)
    pub fn new(kernel: Kernel, personality: P, clock: Clock) -> Host<C, P> {
        let workers = kernel.limits().workers();
        let contexts = Contexts::new(&kernel);
        let state = State { kernel, contexts, stage: Stage::new(personality), unhandled: Vec::new(), idle: 0, watchers: 0 };
        let seats = (0..workers).map(|_| Seat { interrupt: InterruptSlot::new(), taken: AtomicBool::new(false) }).collect();
        Host { inner: Arc::new(Inner { state: Mutex::new(state), work: Condvar::new(), watch: Condvar::new(), seats, clock, turnstile: Turnstile::default() }) }
    }

    /// worker の数 (`Kernel` の worker の上限と同じ)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: worker の席の数 @test(the_host_has_as_many_workers_as_the_kernel_allows)
    #[must_use]
    pub fn workers(&self) -> usize {
        self.inner.seats.len()
    }

    /// 錠を待ち始めたことを数える。錠を取るには、ここで得た印を [`Host::lock`] へ渡し、その結果を
    /// [`Host::admit`] へ渡す (`self.admit(self.lock(self.arrive()))`)。数えない入口は、錠を譲る側
    /// ([`Host::hand_over`]) から見えず、区切りの間に入れない。
    ///
    /// # 契約
    /// - 前: 錠を持っていない @caller
    /// - 後: 錠を待っている数が一つ増え、錠を取る印を返す @test(settling_in_turns_lets_another_entry_take_the_lock_between_batches)
    /// - 変える: self.inner
    /// - 失敗: 何も変えない
    fn arrive(&self) -> Arrived {
        self.inner.turnstile.arrive();
        Arrived(())
    }

    /// 錠を取る。待ち始めたことを数えた印 ([`Host::arrive`]) が要る。取った結果は [`Host::admit`] へ渡す。
    ///
    /// # 契約
    /// - 前: `arrived` はこの錠を取るために、いま数えた印 @caller
    /// - 拒む: 錠を持ったスレッドがパニックしていれば `Poisoned`
    /// - 後: 錠を取った状態
    /// - 変える: self.inner
    /// - 失敗: 何も変えない
    fn lock(&self, arrived: Arrived) -> Waited<'_, C, P> {
        let Arrived(()) = arrived;
        Waited(self.inner.state.lock().map_err(|_| HostFault::Poisoned))
    }

    /// 錠を取り終えた (取れなかったときも) ことを数え、錠を返す。
    ///
    /// # 契約
    /// - 前: `waited` は [`Host::lock`] の結果 @caller
    /// - 拒む: 錠が壊れていれば `Poisoned` (数えはしてある)
    /// - 後: 錠を待っている数が一つ減り、取った回数が一つ増え、錠を返す @test(settling_in_turns_lets_another_entry_take_the_lock_between_batches)
    /// - 変える: self.inner
    /// - 失敗: 変えうる self.inner — 錠が壊れていても数えは進める (進めないと、譲る側が待ち続ける)
    fn admit<'h>(&'h self, waited: Waited<'h, C, P>) -> Result<Guard<'h, C, P>, HostFault> {
        self.inner.turnstile.entered();
        let Waited(guard) = waited;
        guard
    }

    /// 錠を放し、そのとき [`Host::lock`] で待っていた者がいれば、誰か一人が錠を取るまで譲ってから取り直す。
    /// 放した直後に自分が取り直すと、待っている者はいつまでも入れない (標準の錠は順番を守らない) ので、
    /// 錠を区切って持つ意味が無くなる (レビュー 3d324ba §4)。
    ///
    /// # 契約
    /// - 前: `guard` はこのホストの錠 @caller
    /// - 拒む: 取り直した錠が壊れていれば `Poisoned`
    /// - 後: 放したときに待っていた者がいれば、そのうちの誰かが錠を取った後で、取り直した錠を返す @test(settling_in_turns_lets_another_entry_take_the_lock_between_batches)
    /// - 変える: guard, self.inner
    /// - 失敗: 変えうる guard, self.inner — 錠は放してあり、取り直せなかった
    fn hand_over<'h>(&'h self, guard: Guard<'h, C, P>) -> Result<Guard<'h, C, P>, HostFault> {
        let seen = self.inner.turnstile.entries.load(Ordering::SeqCst);
        drop(guard);
        self.inner.turnstile.yield_to_queued(seen);
        self.admit(self.lock(self.arrive()))
    }

    /// worker への割り込みの求めを見る口。実行器に持たせる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `worker` がこのホストに無ければ `NoWorker` @test(an_interrupt_reaches_the_running_worker_without_the_lock)
    /// - 後: `worker` の割り込みの求めを見る口 @test(an_interrupt_reaches_the_running_worker_without_the_lock)
    pub fn interrupt(&self, worker: WorkerId) -> Result<Interrupt, HostFault> {
        Ok(self.seat(worker)?.interrupt.watch())
    }

    /// `worker` の席。ホストの入口 ([`Host::work`]・[`Host::interrupt`]) と、割り込みを届ける処理は、
    /// worker の番号をここだけで確かめる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `worker` がこのホストの worker の数以上なら `NoWorker` @test(every_entry_refuses_a_worker_the_host_does_not_have)
    /// - 後: `worker` の席 @test(an_interrupt_reaches_the_running_worker_without_the_lock)
    fn seat(&self, worker: WorkerId) -> Result<&Seat, HostFault> {
        usize::try_from(worker.get()).ok().and_then(|at| self.inner.seats.get(at)).ok_or(HostFault::NoWorker)
    }

    /// `worker` の席を取る。既に誰かが [`Host::work`] の中でその席を持っていれば拒む。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `worker` が無ければ `NoWorker`、席が取られていれば `WorkerBusy`。どちらも何も変えない @test(a_worker_number_works_once_at_a_time) @test(every_entry_refuses_a_worker_the_host_does_not_have)
    /// - 後: 席を取った。返した値を落とすと席が空く @test(a_worker_number_works_once_at_a_time)
    /// - 変える: self.inner
    /// - 失敗: 何も変えない @test(a_worker_number_works_once_at_a_time)
    fn take_seat(&self, worker: WorkerId) -> Result<Taken<'_>, HostFault> {
        let seat = self.seat(worker)?;
        seat.taken.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).map_err(|_| HostFault::WorkerBusy)?;
        Ok(Taken { seat })
    }

    /// 時刻を進め、kome が外へ頼んだ仕事を処理する。錠の中で、状態を変えた後に必ず呼ぶ。
    /// 期限が来たか、頼まれた仕事があったか (あれば、待っている者を起こす) と、期限がまだ残っているかを返す。
    ///
    /// kome の目安 ([`kome::Limits::advance_batch`]) は期限の処理を区切る目安で、一度の呼び出しの処理量の上限ではない。
    /// 同じ時刻に並ぶ期限 (kome は分けない)、周期タイマのまとめ処理 (一回で O(D + T log T)。D は期限の列の長さ、
    /// T は進めるタイマの数)、頼まれた仕事の処理が足した期限と仕事 (kome の `advance` が残りなしで返っても、仕事を
    /// 処理した周はもう一度回る) によって、一度の呼び出しの処理量は目安を超えうる。Personality の処理の時間を含め、
    /// 錠を持つ時間の上限は保証しない。保証するのは、kome が期限を区切って返した (`more` が真の) ときに、そこで返る
    /// ことだけである。そのとき呼んだ側は錠を譲ってから続ける ([`Host::settle_in_turns`]、worker の一周。
    /// レビュー 3d324ba §4、レビュー 3c0c986 §1)。
    ///
    /// 失敗は、返す前に同じ錠の中で `Failed` に確定する。段階が `Failed` なら、時計を進めず、
    /// Personality も呼ばず、ホストの内側の後始末 (割り込みを届ける、終了したスレッドの文脈を捨てる)
    /// だけをして、残りの頼まれた仕事を [`State::unhandled`] へ移す。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ぶ @caller
    /// - 拒む: kome か Personality の失敗は `Kernel`。名指しの worker が無ければ `NoWorker`。どれも返す前に `Failed` に確定する @test(a_failing_callback_closes_the_host_through_every_entry) @test(a_failed_personality_is_never_called_again)
    /// - 後: 段階が `Failed` でなく期限が残っていなければ (`more` が偽)、kome の時刻が時計に追いつき、今の時刻までの期限も頼まれた仕事も (仕事の処理が足した期限と仕事も含めて) 残っておらず、Personality が終わったなら `Closing`。期限が残っていれば `more` が真で、kome が区切って返るまでの期限 (目安を超えうる) と、それまでに頼まれた仕事を処理した。`Failed` なら時刻は変えず、頼まれた仕事は残っておらず (割り込みは届け、終了したスレッドの文脈は捨て、他は `unhandled` へ)、`more` は偽。期限が来たか仕事があったか閉じたとき `changed` が真 @test(a_deadline_at_the_current_time_fires_once_without_the_clock_moving) @test(a_deadline_set_by_an_effect_at_the_current_time_fires_before_the_host_returns) @test(a_thread_ended_while_not_running_leaves_no_context_behind) @test(a_failed_host_still_returns_permits_drops_contexts_and_delivers_interrupts) @test(one_settle_fires_at_most_one_batch_of_deadlines) @test(one_settle_fires_every_deadline_of_one_instant_past_the_batch) @test(effects_that_set_deadlines_keep_one_settle_going_past_the_batch)
    /// - 変える: state.kernel, state.contexts, state.stage, state.unhandled
    /// - 失敗: 変えうる state.kernel, state.contexts, state.stage, state.unhandled — 仕事を途中まで処理した後に失敗しうる。段階は `Failed` に確定している @test(a_failing_worker_closes_the_host_for_the_others)
    fn settle(&self, state: &mut State<C, P>) -> Result<Settled, HostFault> {
        let settled = self.settle_phase(state);
        state.checked(settled)
    }

    /// 期限が残らなくなるまで [`Host::settle`] を繰り返す。settle が `more` を真で返すたびに、起きる理由のある者を
    /// 起こしてから錠を譲って ([`Host::hand_over`]) 取り直すので、区切りの間に他の入口と worker が錠を取れる。
    /// 区切りの間に錠を取った者は、今の時刻までの期限が一部だけ処理された途中の状態を見る。一度の settle の処理量と
    /// 錠を持つ時間は [`Host::settle`] のとおり目安を超えうるので、錠を持つ時間の上限は保証しない。
    /// `before` は、呼んだ側が状態を変える前の最も近い期限。
    ///
    /// # 契約
    /// - 前: `guard` はこのホストの錠 @caller
    /// - 拒む: 取り直した錠が壊れていれば `Poisoned`。settle の失敗は二つ目の値に入り、同じ錠の中で `Failed` に確定している
    /// - 後: 取り直した錠と、settle の結果 (期限が来たか仕事があったか閉じたとき真) を返す。成功なら最後の settle の `more` が偽で、返した時点で今の時刻までの期限が残っていない @test(a_deadline_at_the_current_time_fires_once_without_the_clock_moving) @test(settling_in_turns_lets_another_entry_take_the_lock_between_batches)
    /// - 順序: 一度ごとに錠を放す前に、待っている者と、起きる理由のある worker を起こす @test(settling_in_turns_lets_another_entry_take_the_lock_between_batches)
    /// - 変える: guard, self.inner
    /// - 失敗: 変えうる guard, self.inner — 途中まで処理した期限と仕事は残る
    fn settle_in_turns<'h>(&'h self, mut guard: Guard<'h, C, P>, before: Option<Instant>) -> Result<Turns<'h, C, P>, HostFault> {
        let mut changed = false;
        loop {
            match self.settle(&mut guard) {
                Ok(Settled { changed: now, more }) => {
                    changed |= now;
                    if !more {
                        return Ok((guard, Ok(changed)));
                    }
                }
                Err(fault) => return Ok((guard, Err(fault))),
            }
            self.wake(&guard, before);
            guard = self.hand_over(guard)?;
        }
    }

    /// [`Host::settle`] の中身。段階ごとの処理を選ぶ。失敗の確定は呼んだ側が行う。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ぶ @caller
    /// - 拒む: kome か Personality の失敗は `Kernel`。名指しの worker が無ければ `NoWorker`
    /// - 後: [`Host::settle`] の「後」と同じ @test(a_deadline_at_the_current_time_fires_once_without_the_clock_moving) @test(a_failed_host_still_returns_permits_drops_contexts_and_delivers_interrupts)
    /// - 変える: state.kernel, state.contexts, state.stage, state.unhandled
    /// - 失敗: 変えうる state.kernel, state.contexts, state.stage, state.unhandled — 仕事を途中まで処理した後に失敗しうる
    fn settle_phase(&self, state: &mut State<C, P>) -> Result<Settled, HostFault> {
        match state.phase() {
            Phase::Failed(_) => return Ok(Settled { changed: self.drain_effects(state)?, more: false }),
            Phase::Open | Phase::Closing => {}
        }
        let now = self.inner.clock.at_least(state.kernel.now());
        let mut changed = false;
        // Personality の effect も Kernel を変える (今の時刻の期限を設定しうる) ので、期限の処理と
        // 頼まれた仕事の処理を、同じ時刻でどちらにも残りが無くなるまで繰り返す。仕事を一つも処理
        // しなかった周では、期限を処理した後に誰も Kernel を変えていないので、ここで終わる。
        loop {
            let fired = self.fire_due(state, now)?;
            changed |= fired.fired;
            let drained = self.drain_effects(state)?;
            changed |= drained;
            if fired.more {
                // kome が区切って返ったので、ここで返る。残りは呼んだ側が錠を譲って取り直してから続ける。
                return Ok(Settled { changed, more: true });
            }
            if !drained {
                break;
            }
        }
        let finished = match state.phase() {
            Phase::Open => state.live().is_some_and(|live| live.finished()),
            Phase::Closing | Phase::Failed(_) => false,
        };
        if finished {
            state.close();
            changed = true;
        }
        Ok(Settled { changed, more: false })
    }

    /// 時刻を `now` へ向けて、kome の目安 ([`kome::Limits::advance_batch`]) で区切って進める。期限が来たか、
    /// まだ残っているかを返す。
    ///
    /// 一度の呼び出しは [`Kernel::advance`] を一度だけ呼ぶ。その処理量は kome の契約のとおり目安を超えうる (同じ時刻に
    /// 並ぶ期限は分けず、周期タイマのまとめ処理は一回で O(D + T log T)) ので、錠を持つ時間の上限は保証しない
    /// (レビュー 3c0c986 §1)。残りは、呼んだ側が錠を譲って取り直してから同じ時刻で続ける ([`Host::settle_in_turns`]、
    /// worker の一周。レビュー 3d324ba §4)。
    /// `now` は [`Clock::at_least`] で kome の時刻以上にしてある。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ぶ。`now` は kome の時刻以上 @caller
    /// - 拒む: kome の失敗は `Kernel` (`now` が kome の時刻より前なら `Kernel(Refused(TimeReversed))`)
    /// - 後: kome の `advance` を一度だけ呼んだ。残っていなければ kome の時刻が `now` で、`now` までの期限が残っていない。期限が来たか、残っているかを返す @test(a_deadline_at_the_current_time_fires_once_without_the_clock_moving) @test(a_restored_kernel_keeps_its_deadlines_under_the_real_clock) @test(one_settle_fires_at_most_one_batch_of_deadlines)
    /// - 変える: state.kernel
    /// - 失敗: 何も変えない
    fn fire_due(&self, state: &mut State<C, P>, now: Instant) -> Result<Fired, HostFault> {
        let advanced = state.kernel.advance(now)?;
        Ok(Fired { fired: advanced.fired() != 0, more: advanced.more() })
    }

    /// kome が外へ頼んだ仕事を、残りが無くなるまで処理する。一つでも処理したとき真。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ぶ @caller
    /// - 拒む: kome か Personality の失敗は `Kernel`。名指しの worker が無ければ `NoWorker`
    /// - 後: 頼まれた仕事が残っていない。割り込みは名指しの worker の置き場へ渡し、終了したスレッドの文脈は捨て、他は段階が `Failed` でなければ Personality へ、`Failed` なら `unhandled` へ渡した。一つでも処理したとき真 @test(a_deadline_set_by_an_effect_at_the_current_time_fires_before_the_host_returns) @test(a_thread_ended_while_not_running_leaves_no_context_behind) @test(a_failed_host_still_returns_permits_drops_contexts_and_delivers_interrupts)
    /// - 変える: state.kernel, state.contexts, state.stage, state.unhandled
    /// - 失敗: 変えうる state.kernel, state.contexts, state.stage, state.unhandled — 仕事を途中まで処理した後に失敗しうる。呼んだ側が同じ錠の中で `Failed` に確定する
    fn drain_effects(&self, state: &mut State<C, P>) -> Result<bool, HostFault> {
        let mut drained = false;
        while let Some(effect) = state.kernel.poll_effect() {
            drained = true;
            if let Effect::Interrupt { worker, run, .. } = effect {
                self.seat(worker)?.interrupt.ask(run);
                continue;
            }
            if let Effect::ThreadExited { thread, .. } = effect {
                // 実行していない間に終了したスレッドの文脈を捨てる。実行して終了したものは
                // finish_run が既に取り除いているので、無いのは誤りではない。
                match state.contexts.remove(thread) {
                    Ok(_) | Err(Error::Refused(Refusal::NoContext)) => {}
                    Err(error) => return Err(HostFault::Kernel(error)),
                }
            }
            match state.live() {
                Some(mut live) => live.effect(effect)?,
                None => state.unhandled.push(effect),
            }
        }
        Ok(drained)
    }

    /// 状態を変えた後に、起きる理由のある者だけを起こす。`before` は変える前の最も近い期限。
    ///
    /// 眠っている worker が起きる理由は三つある: 閉じた、貸せるスレッドがあるかもしれない、
    /// 待つべき期限が変わった。数は錠の中で数えているので、待っている者がいなければ何も呼ばない。
    ///
    /// # 契約
    /// - 前: 錠の中で呼び、`before` は変える前の最も近い期限 @caller
    /// - 後: 待っている者がいれば起こし、眠っている worker は閉じたか貸せるスレッドがあるか期限が変わったときだけ起こす @test(one_worker_and_the_waiter_never_miss_each_other) @test(an_idle_worker_is_woken_for_new_work)
    fn wake(&self, state: &State<C, P>, before: Option<Instant>) {
        if state.watchers != 0 {
            self.inner.watch.notify_all();
        }
        let reason = state.phase() != Phase::Open || state.kernel.ready_count() != 0 || state.kernel.next_deadline() != before;
        if state.idle != 0 && reason {
            self.inner.work.notify_all();
        }
    }

    /// 錠の中で状態を使う。終わったら、頼まれた仕事を処理し、待っている全員を起こす。
    ///
    /// プロセスやスレッドを作る、I/O の完了を伝える、といった外からの操作は全てここを通る。
    /// 頼まれた仕事の処理が失敗したら、worker が失敗したときと同じく、同じ錠の中で `Failed` に確定する
    /// ([`Personality`] の契約: ホストは失敗を返して閉じ、続けない)。`Failed` のホストでも `act` は呼ぶ
    /// (監査、割り込みの求め。後始末の取り出しは [`Host::take_unhandled`]) が、Personality は呼ばない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 錠が壊れていれば `Poisoned`。後の処理の失敗は `Kernel` か `NoWorker` で、同じ錠の中で `Failed` に確定する @test(a_failing_worker_closes_the_host_for_the_others) @test(a_failing_callback_closes_the_host_through_every_entry)
    /// - 後: `act` を錠の中で一度だけ呼び、頼まれた仕事を処理し (`Failed` なら Personality を呼ばずに)、起きる理由のある者を起こし、`act` の結果を返す @test(workers_run_every_thread_to_its_end) @test(an_idle_worker_is_woken_for_new_work) @test(a_failed_personality_is_never_called_again)
    /// - 順序: `act` の変化は、戻る前に待っている全員から見える。`act` か頼まれた仕事の処理が panic で巻き戻すときも、既に眠っていた worker と待っている者を起こす (錠は壊れ、それぞれ `Poisoned` で戻る) @test(one_worker_and_the_waiter_never_miss_each_other) @test(a_panic_wakes_those_already_asleep_in_every_entry)
    /// - 変える: self.inner
    /// - 失敗: 変えうる self.inner — `act` の変化と途中まで処理した仕事は残り、段階は `Failed` に確定している。錠が壊れていれば何も変えない @test(a_failing_callback_closes_the_host_through_every_entry)
    pub fn with<R>(&self, act: impl FnOnce(&mut State<C, P>) -> R) -> Result<R, HostFault> {
        let _waker = WakeOnUnwind { host: self };
        let mut guard = self.admit(self.lock(self.arrive()))?;
        let before = guard.kernel.next_deadline();
        let result = act(&mut guard);
        // 失敗なら settle が同じ錠の中で `Failed` に確定しているので、眠っている worker と待っている者は wake が起こす。
        let (guard, settled) = self.settle_in_turns(guard, before)?;
        self.wake(&guard, before);
        drop(guard);
        settled.map(|_| result)
    }

    /// `Failed` の後に Personality に渡さなかった頼まれた仕事を、出た順に取り出す。外の I/O を始めた者や実体の
    /// 中身を持つ者 (ホストの持ち主) が、自分の資源を片付けるために使う。
    ///
    /// 同じ錠の中で、先に kome が出している頼まれた仕事を処理してから取り出す。`Failed` のホストでは、それは
    /// ホストの内側の後始末 (割り込みを届ける、終了したスレッドの文脈を捨てる) と `unhandled` への移送だけで、
    /// Personality を呼ばず、時計も進めない。取り出せるのは、この呼び出しの時点で kome が出している仕事までで
    /// ある: この後に戻る worker や、後で完了を伝える I/O が出す仕事は、次の呼び出しで取り出す。
    /// `Failed` でないホストでは、頼まれた仕事は Personality が処理するので、空を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 錠が壊れていれば `Poisoned`。頼まれた仕事の処理の失敗は [`Host::with`] と同じ (同じ錠の中で `Failed` に確定し、何も取り出さない。残りは次の呼び出しで取り出せる) @test(a_failed_host_hands_back_pending_effects_in_one_call)
    /// - 後: 呼び出しの時点で kome が出していた頼まれた仕事を処理し、Personality に渡さなかったものを出た順に返し、`unhandled` は空になる。`Failed` でなければ空を返す @test(a_failed_host_hands_back_pending_effects_in_one_call) @test(a_failed_personality_is_never_called_again)
    /// - 順序: 処理と取り出しは同じ錠の中で起こり、間に別の操作は入らない。後で戻る worker や I/O の仕事は含まない @test(a_failed_host_hands_back_pending_effects_in_one_call)
    /// - 変える: self.inner
    /// - 失敗: 変えうる self.inner — 途中まで処理した仕事は残り、段階は `Failed` に確定している。錠が壊れていれば何も変えない @test(a_failing_callback_closes_the_host_through_every_entry)
    pub fn take_unhandled(&self) -> Result<Vec<Effect>, HostFault> {
        let _waker = WakeOnUnwind { host: self };
        let guard = self.admit(self.lock(self.arrive()))?;
        let before = guard.kernel.next_deadline();
        let (mut guard, settled) = self.settle_in_turns(guard, before)?;
        let taken = match settled {
            Ok(_) => Ok(guard.take_unhandled()),
            Err(fault) => Err(fault),
        };
        self.wake(&guard, before);
        drop(guard);
        taken
    }

    /// `done` が真を返すまで待つ。`done` は錠の中で、状態が変わるたびに呼ばれる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 錠が壊れていれば `Poisoned`
    /// - 後: `done` が真になったか、段階が `Open` でなくなった @test(workers_run_every_thread_to_its_end) @test(the_host_closes_itself_when_the_personality_is_finished)
    /// - 順序: 状態が変わるたびに起こされ、変化を取りこぼさない。`done` が panic で巻き戻すときも、ほかに待っている者と眠っている worker を起こす @test(one_worker_and_the_waiter_never_miss_each_other) @test(a_panic_wakes_those_already_asleep_in_every_entry)
    /// - 変える: self.inner
    /// - 失敗: 変えうる self.inner — 待っている間に錠が壊れたら、待っている者の数は戻らない (壊れた錠の中身は誰も使わない) @test(a_poisoned_host_refuses_every_entry)
    pub fn wait_until(&self, mut done: impl FnMut(&State<C, P>) -> bool) -> Result<(), HostFault> {
        let _waker = WakeOnUnwind { host: self };
        let mut guard = self.admit(self.lock(self.arrive()))?;
        while !done(&guard) && guard.phase() == Phase::Open {
            guard.watchers = guard.watchers.saturating_add(1);
            guard = self.inner.watch.wait(guard).map_err(|_| HostFault::Poisoned)?;
            guard.watchers = guard.watchers.saturating_sub(1);
        }
        Ok(())
    }

    /// 全ての worker に終わるよう伝える。実行中のゲストは、止まったところで終わる。段階が `Open` なら
    /// `Closing` にする。`Failed` のホストは `Failed` のまま (最初の失敗を残す)。
    ///
    /// 錠が壊れていても、待っている全員を起こしてから `Poisoned` を返す (起こされた者は壊れた錠を
    /// 見て `Poisoned` で戻る)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 錠が壊れていれば、状態を変えずに待っている全員を起こして `Poisoned` @test(a_poisoned_host_refuses_every_entry) @test(closing_a_poisoned_host_still_wakes_those_already_asleep)
    /// - 後: 段階が `Open` でなくなり (`Failed` なら変えない)、待っている全員が起こされる @test(workers_run_every_thread_to_its_end) @test(a_failed_host_keeps_its_first_failure)
    /// - 順序: 実行中の worker は、ゲストが止まったところで戻る @test(workers_run_every_thread_to_its_end)
    /// - 変える: self.inner
    /// - 失敗: 変えうる self.inner — 錠の入口の数えだけが進み、段階は変えない @test(a_poisoned_host_refuses_every_entry)
    pub fn close(&self) -> Result<(), HostFault> {
        match self.admit(self.lock(self.arrive())) {
            Ok(mut guard) => {
                State::close(&mut guard);
                drop(guard);
                self.wake_everyone();
                Ok(())
            }
            Err(fault) => {
                self.wake_everyone();
                Err(fault)
            }
        }
    }

    /// 手で進める時計 ([`Clock::manual`]) を `to` まで進める (既に `to` より先なら進めない)。進めた時刻までの
    /// 期限と頼まれた仕事は [`Host::with`] と同じく同じ錠の中で処理し、時刻が進んだら、眠っている worker と
    /// 待っている者を全て起こす。段階が `Failed` なら、時計は進めるが kome の時刻は進めない
    /// ([`Host::with`] と同じく、`Failed` のホストは期限を処理しない)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 時計が実時間で進むなら、何も変えずに `RealTimeClock` (ホストを閉じない) @test(advancing_a_manual_clock_wakes_the_worker_sleeping_until_then)。錠が壊れていれば `Poisoned`。後の処理の失敗は [`Host::with`] と同じ
    /// - 後: 時計の時刻が、前の時刻と `to` の遅くない方になり、段階が `Failed` でなければ kome の時刻がそこまで進んで、その時刻までの期限は残っていない。待っている者は起こされ、期限を処理して貸せるスレッドか最も近い期限が変わったら眠っている worker も起こされている ([`Host::with`] の起こし方) @test(advancing_a_manual_clock_wakes_the_worker_sleeping_until_then) @test(any_schedule_of_the_storm_runs_every_thread_to_its_end)
    /// - 順序: 時刻を進めることと期限の処理は同じ錠の中で起こり、錠を放した後に、進めた時刻までの期限を待って眠り続ける worker はいない @test(advancing_a_manual_clock_wakes_the_worker_sleeping_until_then)
    /// - 変える: self.inner
    /// - 失敗: 変えうる self.inner — 時計は進み、途中まで処理した仕事は残り、段階は `Failed` に確定している。実時間の時計と壊れた錠では何も変えない @test(advancing_a_manual_clock_wakes_the_worker_sleeping_until_then)
    pub fn advance_clock(&self, to: Instant) -> Result<(), HostFault> {
        let Source::Manual(nanos) = &self.inner.clock.source else { return Err(HostFault::RealTimeClock) };
        // 起こすのは with の wake に任せる: 進めた時刻までの期限を処理して、貸せるスレッドか最も近い期限が変われば、
        // 眠っている worker を起こす (待っている者は毎回起こす)。どちらも変わらなければ、眠っている worker が待つ
        // 期限はまだ来ていない (自前レビュー 282563c §R4-1: ここで全員を起こし直していたが、変異試験で、起こさなくても
        // 試験の結果が変わらないことが分かった。起こし直す理由が無い)。
        self.with(|_| {
            nanos.fetch_max(to.nanos(), Ordering::SeqCst);
        })
    }

    /// 閉じたときと失敗したときに、待っている全員を起こす。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 眠っている worker と待っている者を全て起こす @test(a_failing_worker_closes_the_host_for_the_others)
    fn wake_everyone(&self) {
        self.inner.work.notify_all();
        self.inner.watch.notify_all();
    }

    /// 起こされるか、最も近い期限が来るまで眠る。
    ///
    /// # 契約
    /// - 前: `guard` は錠の中の状態 @caller
    /// - 拒む: 錠が壊れていれば `Poisoned`
    /// - 後: 起こされるか、実時間の時計なら最も近い期限が来た後の、錠を取った状態 (手で進める時計なら、起こされるまで眠る)。眠っている数は元に戻る @test(an_idle_worker_wakes_for_the_next_deadline) @test(a_deadline_set_by_a_returning_worker_wakes_a_sleeping_one) @test(advancing_a_manual_clock_wakes_the_worker_sleeping_until_then)
    /// - 変える: guard
    /// - 失敗: 変えうる guard — 眠っている間に錠が壊れたら、眠っている数は戻らない (壊れた錠の中身は誰も使わない)
    fn sleep<'a>(&self, mut guard: Guard<'a, C, P>) -> Result<Guard<'a, C, P>, HostFault> {
        guard.idle = guard.idle.saturating_add(1);
        // 手で進める時計の時刻は `advance_clock` だけが進め、進めたら眠っている worker を起こすので、
        // 期限までの時間を実時間で待たない (仮想の 1 時間を実時間で 1 時間眠らない。レビュー e1a4c2c §2.6)。
        let deadline = match self.inner.clock.source {
            Source::Elapsed { .. } => guard.kernel.next_deadline(),
            Source::Manual(_) => None,
        };
        let woken = match deadline {
            Some(deadline) => {
                let left = deadline.nanos().saturating_sub(self.inner.clock.now().nanos());
                let waited = self.inner.work.wait_timeout(guard, Duration::from_nanos(left));
                waited.map(|(guard, _)| guard).map_err(|_| HostFault::Poisoned)
            }
            None => self.inner.work.wait(guard).map_err(|_| HostFault::Poisoned),
        };
        let mut guard = woken?;
        guard.idle = guard.idle.saturating_sub(1);
        Ok(guard)
    }

    /// worker として働く。[`Host::close`] が呼ばれるまで戻らない。
    ///
    /// 失敗で戻るときは、失敗を見つけた錠の中で `Failed` に確定しているので、ほかの worker も終わる。
    /// 段階が `Open` でなくなったら戻る。`Failed` の後に戻ってきた実行は、実行権を返すが Personality に
    /// 渡さない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `worker` がこのホストの worker の数以上なら `NoWorker`、同じ番号の worker が既に `work` の中にいれば `WorkerBusy`。どちらも何も変えない (ホストを閉じない) @test(every_entry_refuses_a_worker_the_host_does_not_have) @test(a_worker_number_works_once_at_a_time)。実行器が panic すれば、その実行を kome から取り戻し、段階を `Failed(ExecutorPanicked)` に確定して `ExecutorPanicked` を返す @test(kome-host-std::host a_panicking_executor_fails_the_host_and_gives_the_run_back) @test(kome-host-std::loom a_panicking_executor_fails_the_host_and_gives_the_run_back)。kome か Personality の失敗は `Kernel`、錠が壊れていれば `Poisoned`、割り込みの名指しの worker が無ければ `NoWorker` @test(a_failing_worker_closes_the_host_for_the_others)
    /// - 後: ホストが閉じるまで、貸されたスレッドを `executor` で実行して返す @test(workers_run_every_thread_to_its_end) @test(any_schedule_of_the_storm_runs_every_thread_to_its_end)
    /// - 変える: executor, self.inner
    /// - 失敗: 変えうる executor, self.inner — ゲストを実行した後に失敗しうる。段階は `Failed` に確定しており、他の worker も戻る @test(a_failing_worker_closes_the_host_for_the_others)
    /// - 順序: 取りこぼした通知や二重の実行は起こらない。失敗の確定と、他の worker が次に Personality を呼ぶかの判断は同じ錠で順序づくので、失敗した Personality を他の worker が呼ぶことは無い @test(kome-host-std::loom a_failed_personality_is_never_called_again_by_another_worker)。実行器の panic は `Failed` に確定し、Personality が panic で巻き戻すときはホストを閉じる。どちらも眠っている worker と待っている者を起こす @test(two_workers_share_one_thread) @test(two_workers_run_two_threads_to_their_ends) @test(a_panic_wakes_those_already_asleep_in_every_entry)
    pub fn work<E: Executor<Context = C>>(&self, worker: WorkerId, executor: &mut E) -> Result<(), HostFault> {
        let _waker = WakeOnUnwind { host: self };
        // 番号の誤りと同じ番号の二人目は、ホストの状態と関係が無いので、閉じずに拒む。
        let _seat = self.take_seat(worker)?;
        let result = self.work_until_closed(worker, executor);
        if result.is_err() {
            if cfg!(host_fail_late) && let (Err(fault), Ok(mut guard)) = (result, self.inner.state.lock()) { guard.fail(fault); }
            // 失敗は見つけた錠の中で確定している。錠が壊れていても、待っている全員を起こす。
            self.wake_everyone();
        }
        result
    }

    /// 実行器が panic した実行を終わらせる。実行権と文脈は panic で失われたものとして捨て、実行は
    /// kome から取り戻し (スレッドはサービス中か、終了の要求があれば終了)、段階を `Failed` に確定する。
    /// 取り戻すのが失敗すればその失敗を、そうでなければ `ExecutorPanicked` を最初の失敗として残し、
    /// 確定した失敗を返す。錠が壊れていれば `Poisoned` を返す (壊れた錠の中身は誰も使わない)。
    ///
    /// # 契約
    /// - 前: `run` は `worker` の実行 `lent` で、実行器がその実行の中で panic した @caller
    /// - 後: 錠が壊れていなければ、実行権の記録は kome から外れ、段階は `Failed` で、頼まれた仕事はホストの内側の後始末だけをして `unhandled` に残る。確定した失敗を返す @test(kome-host-std::host a_panicking_executor_fails_the_host_and_gives_the_run_back)
    /// - 変える: self.inner
    fn give_up(&self, worker: WorkerId, lent: RunGen, run: kome::StartedRun<C>) -> HostFault {
        drop(run);
        let Ok(mut guard) = self.admit(self.lock(self.arrive())) else { return HostFault::Poisoned };
        let state = &mut *guard;
        // `host_keep_lost_run` は、実行を取り戻さない誤り (レビュー e1a4c2c §2.1 の前の形) を Loom が
        // 見つけることを確かめるためだけにある (`scripts/ci/loom.sh`)。
        let abandoned = if cfg!(host_keep_lost_run) { Ok(ThreadFate::Servicing) } else { state.kernel.abandon_run(worker, lent) };
        let fault = match abandoned {
            Ok(_) => HostFault::ExecutorPanicked,
            Err(error) => HostFault::Kernel(error),
        };
        state.fail(fault);
        // 段階は `Failed` なので、settle は Personality を呼ばずにホストの内側の後始末だけをする。settle の
        // 失敗も settle 自身が確定するが、最初の失敗 (`fault`) は変わらないので、ここで扱うものは無い。
        let _settled = self.settle(state);
        fault
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: kome か Personality の失敗は `Kernel`、錠が壊れていれば `Poisoned`、名指しの worker が無ければ `NoWorker`、実行器が panic すれば `ExecutorPanicked` (実行は取り戻し、`Failed` に確定している)
    /// - 後: 段階が `Open` でなくなるまで、貸されたスレッドを実行して返す @test(workers_run_every_thread_to_its_end)
    /// - 変える: executor, self.inner
    /// - 失敗: 変えうる executor, self.inner — ゲストを実行した後に失敗しうる。錠の中の失敗は、錠を放す前に `Failed` に確定している @test(a_failing_worker_closes_the_host_for_the_others)
    fn work_until_closed<E: Executor<Context = C>>(&self, worker: WorkerId, executor: &mut E) -> Result<(), HostFault> {
        let mut guard = self.admit(self.lock(self.arrive()))?;
        // 直前に実行権を返していれば、返す前の最も近い期限。返したことは状態の変化なので、頼まれた
        // 仕事を処理した後に、待っている者へ知らせる。
        let mut returned: Option<Option<Instant>> = None;
        loop {
            let news = returned.is_some();
            let before = returned.take().unwrap_or_else(|| guard.kernel.next_deadline());
            let Settled { changed: settled, more } = self.settle(&mut guard)?;
            if more {
                // kome が期限を区切って返った。待っている者が区切りの間に入れるよう、知らせてから錠を譲って続ける。
                self.wake(&guard, before);
                guard = self.hand_over(guard)?;
                continue;
            }
            // 仕事が全て終わったことは settle が見つける。眠る前に確かめないと、起こす者のいない
            // 眠りに入る (最初から終わっているホスト、最後の仕事を自分で片付けた worker)。
            if guard.phase() != Phase::Open {
                self.wake(&guard, before);
                return Ok(());
            }
            let granted = guard.kernel.grant(worker);
            let permit = guard.checked(granted)?;
            // 実行中になったことも状態の変化なので、待っている者に知らせる。
            // `loom_broken` は、実行権を返したことと、頼まれた仕事を処理したことを知らせない誤りを、
            // Loom と Shuttle が行き詰まりとして見つけることを確かめるためだけにある
            // (`scripts/ci/loom.sh`、`scripts/ci/shuttle.sh`)。
            let told = if cfg!(loom_broken) { permit.is_some() } else { news || settled || permit.is_some() };
            if told {
                self.wake(&guard, before);
            }
            let Some(permit) = permit else {
                guard = self.sleep(guard)?;
                continue;
            };
            let state = &mut *guard;
            let started = start_run(&mut state.kernel, permit, &mut state.contexts);
            let mut run = state.checked(started)?;
            drop(guard);
            let lent = run.permit().run();
            let (permit, context) = run.parts();
            let stopped = match catch_unwind(AssertUnwindSafe(|| executor.run(permit, context))) {
                Ok(stopped) => stopped,
                Err(_panic) => return Err(self.give_up(worker, lent, run)),
            };
            guard = self.admit(self.lock(self.arrive()))?;
            let before = guard.kernel.next_deadline();
            let state = &mut *guard;
            let finished = finish_run(&mut state.kernel, run, stopped, &mut state.contexts);
            let ran = state.checked(finished)?;
            // `Failed` の後に戻ってきた実行は、実行権を返すだけで Personality に渡さない。
            let told = match state.live() {
                Some(mut live) => live.stopped(&ran),
                None => Ok(()),
            };
            state.checked(told)?;
            returned = Some(before);
        }
    }
}

/// Flux が kome-host-std を確かめていることを示す、わざと誤った定義 (あふれうる足し算)。`scripts/ci/flux.sh` だけが有効にする。
#[cfg(flux_host_broken)]
fn flux_broken_host(count: u32) -> u32 {
    count + 1
}

// 変異試験 (cargo-mutants) が試験のモジュールと分かるのは、`#[cfg(test)]` を単独で持つ項目だけである
// (自前レビュー 282563c §R4-1: `cfg(all(test, ..))` では試験の補助関数まで変異させていた)。
#[cfg(test)]
#[cfg(not(any(loom, shuttle)))]
mod tests;
