//! 錠の中身に触れる試験。公開の入口では作れない状態 (誰も起こさずに壊れた錠) を作り、
//! 公開の入口からは見えない順序 (worker が眠ったこと) を錠の中で確かめる。

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use kome::{
    AddrWidth, Contexts, Effect, Error, Executor, ExitCode, InstanceId, Instant, Kernel, Limits, PageSize, Ran, Refusal,
    RunPermit, Start, Stop, Stopped, ThreadId, ThreadPhase, WorkerId,
};

use crate::{Clock, Host, HostFault, Interrupt, Personality, Phase};

/// 錠が誰も起こさずに壊れていても、閉じると既に眠っていた者が起きて `Poisoned` で戻る
/// (e7323e7 レビュー §3: close は錠を取れなくても起こす)。
#[test]
fn closing_a_poisoned_host_still_wakes_those_already_asleep() {
    struct Quiet;
    impl Personality<()> for Quiet {
        fn stopped(&mut self, _kernel: &mut Kernel, _contexts: &mut Contexts<()>, _ran: &Ran) -> Result<(), Error> {
            Ok(())
        }
        fn effect(&mut self, _kernel: &mut Kernel, _effect: Effect) -> Result<(), Error> {
            Ok(())
        }
    }
    let (kernel, keeper) = Kernel::new(InstanceId::new(1), Limits::DEFAULT).unwrap();
    let host = Host::new(kernel, keeper, Quiet, Clock::elapsed());
    let (asleep, entered) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let waiter = host.clone();
    let waiting = thread::spawn(move || {
        let returned = waiter.wait_until(|_| {
            let _ = asleep.send(());
            false
        });
        let _ = finished.send(returned);
    });
    entered.recv().unwrap();
    // 起こす仕組みを通らずに錠を壊す。
    let poisoner = host.clone();
    let panicked = thread::spawn(move || {
        let _held = poisoner.inner.state.lock();
        panic!("錠を持ったまま、誰も起こさずに panic する");
    })
    .join();
    assert!(panicked.is_err());
    assert_eq!(result.recv_timeout(Duration::from_millis(200)), Err(mpsc::RecvTimeoutError::Timeout), "壊しただけでは誰も起きない");
    assert_eq!(host.close(), Err(HostFault::Poisoned));
    assert_eq!(result.recv_timeout(Duration::from_secs(20)), Ok(Err(HostFault::Poisoned)), "閉じても眠っていた者が起きない");
    waiting.join().unwrap();
}

/// 決めた回の呼び出しで失敗し、失敗した後に呼ばれたら記録する Personality。
#[derive(Debug, Default)]
struct FailOnce {
    /// 何回目の `effect` で失敗するか (1 から)。0 なら `effect` では失敗しない。
    fail_effect: u32,
    /// 何回目の `stopped` で失敗するか (1 から)。0 なら `stopped` では失敗しない。
    fail_stopped: u32,
    effects: u32,
    stopped: u32,
    failed: bool,
    /// 失敗した後に呼ばれた呼び口。
    after: Vec<&'static str>,
    /// 渡された頼まれた仕事 (出た順)。
    seen: Vec<Effect>,
}

/// 失敗するときの理由 (試験が見分けられる値)。
const REFUSED: Error = Error::Refused(Refusal::NoContext);

impl Personality<u32> for FailOnce {
    fn stopped(&mut self, _kernel: &mut Kernel, _contexts: &mut Contexts<u32>, _ran: &Ran) -> Result<(), Error> {
        if self.failed {
            self.after.push("stopped");
        }
        self.stopped = self.stopped.saturating_add(1);
        if self.stopped == self.fail_stopped {
            self.failed = true;
            return Err(REFUSED);
        }
        Ok(())
    }

    fn effect(&mut self, _kernel: &mut Kernel, effect: Effect) -> Result<(), Error> {
        if self.failed {
            self.after.push("effect");
        }
        self.seen.push(effect);
        self.effects = self.effects.saturating_add(1);
        if self.effects == self.fail_effect {
            self.failed = true;
            return Err(REFUSED);
        }
        Ok(())
    }

