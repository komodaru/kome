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

mod store;
mod sync;

use std::time::Duration;

use kome::{
    Contexts, Effect, Error, Executor, Instant, Kernel, Ran, Refusal, RunGen, RunPermit, WorkerId, finish_run, start_run,
};

pub use store::{FlatStore, fault};
use sync::{Arc, AtomicU64, Condvar, Mutex, MutexGuard, Ordering, panicking};

/// ゲスト OS の側。呼ばれるのは常に錠の中で、`Kernel` を変えられるのはその間だけである。
pub trait Personality<C> {
    /// ゲストが止まった後に呼ばれる。サービス中になったスレッド ([`kome::ThreadFate::Servicing`]) は、
    /// ここで処理して [`Kernel::continue_thread`] などを呼ぶ。
    ///
    /// # 契約
    /// - 前: 錠の中で、`ran` を返した直後に呼ばれる @caller
    /// - 拒む: 実装が返す失敗。ホストはそれを返して閉じる
    /// - 後: サービス中になったスレッドを、実装が続けるか終える @test(workers_run_every_thread_to_its_end)
    /// - 変える: kernel, contexts
    /// - 失敗: 変えうる kernel, contexts — 実装の途中で失敗しうる。ホストは閉じて続けない
    fn stopped(&mut self, kernel: &mut Kernel, contexts: &mut Contexts<C>, ran: &Ran) -> Result<(), Error>;

    /// kome が外へ頼んだ仕事。実行中の worker への割り込み ([`Effect::Interrupt`]) だけは
    /// ホストが先に処理するので、ここへは来ない。
    ///
    /// # 契約
    /// - 前: 錠の中で、`Effect::Interrupt` の他の、`poll_effect` が返した順に呼ばれる @caller
    /// - 拒む: 実装が返す失敗。ホストはそれを返して閉じる
    /// - 後: 実装が `effect` を処理する @test(workers_run_every_thread_to_its_end)
    /// - 変える: kernel
    /// - 失敗: 変えうる kernel — 実装の途中で失敗しうる。ホストは閉じて続けない
    fn effect(&mut self, kernel: &mut Kernel, effect: Effect) -> Result<(), Error>;

    /// 仕事が全て終わったか。真を返すと、ホストは自分を閉じ、worker は戻る。
    /// 状態が変わるたびに錠の中で呼ばれる。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ばれる @caller
    /// - 後: 真ならホストは自分を閉じ、worker は戻る @test(the_host_closes_itself_when_the_personality_is_finished) @test(kome-host-std::host a_host_finished_from_the_start_lets_its_workers_go) @test(kome-host-std::loom a_host_finished_from_the_start_lets_its_workers_go)
    fn finished(&self) -> bool {
        false
    }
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
/// 作ってからの実時間 ([`Clock::elapsed`]) か、手で進める時刻 ([`Clock::manual`]) のどちらかである。
#[derive(Clone, Debug)]
pub struct Clock {
    source: Source,
}

#[derive(Clone, Debug)]
enum Source {
    /// この時からの経過時間。
    Elapsed(std::time::Instant),
    /// [`Hand`] が進める時刻 (ナノ秒)。
    Manual(Arc<AtomicU64>),
}

impl Clock {
    /// 今を 0 として、実時間で進む時計。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 0 から実時間で進む時計 @test(an_idle_worker_wakes_for_the_next_deadline)
    #[must_use]
    pub fn elapsed() -> Clock {
        Clock { source: Source::Elapsed(std::time::Instant::now()) }
    }

    /// `start` から、返した [`Hand`] で進めたときだけ進む時計。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 今の時刻が `start` の時計と、それを進める針 @test(a_deadline_at_the_current_time_fires_once_without_the_clock_moving)
    #[must_use]
    pub fn manual(start: Instant) -> (Clock, Hand) {
        let nanos = Arc::new(AtomicU64::new(start.nanos()));
        (Clock { source: Source::Manual(Arc::clone(&nanos)) }, Hand { nanos })
    }

    /// 今の時刻。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 前に返した時刻より前ではない @test(an_idle_worker_wakes_for_the_next_deadline) @test(any_schedule_of_the_storm_runs_every_thread_to_its_end)
    #[must_use]
    pub fn now(&self) -> Instant {
        match &self.source {
            Source::Elapsed(origin) => Instant::from_nanos(u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX)),
            Source::Manual(nanos) => Instant::from_nanos(nanos.load(Ordering::SeqCst)),
        }
    }
}

