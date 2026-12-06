//! 実スレッドで参照ホストを動かす。
#![cfg(not(loom))]

#[cfg(test)]
mod support;

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::thread;
use std::time::{Duration, Instant as StdInstant};

use kome::{
    AddrWidth, BackingOffset, Contents, Contexts, Deadline, Effect, Error, Executor, ExitCode, InstanceId, Instant,
    Interruptible, Kernel, Limits, ObjectId, PageSize, ProcessId, Ran, RunPermit, SignalMode, SignalSpec, Start, Stop, Stopped,
    ThreadFate, ThreadId, ThreadPhase, Timekeeper, WaitMode, WorkerId,
};
use kome_host_std::{Clock, FlatStore, Host, HostFault, Interrupt, Personality, Phase, fault};

fn clock() -> Clock {
    Clock::elapsed()
}

#[test]
fn workers_run_every_thread_to_its_end() {
    for (workers, threads, yields) in [(1, 1, 0), (1, 5, 3), (4, 16, 50), (8, 3, 200)] {
        let (host, _, made) = support::host(workers, threads, yields, clock());
        thread::scope(|scope| {
            let running: Vec<_> = (0..workers)
                .map(|worker| {
                    let host = host.clone();
                    scope.spawn(move || host.work(WorkerId::new(worker), &mut support::Stepper))
                })
                .collect();
            host.wait_until(|state| state.personality().process_exited).unwrap();
            host.close().unwrap();
            for worker in running {
                assert_eq!(worker.join().unwrap(), Ok(()));
            }
        });
        support::check(&host, &made, yields);
    }
}

#[test]
fn an_interrupt_reaches_the_running_worker_without_the_lock() {
    let (host, _, made) = support::host(1, 1, 0, clock());
    let guest = made[0];
    thread::scope(|scope| {
        let worker = WorkerId::new(0);
        let mut spinner = support::Spinner {
            interrupt: host.interrupt(worker).unwrap(),
            asked: Arc::new(AtomicU64::new(u64::MAX)),
            stale: Arc::default(),
            stops: 0,
            pause: thread::yield_now,
        };
        let running = {
            let host = host.clone();
            scope.spawn(move || host.work(worker, &mut spinner))
        };
        // 実行中になるのを待ってから中断を求める。実行器は錠を取らずに求めを見て止まる。
        for round in 1..=3 {
            host.wait_until(|state| state.kernel.running_count() == 1 && state.personality().yields == round - 1).unwrap();
            host.with(|state| state.kernel.preempt_thread(guest)).unwrap().unwrap();
            host.wait_until(|state| state.personality().yields == round).unwrap();
        }
        host.close().unwrap();
        // 閉じても、実行中のゲストは止まるまで続く。もう一度中断を求めて止める。
        host.wait_until(|state| state.kernel.running_count() == 1).unwrap_or(());
        let _ = host.with(|state| state.kernel.preempt_thread(guest));
        assert_eq!(running.join().unwrap(), Ok(()));
    });
    host.with(|state| {
        state.kernel.audit().unwrap();
        assert_eq!(state.kernel.thread_phase(guest), Ok(ThreadPhase::Ready));
    })
    .unwrap();
    assert_eq!(host.interrupt(WorkerId::new(1)).map(|_| ()), Err(HostFault::NoWorker));
}

#[test]
fn an_idle_worker_wakes_for_the_next_deadline() {
    let (host, process, _) = support::host(1, 0, 0, clock());
    let timer = host
        .with(|state| {
            let object = state.kernel.create_object(process, SignalSpec::new(SignalMode::Keep, 1)).unwrap();
            let timer = state.kernel.create_timer(process, object).unwrap();
            let at = Instant::from_nanos(state.kernel.now().nanos().saturating_add(150_000_000));
            state.kernel.arm_timer(timer, at, None).unwrap();
            timer
        })
        .unwrap();
    thread::scope(|scope| {
        let running = {
            let host = host.clone();
            scope.spawn(move || host.work(WorkerId::new(0), &mut support::Stepper))
        };
        // 誰も状態を変えなくても、眠っている worker が期限で起きて時刻を進める。
        host.wait_until(|state| state.kernel.next_deadline().is_none()).unwrap();
        host.close().unwrap();
        assert_eq!(running.join().unwrap(), Ok(()));
    });
    host.with(|state| {
        assert!(state.kernel.now() >= Instant::from_nanos(20_000_000));
        state.kernel.drop_timer(timer).unwrap();
        state.kernel.audit().unwrap();
    })
    .unwrap();
}

#[test]
fn the_host_closes_itself_when_the_personality_is_finished() {
    let (mut kernel, keeper) = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(3)).unwrap();
    let (process, _) = kernel.create_process(AddrWidth::Bits32, PageSize::new(4096).unwrap()).unwrap();
    let threads: Vec<_> = (0..5).map(|_| kernel.create_thread(process, Start::Ready).unwrap().0).collect();
    let host: Host<support::Guest, support::UntilExit> = Host::new(kernel, keeper, support::UntilExit::default(), clock());
    host.with(|state| {
        for thread in &threads {
            state.contexts.insert(&state.kernel, *thread, support::Guest { left: 40, steps: 0 }).unwrap();
        }
    })
    .unwrap();
    // 誰も閉じなくても、最後のスレッドが終了したところで全ての worker が戻る。
    thread::scope(|scope| {
        for worker in 0..3 {
            let host = host.clone();
            scope.spawn(move || assert_eq!(host.work(WorkerId::new(worker), &mut support::Stepper), Ok(())));
        }
    });
    host.with(|state| {
        state.kernel.audit().unwrap();
        assert_eq!(state.personality().watch.exited.len(), 5);
        assert!(state.personality().watch.exited.iter().all(|(_, steps)| *steps == 41));
        assert!(state.contexts.is_empty());
    })
    .unwrap();
    // 閉じた後に待っても、待ち続けない。
    host.wait_until(|_| false).unwrap();
}