    fn finished(&self) -> bool {
        false
    }
}

/// worker が一つ、一つのプロセスに `threads` 本のスレッド (文脈は 0) を持つホスト。
fn failing_host(threads: usize, personality: FailOnce, clock: Clock) -> Result<(Host<u32, FailOnce>, Vec<ThreadId>), String> {
    let text = |error: Error| format!("{error:?}");
    let (mut kernel, keeper) = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(1)).map_err(text)?;
    let page = PageSize::new(4096).ok_or("頁の大きさ")?;
    let (process, _) = kernel.create_process(AddrWidth::Bits32, page).map_err(text)?;
    let made = (0..threads).map(|_| kernel.create_thread(process, Start::Ready).map(|(thread, _)| thread)).collect::<Result<Vec<_>, _>>().map_err(text)?;
    let host = Host::new(kernel, keeper, personality, clock);
    host.with(|state| made.iter().try_for_each(|thread| state.contexts.insert(&state.kernel, *thread, 0).map(|_| ()))).map_err(|fault| format!("{fault:?}"))?.map_err(text)?;
    Ok((host, made))
}

/// 錠の中で、眠っている worker の数が `idle` になるまで待つ (時間で順序を推し量らない)。
fn until_idle(host: &Host<u32, FailOnce>, idle: u32) -> Result<(), String> {
    loop {
        if host.inner.state.lock().map_err(|_| "錠が壊れた")?.peek().idle == idle {
            return Ok(());
        }
        thread::yield_now();
    }
}

/// Personality が通常の失敗 (`Err`) を返したら、ホストは同じ錠の中で `Failed` に確定し、その
/// Personality を二度と呼ばない (レビュー d39ef85 §1.1)。処理待ちの頼まれた仕事が二つあって最初の
/// 一つで失敗しても、既に眠っていた worker が起きたとき、`with` が後で呼ばれたとき、どちらでも
/// 残りの仕事を Personality に渡さず、出た順に `unhandled` に残す。時計も進めない。
#[test]
fn a_failed_personality_is_never_called_again() {
    let (host, made) = failing_host(3, FailOnce { fail_effect: 1, ..FailOnce::default() }, Clock::manual(Instant::from_nanos(0))).unwrap();
    host.with(|state| {
        for thread in &made {
            state.kernel.suspend_thread(*thread).unwrap();
        }
        assert_eq!((state.phase(), state.unhandled().len()), (Phase::Open, 0));
    })
    .unwrap();
    thread::scope(|scope| {
        let worker = {
            let host = host.clone();
            scope.spawn(move || host.work(WorkerId::new(0), &mut Count))
        };
        // 貸せるスレッドが無いので worker は眠る。眠ったことを錠の中で確かめてから失敗させる。
        until_idle(&host, 1).unwrap();
        assert_eq!(end_two(&host, &made), Err(HostFault::Kernel(REFUSED)));
        // 眠っていた worker は起きて、残りの仕事を Personality に渡さずに戻る。
        assert_eq!(worker.join().unwrap(), Ok(()));
    });
    // 時計を進めても、kome の時刻は進めず、Personality を呼ばない。監査は通る。
    host.advance_clock(Instant::from_nanos(1_000)).unwrap();
    host.with(|state| {
        state.kernel.audit().unwrap();
        assert_eq!(state.phase(), Phase::Failed(HostFault::Kernel(REFUSED)));
        assert_eq!((state.personality().effects, state.personality().stopped, state.personality().after.len()), (1, 0, 0));
        assert_eq!(state.kernel.now(), Instant::from_nanos(0), "失敗した後に時計を進めた");
        // 終了した二本の文脈は捨てた。生きている一本の文脈は残る。
        assert_eq!((state.contexts.len(), state.contexts.remove(made[2])), (1, Ok(Some(0))));
        state.contexts.insert(&state.kernel, made[2], 0).unwrap();
        assert_eq!(state.personality().seen.len(), 1);
    })
    .unwrap();
    // 渡したのは失敗した一つだけで、残り (二本の終了を含む) は出た順に残る。
    let left = host.take_unhandled().unwrap();
    assert_eq!(exited(&left), vec![made[0], made[1]], "{left:?}");
    assert!(host.with(|state| state.unhandled().is_empty()).unwrap());
    // 失敗した後に出た仕事も Personality には渡さない。
    host.with(|state| state.kernel.terminate_thread(made[2], ExitCode::new(3)).unwrap()).unwrap();
    let left = host.take_unhandled().unwrap();
    assert!(left.iter().any(|effect| matches!(effect, Effect::ThreadExited { thread, .. } if *thread == made[2])), "{left:?}");
    assert!(left.iter().any(|effect| matches!(effect, Effect::ProcessExited { .. })), "{left:?}");
    host.with(|state| {
        assert_eq!((state.personality().effects, state.personality().after.len(), state.contexts.len()), (1, 0, 0));
        state.kernel.audit().unwrap();
    })
    .unwrap();
}