/// [`Clock::manual`] の時計を進める針。
#[derive(Debug)]
pub struct Hand {
    nanos: Arc<AtomicU64>,
}

impl Hand {
    /// 時計を `to` まで進める。時計が既に `to` より先なら、何もしない (戻さない)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 時計の時刻が、前の時刻と `to` の遅くない方になる @test(any_schedule_of_the_storm_runs_every_thread_to_its_end)
    /// - 変える: self.nanos
    pub fn advance_to(&self, to: Instant) {
        self.nanos.fetch_max(to.nanos(), Ordering::SeqCst);
    }
}

/// 錠の中にあるもの。
#[derive(Debug)]
pub struct State<C, P> {
    /// kome の状態。
    pub kernel: Kernel,
    /// 実行していないスレッドの文脈。
    pub contexts: Contexts<C>,
    /// ゲスト OS の側。
    pub personality: P,
    closed: bool,
    /// 貸せるスレッドを待って眠っている worker の数。
    idle: u32,
    /// [`Host::wait_until`] で待っている者の数。
    watchers: u32,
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

struct Inner<C, P> {
    state: Mutex<State<C, P>>,
    /// 眠っている worker を起こす。
    work: Condvar,
    /// [`Host::wait_until`] で待っている者を起こす。
    watch: Condvar,
    interrupts: Vec<InterruptSlot>,
    clock: Clock,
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
        if let Ok(mut guard) = self.host.inner.state.lock() {
            guard.closed = true;
        }
        self.host.wake_everyone();
    }
}

impl<C, P: Personality<C>> Host<C, P> {
    /// `workers` 個の worker を持つホストを作る。時刻は `clock` から読む。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 閉じていない、`workers` 個の割り込みの置き場を持つホスト @test(workers_run_every_thread_to_its_end)
    pub fn new(
        kernel: Kernel,
        personality: P,
        workers: u32,
        clock: Clock,
    ) -> Host<C, P> {
        let contexts = Contexts::new(&kernel);
        let state = State { kernel, contexts, personality, closed: false, idle: 0, watchers: 0 };
        let interrupts = (0..workers).map(|_| InterruptSlot::new()).collect();
        Host { inner: Arc::new(Inner { state: Mutex::new(state), work: Condvar::new(), watch: Condvar::new(), interrupts, clock }) }
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: 錠を持ったスレッドがパニックしていれば `Poisoned`
    /// - 後: 錠を取った状態
    /// - 変える: self.inner
    /// - 失敗: 何も変えない
    fn lock(&self) -> Result<Guard<'_, C, P>, HostFault> {
        self.inner.state.lock().map_err(|_| HostFault::Poisoned)
    }

    /// worker への割り込みの求めを見る口。実行器に持たせる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `worker` がこのホストに無ければ `NoWorker` @test(an_interrupt_reaches_the_running_worker_without_the_lock)
    /// - 後: `worker` の割り込みの求めを見る口 @test(an_interrupt_reaches_the_running_worker_without_the_lock)
    pub fn interrupt(&self, worker: WorkerId) -> Result<Interrupt, HostFault> {
        Ok(self.slot(worker)?.watch())
    }

    /// `worker` の割り込みの置き場。ホストの入口 ([`Host::work`]・[`Host::interrupt`]) と、
    /// 割り込みを届ける処理は、worker の番号をここだけで確かめる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `worker` がこのホストの worker の数以上なら `NoWorker` @test(every_entry_refuses_a_worker_the_host_does_not_have)
    /// - 後: `worker` の置き場 @test(an_interrupt_reaches_the_running_worker_without_the_lock)
    fn slot(&self, worker: WorkerId) -> Result<&InterruptSlot, HostFault> {
        usize::try_from(worker.get()).ok().and_then(|at| self.inner.interrupts.get(at)).ok_or(HostFault::NoWorker)
    }