#[test]
fn a_host_finished_from_the_start_lets_its_workers_go() {
    // 仕事が最初から終わっているホストでは、誰も閉じず、誰も起こさない。worker は眠らずに戻る。
    let host = support::finished_host(2, clock());
    let (done, wait) = std::sync::mpsc::channel();
    for worker in 0..2 {
        let (host, done) = (host.clone(), done.clone());
        thread::spawn(move || done.send(host.work(WorkerId::new(worker), &mut support::Stepper)));
    }
    for _ in 0..2 {
        assert_eq!(wait.recv_timeout(std::time::Duration::from_secs(20)), Ok(Ok(())), "worker が、起こす者のいない眠りに入った");
    }
    host.wait_until(|_| false).unwrap();
}

#[test]
fn an_interrupt_for_one_run_never_stops_the_next_thread_on_the_same_worker() {
    support::interrupt_names_one_run(clock(), thread::yield_now, |work| {
        let running = thread::spawn(work);
        Box::new(move || running.join().unwrap())
    });
}

/// 一度だけ Personality を呼んでから終了するスレッドと、中断を求められるまで実行し続けるスレッド。
#[derive(Debug)]
enum Role {
    Napper { called: bool },
    Spinner,
}

struct Duo {
    interrupt: Interrupt,
}

impl Executor for Duo {
    type Context = Role;

    fn run(&mut self, permit: &RunPermit, role: &mut Role) -> Stopped {
        let stop = match role {
            Role::Napper { called: false } => {
                // もう一方の worker が、貸せるスレッドが無いのを見て、期限なしで眠り直すのを待つ。
                thread::sleep(Duration::from_millis(30));
                *role = Role::Napper { called: true };
                Stop::Trap
            }
            Role::Napper { called: true } => Stop::Exited(ExitCode::new(7)),
            Role::Spinner => {
                while !self.interrupt.requested(permit) {
                    thread::yield_now();
                }
                Stop::Exited(ExitCode::new(8))
            }
        };
        Stopped::new(stop, permit.budget())
    }
}

/// 待機が終わったスレッドを続け、終了したスレッドを `exited` に記録する。他の頼まれた仕事は何もしない。
fn resume_or_record(kernel: &mut Kernel, effect: Effect, exited: &mut Vec<ThreadId>) -> Result<(), Error> {
    match effect {
        Effect::WaitDone { thread, .. } => kernel.continue_thread(thread),
        Effect::ThreadExited { thread, .. } => {
            exited.push(thread);
            Ok(())
        }
        Effect::Interrupt { .. }
        | Effect::ProcessExited { .. }
        | Effect::ProcessReclaimed { .. }
        | Effect::ObjectReclaimed { .. }
        | Effect::BackingReclaimed { .. }
        | Effect::IoSubmit { .. }
        | Effect::IoCancel { .. } => Ok(()),
    }
}

/// 呼ばれたら、呼んだスレッドを 150 ミリ秒眠らせ (Kernel の時刻は、実行の前に進めたままである)、実行し続けるスレッドを実行待ちにする。
#[derive(Debug)]
struct Nap {
    never: ObjectId,
    spinner: ThreadId,
    exited: Vec<ThreadId>,
}

impl Personality<Role> for Nap {
    fn stopped(&mut self, kernel: &mut Kernel, _contexts: &mut Contexts<Role>, ran: &Ran) -> Result<(), Error> {
        if ran.fate() == ThreadFate::Servicing {
            let due = Instant::from_nanos(kernel.now().nanos().saturating_add(150_000_000));
            kernel.wait(ran.thread(), &[self.never], WaitMode::Any, Deadline::At(due), Interruptible::No)?;
            kernel.unsuspend_thread(self.spinner)?;
        }
        Ok(())
    }

    fn effect(&mut self, kernel: &mut Kernel, effect: Effect) -> Result<(), Error> {
        resume_or_record(kernel, effect, &mut self.exited)
    }
}