/// 最初の二本を終わらせる。その通知を渡された Personality が失敗する (`FailOnce { fail_effect: 1, .. }`) なら、
/// ホストの失敗が返る。
fn end_two(host: &Host<u32, FailOnce>, made: &[ThreadId]) -> Result<Result<(), Error>, HostFault> {
    host.with(|state| made.iter().zip([1, 2]).try_for_each(|(thread, code)| state.kernel.terminate_thread(*thread, ExitCode::new(code)).map(drop)))
}

/// 仕事の列の中で終わったスレッドを、出た順に並べる。
fn exited(effects: &[Effect]) -> Vec<ThreadId> {
    effects.iter().filter_map(|effect| if let Effect::ThreadExited { thread, .. } = effect { Some(*thread) } else { None }).collect()
}

/// 失敗の直後の一度の取り出しで、処理待ちだった仕事が全て出る (レビュー 40582d5 §5)。`with` の中で取り出すと
/// `with` の後の処理より前になり、失敗の直後は空だった。`Host::take_unhandled` は同じ錠の中で先に処理する。
/// Personality は呼び直さず、時計も進めない。失敗していないホストでは空を返す。
#[test]
fn a_failed_host_hands_back_pending_effects_in_one_call() {
    let (host, made) = failing_host(2, FailOnce { fail_effect: 1, ..FailOnce::default() }, Clock::manual(Instant::from_nanos(0))).unwrap();
    assert_eq!(end_two(&host, &made), Err(HostFault::Kernel(REFUSED)));
    let left = host.take_unhandled().unwrap();
    assert_eq!(exited(&left), vec![made[0], made[1]], "{left:?}");
    assert!(left.iter().any(|effect| matches!(effect, Effect::ProcessExited { .. })), "{left:?}");
    assert_eq!(host.take_unhandled(), Ok(Vec::new()), "二度目は空");
    host.with(|state| {
        assert_eq!((state.personality().effects, state.kernel.now()), (1, Instant::from_nanos(0)));
        assert!(state.unhandled().is_empty());
        state.kernel.audit().unwrap();
    })
    .unwrap();
    let (open, _) = failing_host(0, FailOnce::default(), Clock::manual(Instant::from_nanos(0))).unwrap();
    assert_eq!(open.take_unhandled(), Ok(Vec::new()));
    assert_eq!(open.with(|state| state.phase()), Ok(Phase::Open));
}

/// 失敗した後に起きた失敗も、`close` も、最初の失敗を消さない。
#[test]
fn a_failed_host_keeps_its_first_failure() {
    let (host, made) = failing_host(1, FailOnce { fail_effect: 1, ..FailOnce::default() }, Clock::elapsed()).unwrap();
    let failed = host.with(|state| state.kernel.terminate_thread(made[0], ExitCode::new(1)).unwrap());
    assert_eq!(failed, Err(HostFault::Kernel(REFUSED)));
    // 後の失敗 (錠の中で次に見つかったもの) は、返すが段階を上書きしない。
    assert_eq!(host.inner.state.lock().unwrap().fail(HostFault::NoWorker), HostFault::NoWorker);
    host.close().unwrap();
    assert_eq!(host.with(|state| state.phase()), Ok(Phase::Failed(HostFault::Kernel(REFUSED))));
    // 開いているホストの close は Closing にする。
    let (open, _) = failing_host(0, FailOnce::default(), Clock::elapsed()).unwrap();
    open.close().unwrap();
    assert_eq!(open.with(|state| state.phase()), Ok(Phase::Closing));
}