    /// 時刻を進め、kome が外へ頼んだ仕事を全て処理する。錠の中で、状態を変えた後に必ず呼ぶ。
    /// 期限が来たか、頼まれた仕事があったかを返す (あれば、待っている者を起こす)。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ぶ @caller
    /// - 拒む: kome か Personality の失敗は `Kernel`。名指しの worker が無ければ `NoWorker`
    /// - 後: kome の時刻が時計に追いつき、今の時刻までの期限も頼まれた仕事も (仕事の処理が足した期限と仕事も含めて) 残っておらず、Personality が終わったならホストは閉じる。期限が来たか仕事があったか閉じたとき真 @test(a_deadline_at_the_current_time_fires_once_without_the_clock_moving) @test(a_deadline_set_by_an_effect_at_the_current_time_fires_before_the_host_returns) @test(a_thread_ended_while_not_running_leaves_no_context_behind)
    /// - 変える: state.kernel, state.contexts, state.personality, state.closed
    /// - 失敗: 変えうる state.kernel, state.contexts, state.personality — 仕事を途中まで処理した後に失敗しうる。呼んだ worker はホストを閉じる @test(a_failing_worker_closes_the_host_for_the_others)
    fn settle(&self, state: &mut State<C, P>) -> Result<bool, HostFault> {
        let now = self.inner.clock.now();
        let mut changed = false;
        // Personality の effect も Kernel を変える (今の時刻の期限を設定しうる) ので、期限の処理と
        // 頼まれた仕事の処理を、同じ時刻でどちらにも残りが無くなるまで繰り返す。仕事を一つも処理
        // しなかった周では、期限を処理した後に誰も Kernel を変えていないので、ここで終わる。
        loop {
            changed |= self.fire_due(state, now)?;
            if !self.drain_effects(state)? {
                break;
            }
            changed = true;
        }
        if !state.closed && state.personality.finished() {
            state.closed = true;
            changed = true;
        }
        Ok(changed)
    }

    /// 時刻を `now` まで進め、その時刻までの期限を全て処理する。期限が来たとき真。
    ///
    /// 時刻が進まなくても、今の時刻までの期限 (今設定された期限、区切って残った期限) は処理する。
    /// 区切って返った続きは、advance が more を偽で返すまで同じ時刻で呼んで処理し終える。
    /// 時計が kome の時刻より遅れているときは、追いつくまで進めない。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ぶ @caller
    /// - 拒む: kome の失敗は `Kernel`
    /// - 後: kome の時刻が `now` 以上で、`now` までの期限が残っていない (時計が遅れていれば何もしない)。期限が来たとき真 @test(a_deadline_at_the_current_time_fires_once_without_the_clock_moving)
    /// - 変える: state.kernel
    /// - 失敗: 変えうる state.kernel — 区切った途中で失敗しうる。呼んだ worker はホストを閉じる
    fn fire_due(&self, state: &mut State<C, P>, now: Instant) -> Result<bool, HostFault> {
        let mut fired = false;
        if now >= state.kernel.now() {
            loop {
                let advanced = state.kernel.advance(now)?;
                fired |= advanced.fired() != 0;
                if !advanced.more() {
                    break;
                }
            }
        }
        Ok(fired)
    }