/// 実行権を返した worker が作った期限は、期限の無いまま眠っていた別の worker を起こす。
///
/// 一方の worker は、スレッドを眠らせた後、続けて別のスレッドを実行し続ける。期限が来たときに時刻を
/// 進められるのは、眠っているもう一方だけである。起こされなければ、眠らせたスレッドは、実行中の
/// スレッドが止まるまで起きない。
#[test]
fn a_deadline_set_by_a_returning_worker_wakes_a_sleeping_one() {
    let (mut kernel, keeper) = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(2)).unwrap();
    let (process, _) = kernel.create_process(AddrWidth::Bits32, PageSize::new(4096).unwrap()).unwrap();
    let never = kernel.create_object(process, SignalSpec::new(SignalMode::Keep, 1)).unwrap();
    let (napper, _) = kernel.create_thread(process, Start::Suspended).unwrap();
    let (spinner, _) = kernel.create_thread(process, Start::Suspended).unwrap();
    let host = Host::new(kernel, keeper, Nap { never, spinner, exited: Vec::new() }, clock());
    host.with(|state| {
        state.contexts.insert(&state.kernel, napper, Role::Napper { called: false }).unwrap();
        state.contexts.insert(&state.kernel, spinner, Role::Spinner).unwrap();
    })
    .unwrap();
    thread::scope(|scope| {
        let running: Vec<_> = [0, 1]
            .into_iter()
            .map(|worker| {
                let host = host.clone();
                let mut duo = Duo { interrupt: host.interrupt(WorkerId::new(worker)).unwrap() };
                scope.spawn(move || host.work(WorkerId::new(worker), &mut duo))
            })
            .collect();
        // 貸せるスレッドも期限も無いので、二つの worker は期限なしで眠る。
        thread::sleep(Duration::from_millis(50));
        host.with(|state| state.kernel.unsuspend_thread(napper)).unwrap().unwrap();
        // 状態を見るだけで、時刻は進めない (`with` は時刻を進めるので、起こし忘れを隠してしまう)。
        let mut seen = (false, Err(Error::Refused(kome::Refusal::NotRunning)));
        let limit = StdInstant::now() + Duration::from_secs(5);
        while !seen.0 && StdInstant::now() < limit {
            thread::sleep(Duration::from_millis(1));
            host.wait_until(|state| {
                seen = (state.personality().exited.contains(&napper), state.kernel.thread_phase(spinner));
                true
            })
            .unwrap();
        }
        host.close().unwrap();
        host.with(|state| state.kernel.preempt_thread(spinner)).unwrap().unwrap();
        for worker in running {
            assert_eq!(worker.join().unwrap(), Ok(()));
        }
        assert_eq!(seen, (true, Ok(ThreadPhase::Running)), "眠らせたスレッドが、もう一方が実行中の間に起きて終了していない");
    });
    host.with(|state| state.kernel.audit()).unwrap().unwrap();
}

#[test]
fn a_thread_ended_while_not_running_leaves_no_context_behind() {
    let (host, _, made) = support::host(1, 2, 0, clock());
    // 実行していないスレッドを外から終了させる。ホストが、その文脈を捨てる。
    host.with(|state| state.kernel.terminate_thread(made[0], kome::ExitCode::new(9))).unwrap().unwrap();
    host.with(|state| {
        assert_eq!(state.contexts.len(), 1);
        assert_eq!(state.personality().exited, vec![(made[0], 9)]);
        state.kernel.audit().unwrap();
    })
    .unwrap();
}