/// 文脈を一つ進めて譲る実行器。
struct Count;

impl Executor for Count {
    type Context = u32;

    fn run(&mut self, permit: &RunPermit, context: &mut u32) -> Stopped {
        *context = context.saturating_add(1);
        Stopped::new(Stop::Yielded, permit.budget())
    }
}

/// 実行に入ったことを知らせ、中断を求められるまで実行し続ける実行器。
struct Held {
    interrupt: Interrupt,
    entered: mpsc::Sender<()>,
}

impl Executor for Held {
    type Context = u32;

    fn run(&mut self, permit: &RunPermit, context: &mut u32) -> Stopped {
        *context = context.saturating_add(1);
        let _ = self.entered.send(());
        while !self.interrupt.requested(permit) {
            thread::yield_now();
        }
        Stopped::new(Stop::Interrupted, permit.budget())
    }
}

/// 失敗する前から実行中だった worker が戻ると、ホストは文脈を戻して実行権を返すが、Personality の
/// `stopped` は呼ばない。失敗した後も、外から求めた中断は実行中の worker に届き、終了したスレッドの
/// 文脈は捨てる (ホストの内側の後始末だけは続ける)。
#[test]
fn a_failed_host_still_returns_permits_drops_contexts_and_delivers_interrupts() {
    let (host, made) = failing_host(2, FailOnce { fail_effect: 1, ..FailOnce::default() }, Clock::elapsed()).unwrap();
    let (runner, doomed) = (made[0], made[1]);
    host.with(|state| state.kernel.suspend_thread(doomed).map(|_| ())).unwrap().unwrap();
    let (entered, inside) = mpsc::channel();
    let mut held = Held { interrupt: host.interrupt(WorkerId::new(0)).unwrap(), entered };
    thread::scope(|scope| {
        let worker = {
            let host = host.clone();
            scope.spawn(move || host.work(WorkerId::new(0), &mut held))
        };
        inside.recv().unwrap();
        // 実行中の間に、Personality を失敗させる。
        let failed = host.with(|state| state.kernel.terminate_thread(doomed, ExitCode::new(5)).unwrap());
        assert_eq!(failed, Err(HostFault::Kernel(REFUSED)));
        // 失敗した後でも、中断の求めは実行中の worker に届く。
        host.with(|state| state.kernel.preempt_thread(runner)).unwrap().unwrap();
        assert_eq!(worker.join().unwrap(), Ok(()));
    });
    host.with(|state| {
        state.kernel.audit().unwrap();
        assert_eq!((state.kernel.running_count(), state.kernel.thread_phase(runner)), (0, Ok(ThreadPhase::Ready)));
        assert_eq!((state.personality().effects, state.personality().stopped, state.personality().after.len()), (1, 0, 0));
        // 実行した文脈は戻り、終了したスレッドの文脈は捨てた。割り込みは unhandled に残さない。
        assert_eq!((state.contexts.len(), state.contexts.remove(runner)), (1, Ok(Some(1))));
        assert!(state.unhandled().iter().all(|effect| !matches!(effect, Effect::Interrupt { .. })), "{:?}", state.unhandled());
    })
    .unwrap();
}