    /// kome が外へ頼んだ仕事を、残りが無くなるまで処理する。一つでも処理したとき真。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ぶ @caller
    /// - 拒む: kome か Personality の失敗は `Kernel`。名指しの worker が無ければ `NoWorker`
    /// - 後: 頼まれた仕事が残っていない。割り込みは名指しの worker の置き場へ、他は Personality へ渡した。一つでも処理したとき真 @test(a_deadline_set_by_an_effect_at_the_current_time_fires_before_the_host_returns) @test(a_thread_ended_while_not_running_leaves_no_context_behind)
    /// - 変える: state.kernel, state.contexts, state.personality
    /// - 失敗: 変えうる state.kernel, state.contexts, state.personality — 仕事を途中まで処理した後に失敗しうる。呼んだ worker はホストを閉じる
    fn drain_effects(&self, state: &mut State<C, P>) -> Result<bool, HostFault> {
        let mut drained = false;
        while let Some(effect) = state.kernel.poll_effect() {
            drained = true;
            if let Effect::Interrupt { worker, run, .. } = effect {
                self.slot(worker)?.ask(run);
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
            state.personality.effect(&mut state.kernel, effect)?;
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
        let reason = state.closed || state.kernel.ready_count() != 0 || state.kernel.next_deadline() != before;
        if state.idle != 0 && reason {
            self.inner.work.notify_all();
        }
    }

    /// 錠の中で状態を使う。終わったら、頼まれた仕事を処理し、待っている全員を起こす。
    ///
    /// プロセスやスレッドを作る、I/O の完了を伝える、といった外からの操作は全てここを通る。
    /// 頼まれた仕事の処理が失敗したら、worker が失敗したときと同じくホストを閉じる
    /// ([`Personality`] の契約: ホストは失敗を返して閉じる)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 錠が壊れていれば `Poisoned`。後の処理の失敗は `Kernel` か `NoWorker` で、ホストは閉じる @test(a_failing_worker_closes_the_host_for_the_others) @test(a_failing_callback_closes_the_host_through_every_entry)
    /// - 後: `act` を錠の中で一度だけ呼び、頼まれた仕事を処理し、起きる理由のある者を起こし、`act` の結果を返す @test(workers_run_every_thread_to_its_end) @test(an_idle_worker_is_woken_for_new_work)
    /// - 順序: `act` の変化は、戻る前に待っている全員から見える。`act` か頼まれた仕事の処理が panic で巻き戻すときも、既に眠っていた worker と待っている者を起こす (錠は壊れ、それぞれ `Poisoned` で戻る) @test(one_worker_and_the_waiter_never_miss_each_other) @test(a_panic_wakes_those_already_asleep_in_every_entry)
    /// - 変える: self.inner
    /// - 失敗: 変えうる self.inner — `act` の変化と途中まで処理した仕事は残り、ホストは閉じる。錠が壊れていれば何も変えない @test(a_failing_callback_closes_the_host_through_every_entry)
    pub fn with<R>(&self, act: impl FnOnce(&mut State<C, P>) -> R) -> Result<R, HostFault> {
        let _waker = WakeOnUnwind { host: self };
        let mut guard = self.lock()?;
        let before = guard.kernel.next_deadline();
        let result = act(&mut guard);
        let settled = self.settle(&mut guard);
        if settled.is_err() {
            // 閉じたので、眠っている worker と待っている者は wake が起こす。
            guard.closed = true;
        }
        self.wake(&guard, before);
        drop(guard);
        settled.map(|_| result)
    }

    /// `done` が真を返すまで待つ。`done` は錠の中で、状態が変わるたびに呼ばれる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 錠が壊れていれば `Poisoned`
    /// - 後: `done` が真になったか、ホストが閉じた @test(workers_run_every_thread_to_its_end) @test(the_host_closes_itself_when_the_personality_is_finished)
    /// - 順序: 状態が変わるたびに起こされ、変化を取りこぼさない。`done` が panic で巻き戻すときも、ほかに待っている者と眠っている worker を起こす @test(one_worker_and_the_waiter_never_miss_each_other) @test(a_panic_wakes_those_already_asleep_in_every_entry)
    /// - 変える: self.inner
    /// - 失敗: 変えうる self.inner — 待っている間に錠が壊れたら、待っている者の数は戻らない (壊れた錠の中身は誰も使わない) @test(a_poisoned_host_refuses_every_entry)
    pub fn wait_until(&self, mut done: impl FnMut(&State<C, P>) -> bool) -> Result<(), HostFault> {
        let _waker = WakeOnUnwind { host: self };
        let mut guard = self.lock()?;
        while !done(&guard) && !guard.closed {
            guard.watchers = guard.watchers.saturating_add(1);
            guard = self.inner.watch.wait(guard).map_err(|_| HostFault::Poisoned)?;
            guard.watchers = guard.watchers.saturating_sub(1);
        }
        Ok(())
    }

    /// 全ての worker に終わるよう伝える。実行中のゲストは、止まったところで終わる。
    ///
    /// 錠が壊れていても、待っている全員を起こしてから `Poisoned` を返す (起こされた者は壊れた錠を
    /// 見て `Poisoned` で戻る)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 錠が壊れていれば、状態を変えずに待っている全員を起こして `Poisoned` @test(a_poisoned_host_refuses_every_entry) @test(closing_a_poisoned_host_still_wakes_those_already_asleep)
    /// - 後: ホストが閉じ、待っている全員が起こされる @test(workers_run_every_thread_to_its_end)
    /// - 順序: 実行中の worker は、ゲストが止まったところで戻る @test(workers_run_every_thread_to_its_end)
    /// - 変える: self.inner
    /// - 失敗: 何も変えない @test(a_poisoned_host_refuses_every_entry)
    pub fn close(&self) -> Result<(), HostFault> {
        let closed = match self.lock() {
            Ok(mut guard) => {
                guard.closed = true;
                Ok(())
            }
            Err(fault) => Err(fault),
        };
        self.wake_everyone();
        closed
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
    /// - 後: 起こされるか最も近い期限が来た後の、錠を取った状態。眠っている数は元に戻る @test(an_idle_worker_wakes_for_the_next_deadline) @test(a_deadline_set_by_a_returning_worker_wakes_a_sleeping_one)
    /// - 変える: guard
    /// - 失敗: 変えうる guard — 眠っている間に錠が壊れたら、眠っている数は戻らない (壊れた錠の中身は誰も使わない)
    fn sleep<'a>(&self, mut guard: Guard<'a, C, P>) -> Result<Guard<'a, C, P>, HostFault> {
        guard.idle = guard.idle.saturating_add(1);
        let woken = match guard.kernel.next_deadline() {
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
    /// 失敗で戻るときは、ほかの worker も終わるようにホストを閉じる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `worker` がこのホストの worker の数以上なら、何も変えずに `NoWorker` @test(every_entry_refuses_a_worker_the_host_does_not_have)。kome か Personality の失敗は `Kernel`、錠が壊れていれば `Poisoned`、割り込みの名指しの worker が無ければ `NoWorker` @test(a_failing_worker_closes_the_host_for_the_others)
    /// - 後: ホストが閉じるまで、貸されたスレッドを `executor` で実行して返す @test(workers_run_every_thread_to_its_end) @test(any_schedule_of_the_storm_runs_every_thread_to_its_end)
    /// - 変える: executor, self.inner
    /// - 失敗: 変えうる executor, self.inner — ゲストを実行した後に失敗しうる。ホストを閉じ、他の worker も戻る @test(a_failing_worker_closes_the_host_for_the_others)
    /// - 順序: 取りこぼした通知や二重の実行は起こらない。実行器か Personality が panic で巻き戻すときも、ホストを閉じ、眠っている worker と待っている者を起こす @test(two_workers_share_one_thread) @test(two_workers_run_two_threads_to_their_ends) @test(a_panic_wakes_those_already_asleep_in_every_entry)
    pub fn work<E: Executor<Context = C>>(&self, worker: WorkerId, executor: &mut E) -> Result<(), HostFault> {
        let _waker = WakeOnUnwind { host: self };
        // 番号の誤りはホストの状態と関係が無いので、閉じずに拒む。
        self.slot(worker)?;
        let result = self.work_until_closed(worker, executor);
        if result.is_err() {
            // 錠が壊れていても、待っている全員を起こす。
            if let Ok(mut guard) = self.inner.state.lock() {
                guard.closed = true;
            }
            self.wake_everyone();
        }
        result
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: kome か Personality の失敗は `Kernel`、錠が壊れていれば `Poisoned`、名指しの worker が無ければ `NoWorker`
    /// - 後: ホストが閉じるまで、貸されたスレッドを実行して返す @test(workers_run_every_thread_to_its_end)
    /// - 変える: executor, self.inner
    /// - 失敗: 変えうる executor, self.inner — ゲストを実行した後に失敗しうる @test(a_failing_worker_closes_the_host_for_the_others)
    fn work_until_closed<E: Executor<Context = C>>(&self, worker: WorkerId, executor: &mut E) -> Result<(), HostFault> {
        let mut guard = self.lock()?;
        // 直前に実行権を返していれば、返す前の最も近い期限。返したことは状態の変化なので、頼まれた
        // 仕事を処理した後に、待っている者へ知らせる。
        let mut returned: Option<Option<Instant>> = None;
        loop {
            let news = returned.is_some();
            let before = returned.take().unwrap_or_else(|| guard.kernel.next_deadline());
            let settled = self.settle(&mut guard)?;
            // 仕事が全て終わったことは settle が見つける。眠る前に確かめないと、起こす者のいない
            // 眠りに入る (最初から終わっているホスト、最後の仕事を自分で片付けた worker)。
            if guard.closed {
                self.wake(&guard, before);
                return Ok(());
            }
            let permit = guard.kernel.grant(worker)?;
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
            let mut run = start_run(&mut state.kernel, permit, &mut state.contexts)?;
            drop(guard);
            let (permit, context) = run.parts();
            let stopped = executor.run(permit, context);
            guard = self.lock()?;
            let before = guard.kernel.next_deadline();
            let state = &mut *guard;
            let ran = finish_run(&mut state.kernel, run, stopped, &mut state.contexts)?;
            state.personality.stopped(&mut state.kernel, &mut state.contexts, &ran)?;
            returned = Some(before);
        }
    }
}

/// Flux が kome-host-std を確かめていることを示す、わざと誤った定義 (あふれうる足し算)。`scripts/ci/flux.sh` だけが有効にする。
#[cfg(flux_host_broken)]
fn flux_broken_host(count: u32) -> u32 {
    count + 1
}

#[cfg(all(test, not(any(loom, shuttle))))]
mod tests;