#[test]
fn a_failing_worker_closes_the_host_for_the_others() {
    // 文脈の無いスレッドを実行しようとした worker は失敗で戻り、ほかの worker も終わる。
    let (host, _, made) = support::host(2, 1, 0, clock());
    host.with(|state| state.contexts.remove(made[0]).map(|_| ())).unwrap().unwrap();
    thread::scope(|scope| {
        let running: Vec<_> = [0, 1]
            .into_iter()
            .map(|worker| {
                let host = host.clone();
                scope.spawn(move || host.work(WorkerId::new(worker), &mut support::Stepper))
            })
            .collect();
        let results: Vec<_> = running.into_iter().map(|worker| worker.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
    });
    host.with(|state| {
        state.kernel.audit().unwrap();
        assert_eq!(state.kernel.thread_phase(made[0]), Ok(ThreadPhase::Servicing));
    })
    .unwrap();
}

/// スレッドの終了を知らされると失敗する Personality。
struct RefuseExits;

impl Personality<support::Guest> for RefuseExits {
    fn stopped(&mut self, _kernel: &mut Kernel, _contexts: &mut Contexts<support::Guest>, _ran: &Ran) -> Result<(), Error> {
        Ok(())
    }

    fn effect(&mut self, _kernel: &mut Kernel, effect: Effect) -> Result<(), Error> {
        match effect {
            Effect::ThreadExited { .. } => Err(Error::Refused(kome::Refusal::NoContext)),
            Effect::Interrupt { .. }
            | Effect::WaitDone { .. }
            | Effect::ProcessExited { .. }
            | Effect::ProcessReclaimed { .. }
            | Effect::ObjectReclaimed { .. }
            | Effect::BackingReclaimed { .. }
            | Effect::IoSubmit { .. }
            | Effect::IoCancel { .. } => Ok(()),
        }
    }
}

#[test]
fn a_failing_callback_closes_the_host_through_every_entry() {
    // 外からの操作 (with) の中で Personality が失敗しても、worker の経路と同じくホストは閉じる
    // (Personality の契約: ホストは失敗を返して閉じる)。閉じたホストでは worker は何も実行せずに戻り、
    // 待つ者も待たずに戻る。
    let (kernel, keeper, made) = support::one_worker_kernel(2);
    let (doomed, other) = (made[0], made[1]);
    let host = Host::new(kernel, keeper, RefuseExits, clock());
    host.with(|state| state.contexts.insert(&state.kernel, other, support::Guest { left: 0, steps: 0 }).unwrap()).unwrap();
    let failed = host.with(|state| state.kernel.terminate_thread(doomed, ExitCode::new(7)).unwrap());
    assert_eq!(failed, Err(HostFault::Kernel(Error::Refused(kome::Refusal::NoContext))));
    // 閉じたので、worker は貸せるスレッドがあっても実行せずに戻り、待つ者は待たずに戻る。
    assert_eq!(host.work(WorkerId::new(0), &mut support::Stepper), Ok(()));
    host.wait_until(|_| false).unwrap();
    host.with(|state| {
        state.kernel.audit().unwrap();
        assert_eq!(state.kernel.thread_phase(other), Ok(ThreadPhase::Ready));
        assert_eq!(state.kernel.running_count(), 0);
    })
    .unwrap();
}

#[test]
fn a_poisoned_host_refuses_every_entry() {
    // 錠を持ったまま act がパニックすると、錠は壊れる。全ての入口が Poisoned で断り、何も実行しない。
    let (host, _, _) = support::host(1, 1, 0, clock());
    let poisoner = host.clone();
    let panicked = thread::spawn(move || poisoner.with(|_| panic!("錠を持ったままパニックする"))).join();
    assert!(panicked.is_err());
    assert_eq!(host.with(|_| ()), Err(HostFault::Poisoned));
    assert_eq!(host.close(), Err(HostFault::Poisoned));
    assert_eq!(host.wait_until(|_| true), Err(HostFault::Poisoned));
    assert_eq!(host.work(WorkerId::new(0), &mut support::Stepper), Err(HostFault::Poisoned));
}

/// 既に眠っている待つ者がいる間に、どの入口の外のコードが panic で巻き戻しても、その者は起きて
/// 戻る (e7323e7 レビュー §3)。錠の中の panic なら錠が壊れて `Poisoned`、錠の外 (実行器) の panic なら
/// ホストが閉じて `Ok`。待つ者が条件変数で眠ってから panic させる順序は、錠で決める: 条件は錠の中で
/// 呼ばれ、待つ者は条件の後で錠を放して眠るので、知らせを受けてから錠を取る者は眠った後に動く。
#[test]
fn a_panic_wakes_those_already_asleep_in_every_entry() {
    use support::PanicAt;
    for at in [PanicAt::Callback, PanicAt::Done, PanicAt::Effect, PanicAt::Executor, PanicAt::Stopped] {
        let (host, made) = support::panicky_host(at);
        let (asleep, entered) = std::sync::mpsc::channel();
        let (finished, result) = std::sync::mpsc::channel();
        let waiter = host.clone();
        let waiting = thread::spawn(move || {
            let returned = waiter.wait_until(|_| {
                let _ = asleep.send(());
                false
            });
            let _ = finished.send(returned);
        });
        entered.recv().unwrap();
        let trigger = host.clone();
        let panicked = thread::spawn(move || match at {
            PanicAt::Callback => trigger.with(|_| panic!("関数の中で panic する")),
            PanicAt::Done => trigger.wait_until(|_| panic!("条件の中で panic する")),
            PanicAt::Effect => trigger.with(|state| state.kernel.terminate_thread(made, ExitCode::new(0)).unwrap()),
            PanicAt::Executor => trigger.work(WorkerId::new(0), &mut support::Boom),
            PanicAt::Stopped => trigger.work(WorkerId::new(0), &mut support::Stepper),
        })
        .join();
        // 実行器の panic は、ホストが受け止めて Failed に確定し、失敗として返す (レビュー e1a4c2c §2.1)。
        if at == PanicAt::Executor {
            assert_eq!(panicked.ok(), Some(Err(HostFault::ExecutorPanicked)), "{at:?}");
        } else {
            assert!(panicked.is_err(), "{at:?}: panic しなかった");
        }
        let expected = if at == PanicAt::Executor { Ok(()) } else { Err(HostFault::Poisoned) };
        assert_eq!(result.recv_timeout(Duration::from_secs(20)), Ok(expected), "{at:?}: 眠っていた者が起きない");
        waiting.join().unwrap();
    }
}

#[test]
fn the_flat_store_keeps_contents_within_each_backing() {
    let (host, process, _) = support::host(1, 0, 0, clock());
    let (a, b) = host
        .with(|state| (state.kernel.create_backing(process, 8192).unwrap(), state.kernel.create_backing(process, 4096).unwrap()))
        .unwrap();
    let mut store = FlatStore::new();
    assert!(store.is_empty());
    assert_eq!(store.create(a, 8192), Ok(()));
    assert_eq!(store.create(a, 1), Err(fault::DUPLICATE));
    assert_eq!(store.create(b, 4096), Ok(()));
    assert_eq!((store.len(), store.is_empty()), (2, false));
    assert_eq!(store.write(a, BackingOffset::new(8190), b"xy"), Ok(()));
    assert_eq!(store.write(a, BackingOffset::new(8191), b"xy"), Err(fault::OUT_OF_BOUNDS));
    assert_eq!(store.write(a, BackingOffset::new(u64::MAX), b"x"), Err(fault::OUT_OF_BOUNDS));
    let mut out = [9u8; 3];
    assert_eq!(store.read(a, BackingOffset::new(8189), &mut out), Ok(()));
    assert_eq!(out, [0, b'x', b'y']);
    assert_eq!(store.read(a, BackingOffset::new(8190), &mut out), Err(fault::OUT_OF_BOUNDS));
    // 実体は互いに独立している。
    assert_eq!(store.read(b, BackingOffset::new(4093), &mut out), Ok(()));
    assert_eq!(out, [0, 0, 0]);
    assert!(store.retire(a) && !store.retire(a));
    assert_eq!(store.read(a, BackingOffset::new(0), &mut out), Err(fault::NO_BACKING));
    assert_eq!(store.write(a, BackingOffset::new(0), b"z"), Err(fault::NO_BACKING));
    assert_eq!(store.create(b, u64::MAX), Err(fault::DUPLICATE));
    assert!(store.retire(b));
    assert_eq!((store.len(), store.is_empty()), (0, true));
}

/// 時計と kome の時刻が同じでも、その時刻までの期限は全て処理する。区切って返った
/// (`Advanced::more`) 続きも、時刻が進まないまま処理し終える。
#[test]
fn a_deadline_at_the_current_time_fires_once_without_the_clock_moving() {
    let at = Instant::from_nanos(10);
    let limits = Limits::DEFAULT.with_workers(1).with_advance_batch(std::num::NonZeroU32::MIN);
    let (mut kernel, keeper) = Kernel::new(InstanceId::new(1), limits).unwrap();
    let (process, _) = kernel.create_process(AddrWidth::Bits32, PageSize::new(4096).unwrap()).unwrap();
    let host: Host<support::Guest, support::Watch> = Host::new(kernel, keeper, support::Watch::default(), Clock::manual(at));
    // 錠を取った入口は、`act` の前に kome の時刻を時計の 10 に揃える (追いついた状態しか `act` に渡さない)。
    host.with(|state| assert_eq!(state.kernel.now(), at)).unwrap();
    let object = host
        .with(|state| {
            assert_eq!(state.kernel.now(), at);
            let object = state.kernel.create_object(process, SignalSpec::new(SignalMode::Keep, 4)).unwrap();
            // 今と同じ時刻と過去の時刻に一つずつ。目安が 1 なので、advance は一つ処理して区切る。
            for due in [at, Instant::from_nanos(5)] {
                let timer = state.kernel.create_timer(process, object).unwrap();
                state.kernel.arm_timer(timer, due, None).unwrap();
            }
            object
        })
        .unwrap();
    for _ in 0..3 {
        host.with(|state| {
            assert_eq!(state.kernel.now(), at);
            assert_eq!(state.kernel.next_deadline(), None);
            assert_eq!(state.kernel.signal_count(process, object), Ok(2));
        })
        .unwrap();
    }
}

/// 1 時間動いた Kernel の写しを、別の実行インスタンスとして復元する。タイマを一つ持つ。タイマ、それを作ったプロセス、通知先の資源を返す。
fn restored_after_an_hour() -> Result<(Kernel, Timekeeper, kome::TimerId, ProcessId, ObjectId), Error> {
    let (mut kernel, mut keeper) = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(1))?;
    let page = PageSize::new(4096).ok_or(Error::Refused(kome::Refusal::Misaligned))?;
    let (process, _) = kernel.create_process(AddrWidth::Bits32, page)?;
    let object = kernel.create_object(process, SignalSpec::new(SignalMode::Keep, 1))?;
    let timer = kernel.create_timer(process, object)?;
    while keeper.advance(&mut kernel, Instant::from_nanos(3_600_000_000_000))?.more() {}
    let (restored, keeper) = kernel.snapshot()?.restore(InstanceId::new(2))?;
    Ok((restored, keeper, timer, process, object))
}