/// worker の `stopped` が失敗したら、同じ錠の中で `Failed` に確定し、ほかの worker が戻した実行も
/// Personality に渡さない (worker 二つ。Loom が全ての進み方で確かめる筋書きの実スレッド版)。
#[test]
fn a_failing_stopped_is_final_for_every_worker() {
    for _ in 0..50 {
        let (mut kernel, keeper) = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(2)).unwrap();
        let (process, _) = kernel.create_process(AddrWidth::Bits32, PageSize::new(4096).unwrap()).unwrap();
        let made: Vec<ThreadId> = (0..4).map(|_| kernel.create_thread(process, Start::Ready).unwrap().0).collect();
        let host = Host::new(kernel, keeper, FailOnce { fail_stopped: 2, ..FailOnce::default() }, Clock::elapsed());
        host.with(|state| made.iter().for_each(|thread| { state.contexts.insert(&state.kernel, *thread, 0).unwrap(); })).unwrap();
        let results: Vec<_> = thread::scope(|scope| {
            let running: Vec<_> = [0, 1]
                .into_iter()
                .map(|worker| {
                    let host = host.clone();
                    scope.spawn(move || host.work(WorkerId::new(worker), &mut Count))
                })
                .collect();
            running.into_iter().map(|worker| worker.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|result| **result == Err(HostFault::Kernel(REFUSED))).count(), 1, "{results:?}");
        host.with(|state| {
            state.kernel.audit().unwrap();
            assert_eq!((state.phase(), state.kernel.running_count()), (Phase::Failed(HostFault::Kernel(REFUSED)), 0));
            assert_eq!((state.personality().stopped, state.personality().after.len()), (2, 0), "{:?}", state.personality().after);
        })
        .unwrap();
    }
}

/// 目安 1 の kome に、時計の時刻 (10) より前の別々の時刻へ一度きりのタイマを三つ設定したホスト。二つ目の値はタイマを作ったプロセス、三つ目は通知先の資源。
fn three_due_timers() -> Result<(Host<u32, FailOnce>, kome::ProcessId, kome::ObjectId), String> {
    let text = |error: Error| format!("{error:?}");
    let limits = Limits::DEFAULT.with_workers(1).with_advance_batch(core::num::NonZeroU32::MIN);
    let (mut kernel, keeper) = Kernel::new(InstanceId::new(1), limits).map_err(text)?;
    let page = PageSize::new(4096).ok_or("頁の大きさ")?;
    let (process, _) = kernel.create_process(AddrWidth::Bits32, page).map_err(text)?;
    let object = kernel.create_object(process, kome::SignalSpec::new(kome::SignalMode::Keep, 8)).map_err(text)?;
    for at in 1..=3 {
        let timer = kernel.create_timer(process, object).map_err(text)?;
        kernel.arm_timer(timer, Instant::from_nanos(at), None).map_err(text)?;
    }
    Ok((Host::new(kernel, keeper, FailOnce::default(), Clock::manual(Instant::from_nanos(10))), process, object))
}

/// 別々の時刻の期限なら、一度の settle は kome が区切った所までを処理し、残っていれば `more` を真で返す
/// (レビュー 3d324ba §4)。残りは次の settle が続きから処理する。目安を超える場合は
/// `one_settle_fires_every_deadline_of_one_instant_past_the_batch` と
/// `effects_that_set_deadlines_keep_one_settle_going_past_the_batch` が示す。
#[test]
fn one_settle_fires_at_most_one_batch_of_deadlines() {
    let (host, process, object) = three_due_timers().unwrap();
    let mut guard = host.inner.state.lock().unwrap();
    for (count, more) in [(1, true), (2, true), (3, false)] {
        let settled = host.settle(&mut guard).unwrap();
        assert_eq!((settled.changed, settled.more), (true, more));
        assert_eq!(guard.peek().kernel.signal_count(process, object), Ok(count));
    }
    assert_eq!((guard.peek().kernel.now(), guard.peek().kernel.next_deadline()), (Instant::from_nanos(10), None));
}

/// 目安 1、worker 一つの kome と、そのプロセス一つ。
fn batch_of_one() -> (Kernel, kome::Timekeeper, kome::ProcessId) {
    let limits = Limits::DEFAULT.with_workers(1).with_advance_batch(core::num::NonZeroU32::MIN);
    let (mut kernel, keeper) = Kernel::new(InstanceId::new(1), limits).unwrap();
    let (process, _) = kernel.create_process(AddrWidth::Bits32, PageSize::new(4096).unwrap()).unwrap();
    (kernel, keeper, process)
}