/// 自前レビュー 538391c H1 の再現例: 実時間の時計は 0 から始まるので、1 時間動いた Kernel の写しを載せると、
/// 時計が 1 時間たって追いつくまで期限が一つも来なかった。時計は Kernel の時刻まで追いついてから進む。
#[test]
fn a_restored_kernel_keeps_its_deadlines_under_the_real_clock() {
    let (restored, keeper, timer, process, object) = restored_after_an_hour().unwrap();
    let host: Host<support::Guest, support::Watch> = Host::new(restored, keeper, support::Watch::default(), Clock::elapsed());
    let armed = host
        .with(|state| {
            let now = state.kernel.now();
            assert!(now >= Instant::from_nanos(3_600_000_000_000), "時刻が戻った: {now:?}");
            let at = Instant::from_nanos(now.nanos() + 10_000_000);
            state.kernel.arm_timer(timer, at, None).unwrap();
            at
        })
        .unwrap();
    let started = StdInstant::now();
    loop {
        let (count, now) = host.with(|state| (state.kernel.signal_count(process, object).unwrap(), state.kernel.now())).unwrap();
        if count == 1 {
            assert!(now >= armed);
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "10 ms のタイマが 30 秒たっても来ない (時計が Kernel の時刻に追いついていない)");
        thread::sleep(Duration::from_millis(5));
    }
}

/// 手で進める時計も同じく、Kernel の時刻より遅れていれば追いつく。
#[test]
fn a_restored_kernel_keeps_its_deadlines_under_a_manual_clock() {
    let (restored, keeper, timer, process, object) = restored_after_an_hour().unwrap();
    let hour = Instant::from_nanos(3_600_000_000_000);
    let host: Host<support::Guest, support::Watch> = Host::new(restored, keeper, support::Watch::default(), Clock::manual(Instant::ZERO));
    host.with(|state| {
        assert_eq!(state.kernel.now(), hour);
        state.kernel.arm_timer(timer, Instant::from_nanos(hour.nanos() + 10), None).unwrap();
    })
    .unwrap();
    // 時計は 1 時間に追いついているので、そこから 10 進めれば来る。
    host.advance_clock(Instant::from_nanos(hour.nanos() + 9)).unwrap();
    assert_eq!(host.with(|state| state.kernel.signal_count(process, object).unwrap()).unwrap(), 0);
    host.advance_clock(Instant::from_nanos(hour.nanos() + 10)).unwrap();
    assert_eq!(host.with(|state| (state.kernel.signal_count(process, object).unwrap(), state.kernel.now())).unwrap(), (1, Instant::from_nanos(hour.nanos() + 10)));
}

/// Effect を受け取るたびに、今の時刻にタイマを設定する Personality (レビュー cfdfa0a §1.2 の再現)。
struct ArmOnExit {
    /// 設定するタイマ。終了したスレッドの順に一つずつ使う。
    timers: Vec<kome::TimerId>,
    /// 今より後へ設定するタイマの番号 (それより前は今の時刻)。
    later_from: usize,
}

impl Personality<support::Guest> for ArmOnExit {
    fn stopped(&mut self, _kernel: &mut Kernel, _contexts: &mut Contexts<support::Guest>, _ran: &Ran) -> Result<(), Error> {
        Ok(())
    }

    fn effect(&mut self, kernel: &mut Kernel, effect: Effect) -> Result<(), Error> {
        if let Effect::ThreadExited { .. } = effect
            && let Some(timer) = self.timers.pop()
        {
            let due = if self.timers.len() >= self.later_from { kernel.now() } else { Instant::from_nanos(kernel.now().nanos().saturating_add(1000)) };
            kernel.arm_timer(timer, due, None)?;
        }
        Ok(())
    }
}

/// `exits` 本のスレッドを外から終了させ、そのたびに Effect の処理が今の時刻 (`now` 本) か後の
/// 時刻のタイマを設定する。`with` が戻った時には、今の時刻のタイマが全て処理されている。
/// `with` が戻った後の状態: 最も近い期限、通知先の数、kome の時刻。
struct Left {
    next: Option<Instant>,
    count: Result<u64, Error>,
    now: Instant,
}

fn arm_from_effects(exits: usize, now: usize, page: PageSize) -> Result<Left, HostFault> {
    let at = Instant::from_nanos(0);
    let (mut kernel, keeper) = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(1))?;
    let (process, _) = kernel.create_process(AddrWidth::Bits32, page)?;
    let object = kernel.create_object(process, SignalSpec::new(SignalMode::Keep, 64))?;
    let timers = (0..exits).map(|_| kernel.create_timer(process, object)).collect::<Result<Vec<_>, _>>()?;
    let threads = (0..exits).map(|_| kernel.create_thread(process, Start::Ready).map(|made| made.0)).collect::<Result<Vec<_>, _>>()?;
    // 最後のスレッドが終わるとプロセスも終わり、タイマが無くなる。終わらせないスレッドを一本残す。
    kernel.create_thread(process, Start::Ready)?;
    let personality = ArmOnExit { timers, later_from: exits.saturating_sub(now) };
    let host: Host<support::Guest, ArmOnExit> = Host::new(kernel, keeper, personality, Clock::manual(at));
    host.with(|state| threads.iter().try_for_each(|thread| state.kernel.terminate_thread(*thread, kome::ExitCode::new(1))))??;
    host.with(|state| Left { next: state.kernel.next_deadline(), count: state.kernel.signal_count(process, object), now: state.kernel.now() })
}

/// Effect の処理の中で設定された今の時刻のタイマも、`with` が戻る前に処理する。
#[test]
fn a_deadline_set_by_an_effect_at_the_current_time_fires_before_the_host_returns() {
    let Left { next, count, now } = arm_from_effects(1, 1, PageSize::new(4096).unwrap()).unwrap();
    assert_eq!(next, None);
    assert_eq!(count, Ok(1));
    assert_eq!(now, Instant::from_nanos(0));
}

/// 何本のスレッドが終わり、そのうち何本が今の時刻のタイマを設定しても、戻った時には今の時刻の
/// 期限が残っておらず、今の時刻のタイマの数だけ通知が来ている。後の時刻のタイマは残る。
/// 小さな範囲の全ての組み合わせを試す。
#[test]
fn deadlines_set_by_effects_never_outlive_the_call() {
    for exits in 1usize..8 {
        for now in 0..=exits {
            let Left { next, count, now: at } = arm_from_effects(exits, now, PageSize::new(4096).unwrap()).unwrap();
            assert!(next.is_none_or(|due| due > at), "{exits} {now}: {next:?} at {at:?}");
            assert_eq!(next.is_some(), now < exits, "{exits} {now}");
            assert_eq!(count, Ok(u64::try_from(now).unwrap()), "{exits} {now}");
        }
    }
}