/// 同じ時刻に並ぶ期限は、kome が分けずに処理するので、目安 1 でも一度の settle で全て処理する (目安は処理量の
/// 上限ではない。Host::settle の説明。レビュー 3c0c986 §1)。
#[test]
fn one_settle_fires_every_deadline_of_one_instant_past_the_batch() {
    const TIMERS: u64 = 256;
    let (mut kernel, keeper, process) = batch_of_one();
    let object = kernel.create_object(process, kome::SignalSpec::new(kome::SignalMode::Keep, TIMERS)).unwrap();
    for _ in 0..TIMERS {
        let timer = kernel.create_timer(process, object).unwrap();
        kernel.arm_timer(timer, Instant::from_nanos(5), None).unwrap();
    }
    let host = Host::new(kernel, keeper, FailOnce::default(), Clock::manual(Instant::from_nanos(10)));
    let mut guard = host.inner.state.lock().unwrap();
    let settled = host.settle(&mut guard).unwrap();
    assert_eq!((settled.changed, settled.more), (true, false));
    assert_eq!(guard.peek().kernel.signal_count(process, object), Ok(TIMERS));
    assert_eq!((guard.peek().kernel.now(), guard.peek().kernel.next_deadline()), (Instant::from_nanos(10), None));
}

/// 待機が終わるたびに、待機を登録し直して今の時刻へタイマを設定し直す Personality。`left` 回まで続ける。
struct Rearm {
    left: u32,
    rounds: u32,
    timer: kome::TimerId,
    object: kome::ObjectId,
}

impl Personality<u32> for Rearm {
    fn stopped(&mut self, _kernel: &mut Kernel, _contexts: &mut Contexts<u32>, _ran: &Ran) -> Result<(), Error> {
        Ok(())
    }

    fn effect(&mut self, kernel: &mut Kernel, effect: Effect) -> Result<(), Error> {
        let Effect::WaitDone { thread, .. } = effect else { return Ok(()) };
        self.rounds = self.rounds.saturating_add(1);
        if self.left == 0 {
            return Ok(());
        }
        self.left = self.left.saturating_sub(1);
        let started = kernel.wait(thread, &[self.object], kome::WaitMode::Any, kome::Deadline::Never, kome::Interruptible::No)?;
        assert_eq!(started, kome::WaitStart::Blocked, "数は待機が消費したので、登録し直した待機は待つ");
        kernel.arm_timer(self.timer, kernel.now(), None)
    }

    fn finished(&self) -> bool {
        false
    }
}

/// サービス中に `object` を待ち始めて止まったスレッドを一本作る。
fn blocked_on(kernel: &mut Kernel, process: kome::ProcessId, object: kome::ObjectId) -> ThreadId {
    let (thread, _) = kernel.create_thread(process, Start::Ready).unwrap();
    let permit = kernel.grant(WorkerId::new(0)).unwrap().unwrap();
    assert_eq!(kernel.relinquish(permit, Stop::Trap, kome::Budget::new(1)).unwrap(), kome::ThreadFate::Servicing);
    let started = kernel.wait(thread, &[object], kome::WaitMode::Any, kome::Deadline::Never, kome::Interruptible::No).unwrap();
    assert_eq!(started, kome::WaitStart::Blocked);
    thread
}