/// worker の番号を確かめる全ての入口が、ホストに無い番号を同じく拒む (レビュー cfdfa0a §1.6)。
#[test]
fn every_entry_refuses_a_worker_the_host_does_not_have() {
    for workers in 1..4u32 {
        let (host, _, _) = support::host(workers, 1, 0, clock());
        for id in [workers, workers.saturating_add(1), 99, u32::MAX] {
            let worker = WorkerId::new(id);
            assert_eq!(host.interrupt(worker).err(), Some(HostFault::NoWorker));
            assert_eq!(host.work(worker, &mut support::Stepper), Err(HostFault::NoWorker));
            // 拒んだ入口はホストを閉じず、何も進めない。
            host.with(|state| {
                assert_eq!(state.contexts.len(), 1);
                state.kernel.audit().unwrap();
            })
            .unwrap();
        }
        for id in 0..workers {
            assert!(host.interrupt(WorkerId::new(id)).is_ok());
        }
    }
}

/// 実行器が panic したら、ホストはその実行を kome から取り戻して Failed に確定する。スレッドは実行中の
/// まま残らず、終了の要求もプロセスの終了も進む (レビュー e1a4c2c §2.1、再現 R3)。
#[test]
fn a_panicking_executor_fails_the_host_and_gives_the_run_back() {
    let (host, made) = support::panicky_host(support::PanicAt::Executor);
    assert_eq!(host.work(WorkerId::new(0), &mut support::Boom), Err(HostFault::ExecutorPanicked));
    host.with(|state| {
        assert_eq!(state.phase(), Phase::Failed(HostFault::ExecutorPanicked));
        assert_eq!((state.kernel.running_count(), state.kernel.thread_phase(made)), (0, Ok(ThreadPhase::Servicing)));
        state.kernel.audit().unwrap();
        // 取り出したままの文脈の記録は、スレッドが終わると後始末で取り除かれる。
        assert_eq!(state.contexts.len(), 1);
        state.kernel.terminate_thread(made, ExitCode::new(9)).unwrap();
    })
    .unwrap();
    host.with(|state| {
        assert!(state.contexts.is_empty(), "終わったスレッドの文脈の記録が残っている");
        assert!(state.unhandled().iter().any(|effect| matches!(effect, Effect::ProcessExited { .. })), "{:?}", state.unhandled());
        state.kernel.audit().unwrap();
    })
    .unwrap();
    // 失敗したホストの worker は、席を取れて (前の worker が席を放した)、すぐ戻る。
    assert_eq!(host.work(WorkerId::new(0), &mut support::Stepper), Ok(()));
}

/// 同じ番号の worker は一度に一人だけ work の中にいられる。二人目はホストを閉じずに拒む
/// (レビュー e1a4c2c §2.3、再現 R2)。
#[test]
fn a_worker_number_works_once_at_a_time() {
    let (kernel, keeper, made) = support::workers_kernel(2, 1);
    let host = Host::new(kernel, keeper, support::UntilExit::default(), clock());
    host.with(|state| state.contexts.insert(&state.kernel, made[0], support::Guest { left: 0, steps: 0 }).map(|_| ())).unwrap().unwrap();
    let (entered, inside) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let first = host.clone();
    let worker = thread::spawn(move || first.work(WorkerId::new(0), &mut support::Gate { entered, release: gate }));
    inside.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(host.work(WorkerId::new(0), &mut support::Stepper), Err(HostFault::WorkerBusy));
    host.with(|state| {
        assert_eq!((state.phase(), state.kernel.running_count()), (Phase::Open, 1), "拒んだ入口がホストを変えた");
        state.kernel.audit().unwrap();
    })
    .unwrap();
    release.send(()).unwrap();
    host.wait_until(|state| state.phase() != Phase::Open).unwrap();
    assert_eq!(worker.join().unwrap(), Ok(()));
    // 抜けた worker は席を放しているので、同じ番号でまた入れる (閉じたホストなのですぐ戻る)。
    assert_eq!(host.work(WorkerId::new(0), &mut support::Stepper), Ok(()));
}

/// ホストの worker の数は Kernel の worker の上限と同じで、全員が同時に実行していても実行権を借りられる
/// (レビュー e1a4c2c §2.2、再現 R1)。
#[test]
fn the_host_has_as_many_workers_as_the_kernel_allows() {
    for workers in 1..=3u32 {
        let threads = usize::try_from(workers).unwrap();
        let (kernel, keeper, made) = support::workers_kernel(workers, threads);
        let host = Host::new(kernel, keeper, support::UntilExit::default(), clock());
        assert_eq!(host.workers(), threads);
        host.with(|state| {
            for thread in &made {
                state.contexts.insert(&state.kernel, *thread, support::Guest { left: 0, steps: 0 }).unwrap();
            }
        })
        .unwrap();
        let (entered, inside) = std::sync::mpsc::channel();
        let mut releases = Vec::new();
        let mut running = Vec::new();
        for id in 0..workers {
            let (release, gate) = std::sync::mpsc::channel::<()>();
            releases.push(release);
            let (host, entered) = (host.clone(), entered.clone());
            running.push(thread::spawn(move || host.work(WorkerId::new(id), &mut support::Gate { entered, release: gate })));
        }
        for _ in 0..workers {
            inside.recv_timeout(Duration::from_secs(20)).unwrap();
        }
        host.with(|state| assert_eq!((state.phase(), state.kernel.running_count()), (Phase::Open, threads))).unwrap();
        for release in releases {
            release.send(()).unwrap();
        }
        for worker in running {
            assert_eq!(worker.join().unwrap(), Ok(()), "{workers} 人の worker");
        }
        host.with(|state| assert!(state.personality().watch.process_exited && state.contexts.is_empty())).unwrap();
    }
}