/// 頼まれた仕事の処理が今の時刻へ期限を足し続けると、kome の advance が毎回残りなしで返っても、目安 1 の一度の
/// settle がその連鎖を最後まで処理する (Host::settle の説明: 仕事を処理した周はもう一度回る。目安は処理量と
/// 錠を持つ時間の上限ではない。レビュー 3c0c986 §1)。どの callback も自分では繰り返さない。
#[test]
fn effects_that_set_deadlines_keep_one_settle_going_past_the_batch() {
    const ROUNDS: u32 = 256;
    let (mut kernel, keeper, process) = batch_of_one();
    let object = kernel.create_object(process, kome::SignalSpec::new(kome::SignalMode::Consume, 1)).unwrap();
    let timer = kernel.create_timer(process, object).unwrap();
    let thread = blocked_on(&mut kernel, process, object);
    kernel.arm_timer(timer, Instant::from_nanos(5), None).unwrap();
    let host = Host::new(kernel, keeper, Rearm { left: ROUNDS - 1, rounds: 0, timer, object }, Clock::manual(Instant::from_nanos(10)));
    let mut guard = host.inner.state.lock().unwrap();
    let settled = host.settle(&mut guard).unwrap();
    assert_eq!((settled.changed, settled.more), (true, false));
    assert_eq!((guard.peek().personality().rounds, guard.peek().personality().left), (ROUNDS, 0));
    assert_eq!((guard.peek().kernel.now(), guard.peek().kernel.next_deadline()), (Instant::from_nanos(10), None));
    assert_eq!(guard.peek().kernel.thread_phase(thread), Ok(ThreadPhase::Servicing));
    guard.peek().kernel.audit().unwrap();
}

/// 譲る側は、待っている者がいる間、取った回数が進むまで戻らない (自前レビュー 282563c §R4-1 の変異試験: 条件を
/// 逆にして譲らなくしても、錠の受け渡しの試験は通った。std の Mutex は、放した側がすぐ取り直しても、待っていた側が
/// 取れることがあるから)。取った回数を進める側は、譲る側が回り始めてから少し後に進める。
#[test]
fn yielding_waits_until_the_queued_entry_has_taken_the_lock() {
    let turnstile = std::sync::Arc::new(crate::Turnstile::default());
    turnstile.arrive();
    let seen = turnstile.entries.load(crate::Ordering::SeqCst);
    let other = std::sync::Arc::clone(&turnstile);
    let entrant = thread::spawn(move || {
        thread::sleep(std::time::Duration::from_millis(100));
        other.entered();
    });
    turnstile.yield_to_queued(seen);
    assert_eq!(turnstile.entries.load(crate::Ordering::SeqCst), seen + 1, "待っている者が錠を取る前に戻った");
    entrant.join().unwrap();
    // 待っている者がいなければ、すぐ戻る。
    turnstile.yield_to_queued(seen);
}

/// 期限を区切って処理する間、錠を待っている別の入口は、区切りで錠を取れる (取り直す側が順番を抜かさない)。
/// ただし錠を取った入口も、`act` を呼ぶ前に残りの期限を自分で処理し終える ([`Host::catch_up`]) ので、`act` が
/// 見るのは三つの期限を全て処理した状態である。以前は一つ目だけを処理した途中の状態を `act` が見て、そこで
/// 入れた操作 (シグナルなど) が、既に過ぎた期限より先に入った (sake のレビュー ada52fb7 §1 P1 と同じ形の競合)。
/// 譲る側は、待っている者がいる間、取った回数が進むまで戻らないので、別の入口は必ず一つ目の区切りで入る。
#[test]
fn an_entry_between_batches_acts_only_after_every_due_deadline() {
    let (host, process, object) = three_due_timers().unwrap();
    let guard = host.admit(host.lock(host.arrive())).unwrap();
    let other = host.clone();
    let seen = thread::spawn(move || other.with(|state| (state.kernel.signal_count(process, object), state.kernel.next_deadline())));
    // 別の入口が錠を待ち始めるまで待つ (時間で順序を推し量らない)。
    while host.inner.turnstile.queued.load(crate::Ordering::SeqCst) == 0 {
        thread::yield_now();
    }
    let entries = host.inner.turnstile.entries.load(crate::Ordering::SeqCst);
    let before = guard.next_deadline();
    let Ok(crate::caught::Turned::Caught(state, changed)) = host.catch_up(guard, before) else { panic!("追いつけない") };
    assert!(changed);
    assert_eq!(state.kernel.signal_count(process, object), Ok(3));
    drop(state);
    assert!(host.inner.turnstile.entries.load(crate::Ordering::SeqCst) > entries.saturating_add(1), "区切りの間に別の入口が錠を取っていない");
    // 待っていた入口は一つ目の区切りで入ったが、act の前に残りの期限を処理し終えている。
    assert_eq!(seen.join().unwrap(), Ok((Ok(3), None)));
}

/// 試験が外から終わらせる Personality。
struct Toggle {
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Personality<u32> for Toggle {
    fn stopped(&mut self, _kernel: &mut Kernel, _contexts: &mut Contexts<u32>, _ran: &Ran) -> Result<(), Error> {
        Ok(())
    }

    fn effect(&mut self, _kernel: &mut Kernel, _effect: Effect) -> Result<(), Error> {
        Ok(())
    }

    fn finished(&self) -> bool {
        self.done.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// 追いついた錠を書き換えた後、頼まれた仕事・今の kome の時刻以前の期限・Personality の終わりのどれかを残せば、
/// `Caught::still` は錠に戻して追いつき直させ、どれも残さなければ追いついたまま使わせる (譲るたびに settle を
/// 二度呼ばないための近道。境目は今の時刻ちょうどの期限で、一つ先の期限は残してよい)。
#[test]
fn a_personality_that_leaves_work_is_caught_up_again() {
    use crate::caught::{Still, Turned};
    let (mut kernel, keeper, process) = batch_of_one();
    let object = kernel.create_object(process, kome::SignalSpec::new(kome::SignalMode::Consume, 1)).unwrap();
    let timer = kernel.create_timer(process, object).unwrap();
    let thread = blocked_on(&mut kernel, process, object);
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let host = Host::new(kernel, keeper, Toggle { done: std::sync::Arc::clone(&done) }, Clock::manual(Instant::from_nanos(10)));
    let caught = || {
        let guard = host.admit(host.lock(host.arrive())).unwrap();
        let before = guard.next_deadline();
        match host.catch_up(guard, before) {
            Ok(Turned::Caught(state, _)) => state,
            Ok(Turned::Failed(..)) | Err(_) => panic!("追いつけない"),
        }
    };
    // 何も変えなければ追いついたまま。一つ先の時刻の期限も残してよい。
    let mut state = caught();
    let now = state.kernel.now();
    assert_eq!(now, Instant::from_nanos(10));
    state.kernel.arm_timer(timer, Instant::from_nanos(11), None).unwrap();
    let Still::Caught(mut state) = state.still() else { panic!("何も残していないのに錠に戻した") };
    // 今の時刻ちょうどの期限は残せない。
    state.kernel.arm_timer(timer, now, None).unwrap();
    let Still::Behind(guard) = state.still() else { panic!("今の時刻の期限を残したまま追いついたことにした") };
    drop(guard);
    // 追いつき直すとタイマが通知して待機が終わり、その仕事も処理し終えている。
    let mut state = caught();
    assert_eq!(state.kernel.thread_phase(thread), Ok(ThreadPhase::Servicing));
    assert_eq!(state.kernel.pending_effects(), 0);
    // 頼まれた仕事を残せない (待機を終わらせると WaitDone が出る)。
    let started = state.kernel.wait(thread, &[object], kome::WaitMode::Any, kome::Deadline::Never, kome::Interruptible::No).unwrap();
    assert_eq!(started, kome::WaitStart::Blocked);
    let Still::Caught(mut state) = state.still() else { panic!("待機を始めただけで錠に戻した") };
    state.kernel.signal(process, object, kome::SignalOp::Add(1)).unwrap();
    let Still::Behind(guard) = state.still() else { panic!("頼まれた仕事を残したまま追いついたことにした") };
    drop(guard);
    // Personality が終われば、閉じるために追いつき直す。
    let state = caught();
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    let Still::Behind(guard) = state.still() else { panic!("終わった Personality のまま追いついたことにした") };
    drop(guard);
    let state = caught();
    assert_eq!(state.phase(), Phase::Closing);
    let Still::Caught(_) = state.still() else { panic!("閉じた後は終わりを理由に錠へ戻さない") };
}