/// 呼ばれたら、呼んだスレッドを仮想の 1 時間眠らせ、起きたら続ける。
#[derive(Debug, Default)]
struct Doze {
    exited: Vec<ThreadId>,
}

/// 仮想の 1 時間 (ナノ秒)。
const AN_HOUR: u64 = 3_600_000_000_000;

impl Personality<Role> for Doze {
    fn stopped(&mut self, kernel: &mut Kernel, _contexts: &mut Contexts<Role>, ran: &Ran) -> Result<(), Error> {
        if ran.fate() == ThreadFate::Servicing {
            let due = Instant::from_nanos(kernel.now().nanos().saturating_add(AN_HOUR));
            kernel.wait(ran.thread(), &[], WaitMode::Any, Deadline::At(due), Interruptible::No)?;
        }
        Ok(())
    }

    fn effect(&mut self, kernel: &mut Kernel, effect: Effect) -> Result<(), Error> {
        resume_or_record(kernel, effect, &mut self.exited)
    }
}

/// 手で進める時計をホストで進めると、進めた時刻までの期限を待つスレッドはすぐ起き、眠っていた worker が
/// それを実行する。仮想の 1 時間を実時間で待たない (レビュー e1a4c2c §2.6)。期限の手前まで進めても起きず、
/// 実時間の時計は手で進められない (ホストは閉じない)。
#[test]
fn advancing_a_manual_clock_wakes_the_worker_sleeping_until_then() {
    let (mut kernel, keeper) = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(1)).unwrap();
    let (process, _) = kernel.create_process(AddrWidth::Bits32, PageSize::new(4096).unwrap()).unwrap();
    let (napper, _) = kernel.create_thread(process, Start::Ready).unwrap();
    let host = Host::new(kernel, keeper, Doze::default(), Clock::manual(Instant::from_nanos(0)));
    host.with(|state| state.contexts.insert(&state.kernel, napper, Role::Napper { called: false })).unwrap().unwrap();
    thread::scope(|scope| {
        let running = {
            let host = host.clone();
            let mut duo = Duo { interrupt: host.interrupt(WorkerId::new(0)).unwrap() };
            scope.spawn(move || host.work(WorkerId::new(0), &mut duo))
        };
        host.wait_until(|state| state.kernel.thread_phase(napper) == Ok(ThreadPhase::Blocked)).unwrap();
        // worker が、貸せるスレッドの無いまま眠りに入るのを待つ。
        thread::sleep(Duration::from_millis(50));
        host.advance_clock(Instant::from_nanos(AN_HOUR - 1)).unwrap();
        thread::sleep(Duration::from_millis(20));
        let early = host.with(|state| state.kernel.thread_phase(napper)).unwrap();
        assert_eq!(early, Ok(ThreadPhase::Blocked), "期限の手前で起きた");
        host.advance_clock(Instant::from_nanos(AN_HOUR)).unwrap();
        // 状態を見るだけで、時刻は進めない (見る側が時刻を進めると、起こし忘れを隠してしまう)。
        let limit = StdInstant::now() + Duration::from_secs(2);
        let mut exited = false;
        while !exited && StdInstant::now() < limit {
            thread::sleep(Duration::from_millis(1));
            host.wait_until(|state| {
                exited = state.personality().exited.contains(&napper);
                true
            })
            .unwrap();
        }
        host.close().unwrap();
        assert_eq!(running.join().unwrap(), Ok(()));
        assert!(exited, "時計を進めても、眠っている worker が期限の来たスレッドを実行しなかった");
    });
    host.with(|state| {
        assert!(state.kernel.now() >= Instant::from_nanos(AN_HOUR));
        state.kernel.audit()
    })
    .unwrap()
    .unwrap();
    // 実時間の時計は手で進められない。ホストは閉じない。
    let (real, _, _) = support::host(1, 0, 0, Clock::elapsed());
    assert_eq!(real.advance_clock(Instant::from_nanos(AN_HOUR)), Err(HostFault::RealTimeClock));
    assert_eq!(real.with(|state| state.phase()).unwrap(), Phase::Open);
}

/// 時刻を進める権利は、その `Kernel` と一緒に渡されたものだけが使える。別の `Kernel` の権利を持つホストは、最初に
/// 期限を処理するところで `Kernel(Foreign)` の失敗に確定し、その後は Personality を呼ばない。
#[test]
fn a_host_with_another_kernels_keeper_fails_at_its_first_deadline() {
    let (kernel, _own, _) = support::one_worker_kernel(0);
    let (_other, others) = Kernel::new(InstanceId::new(9), Limits::DEFAULT).unwrap();
    let host: Host<support::Guest, support::Watch> = Host::new(kernel, others, support::Watch::default(), Clock::manual(Instant::ZERO));
    assert_eq!(host.with(|_| ()), Err(HostFault::Kernel(Error::Foreign)));
    assert_eq!(host.with(|state| state.phase()), Ok(Phase::Failed(HostFault::Kernel(Error::Foreign))));
}
