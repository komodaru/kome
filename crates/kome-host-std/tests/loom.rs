//! worker の進み方を Loom で試す。
//!
//! `scripts/ci/loom.sh`
#![cfg(loom)]

#[cfg(test)]
mod support;

use kome::{Budget, Contexts, Effect, Error, Instant, Kernel, Ran, Refusal, RunGen, Stop, WorkerId};
use kome_host_std::{Clock, Host, HostFault, Interrupt, InterruptSlot, Personality, Phase, State};
use loom::sync::Arc;
use loom::thread;

/// `workers` 個の worker が、`threads` 本のスレッドを終了まで実行する。試した進み方の全てで、
/// 行き詰まらず (取りこぼした通知は Loom が行き詰まりとして検出する)、どのスレッドも決まった
/// 回数だけ実行して終了し、検査を通る。
///
/// `preemptions` は、スレッドが自分からは止まらない場所で切り替える回数の上限。`None` なら
/// 全ての進み方を試す。
fn explore(workers: u32, threads: usize, yields: u64, preemptions: Option<usize>) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = preemptions;
    builder.check(move || {
        let (host, _, made) = support::host(workers, threads, yields, Clock::manual(Instant::from_nanos(0)));
        let running: Vec<_> = (0..workers)
            .map(|worker| {
                let host = host.clone();
                thread::spawn(move || host.work(WorkerId::new(worker), &mut support::Stepper))
            })
            .collect();
        host.wait_until(|state| state.personality().process_exited).unwrap();
        host.close().unwrap();
        for worker in running {
            assert_eq!(worker.join().unwrap(), Ok(()));
        }
        support::check(&host, &made, yields);
    });
}

#[test]
fn one_worker_and_the_waiter_never_miss_each_other() {
    explore(1, 1, 1, None);
}

#[test]
fn two_workers_share_one_thread() {
    explore(2, 1, 1, Some(7));
}

#[test]
fn two_workers_run_two_threads_to_their_ends() {
    explore(2, 2, 0, Some(7));
}

/// 眠っている worker が、外からの操作でできた仕事のために起こされる。
#[test]
fn an_idle_worker_is_woken_for_new_work() {
    loom::model(|| {
        let (host, _, made) = support::host(1, 1, 0, Clock::manual(Instant::from_nanos(0)));
        let guest = made[0];
        host.with(|state| state.kernel.suspend_thread(guest)).unwrap().unwrap();
        let running = {
            let host = host.clone();
            thread::spawn(move || host.work(WorkerId::new(0), &mut support::Stepper))
        };
        host.with(|state| state.kernel.unsuspend_thread(guest)).unwrap().unwrap();
        host.wait_until(|state| state.personality().process_exited).unwrap();
        host.close().unwrap();
        assert_eq!(running.join().unwrap(), Ok(()));
        support::check(&host, &made, 0);
    });
}

/// 仕事が最初から終わっているホストでは、誰も閉じない。どの進み方でも、worker は眠らずに戻る
/// (眠れば、起こす者がいないので Loom が行き詰まりとして検出する)。
#[test]
fn a_host_finished_from_the_start_lets_its_workers_go() {
    loom::model(|| {
        let host = support::finished_host(2, Clock::manual(Instant::from_nanos(0)));
        let running: Vec<_> = (0..2)
            .map(|worker| {
                let host = host.clone();
                thread::spawn(move || host.work(WorkerId::new(worker), &mut support::Stepper))
            })
            .collect();
        for worker in running {
            assert_eq!(worker.join().unwrap(), Ok(()));
        }
    });
}

/// 一本目のスレッドへの中断の求めは、同じ worker が次に実行する二本目を止めない。
/// 求めを立てる側と見る側の進み方を全て試す。
#[test]
fn an_interrupt_for_one_run_never_stops_the_next_thread_on_the_same_worker() {
    loom::model(|| {
        support::interrupt_names_one_run(Clock::manual(Instant::from_nanos(0)), thread::yield_now, |work| {
            let running = thread::spawn(work);
            Box::new(move || running.join().unwrap())
        });
    });
}

/// 最初の `stopped` で失敗し、失敗した後に呼ばれたら panic する Personality。
#[derive(Debug, Default)]
struct FailFirstStop {
    failed: bool,
}

impl Personality<support::Guest> for FailFirstStop {
    fn stopped(&mut self, _kernel: &mut Kernel, _contexts: &mut Contexts<support::Guest>, _ran: &Ran) -> Result<(), Error> {
        assert!(!self.failed, "失敗した Personality の stopped を呼び直した");
        self.failed = true;
        Err(Error::Refused(Refusal::NoContext))
    }

    fn effect(&mut self, _kernel: &mut Kernel, _effect: Effect) -> Result<(), Error> {
        assert!(!self.failed, "失敗した Personality の effect を呼び直した");
        Ok(())
    }
}

/// worker 二つがスレッド二本を同時に実行し、先に戻った方の `stopped` が失敗する。失敗は見つけた
/// 錠の中で確定するので、どの進み方でも、もう一方の worker が戻した実行を失敗した Personality へ
/// 渡すことは無く (渡せば Personality が panic する)、両方の worker が戻り、実行権は全て返っている
/// (レビュー d39ef85 §1.1)。錠を放してから確定する誤り (`--cfg host_fail_late`) は、この筋書きで
/// 見つかる (`scripts/ci/loom.sh`)。
#[test]
fn a_failed_personality_is_never_called_again_by_another_worker() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let (kernel, keeper, made) = support::workers_kernel(2, 2);
        let host: Host<support::Guest, FailFirstStop> = Host::new(kernel, keeper, FailFirstStop::default(), Clock::manual(Instant::from_nanos(0)));
        assert_eq!(host.workers(), 2, "worker の席の数が、Kernel の worker の上限と違う");
        host.with(|state| made.iter().for_each(|thread| { state.contexts.insert(&state.kernel, *thread, support::Guest { left: 0, steps: 0 }).unwrap(); })).unwrap();
        let running: Vec<_> = (0..2)
            .map(|worker| {
                let host = host.clone();
                thread::spawn(move || host.work(WorkerId::new(worker), &mut support::Stepper))
            })
            .collect();
        let results: Vec<_> = running.into_iter().map(|worker| worker.join().unwrap()).collect();
        let refused = HostFault::Kernel(Error::Refused(Refusal::NoContext));
        assert_eq!(results.iter().filter(|result| **result == Err(refused)).count(), 1, "{results:?}");
        host.with(|state: &mut State<support::Guest, FailFirstStop>| {
            state.kernel.audit().unwrap();
            assert_eq!((state.phase(), state.kernel.running_count()), (Phase::Failed(refused), 0));
        })
        .unwrap();
    });
}

/// 一方の worker の実行器が panic しても、ホストはその実行を kome から取り戻して `Failed` に確定し、
/// どの進み方でも両方の worker が戻り、貸した実行権は全て返るか取り戻されている (レビュー e1a4c2c
/// §2.1)。取り戻すのを抜いた誤り (`--cfg host_keep_lost_run`) は、この筋書きで見つかる
/// (`scripts/ci/loom.sh`)。
#[test]
fn a_panicking_executor_fails_the_host_and_gives_the_run_back() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let (kernel, keeper, made) = support::workers_kernel(2, 2);
        let host = Host::new(kernel, keeper, support::UntilExit::default(), Clock::manual(Instant::from_nanos(0)));
        host.with(|state| made.iter().for_each(|thread| { state.contexts.insert(&state.kernel, *thread, support::Guest { left: 0, steps: 0 }).unwrap(); })).unwrap();
        let boom = host.clone();
        let panicking = thread::spawn(move || boom.work(WorkerId::new(0), &mut support::Boom));
        let calm = host.clone();
        let stepping = thread::spawn(move || calm.work(WorkerId::new(1), &mut support::Stepper));
        let panicked = panicking.join().unwrap();
        let stepped = stepping.join().unwrap();
        host.with(|state| {
            state.kernel.audit().unwrap();
            assert_eq!(state.kernel.running_count(), 0, "panic した実行の実行権が戻っていない");
            match panicked {
                // 貸せるスレッドが無くなる前に借りられれば、実行器は panic する。
                Err(HostFault::ExecutorPanicked) => assert_eq!(state.phase(), Phase::Failed(HostFault::ExecutorPanicked)),
                // もう一方の worker が先に全てを終えれば、panic する実行器は呼ばれない。
                Ok(()) => assert!(state.personality().watch.process_exited, "panic しないまま戻ったのに仕事が残っている"),
                other => panic!("panic する worker が {other:?} で戻った"),
            }
            assert_eq!(stepped, Ok(()));
        })
        .unwrap();
    });
}

/// 一方のスレッドが前の実行、次に今の実行への中断を求める間に、もう一方のスレッドが見る口は、今の実行の
/// 実行権に対して、今の実行への求めを見た後だけ真と答える。求め終えた後は必ず真と答える。
#[test]
fn an_interrupt_asked_on_one_thread_names_only_that_run_on_another() {
    loom::model(|| {
        let (mut kernel, _keeper, _made) = support::one_worker_kernel(1);
        let worker = WorkerId::new(0);
        let earlier = kernel.grant(worker).unwrap().unwrap();
        let before: RunGen = earlier.run();
        kernel.relinquish(earlier, Stop::Yielded, Budget::new(1)).unwrap();
        let permit = kernel.grant(worker).unwrap().unwrap();
        let slot: InterruptSlot = InterruptSlot::new();
        let seen: Interrupt = slot.watch();
        assert!(!seen.requested(&permit), "何も求めていないのに求めがあると答えた");
        let now = permit.run();
        let asking = thread::spawn(move || {
            slot.ask(before);
            slot.ask(now);
            slot
        });
        // 求めの途中で見る (Loom がこの読みと二つの求めの全ての並びを試す)。一度真と見えたら、その後も真のまま。
        let midway = seen.requested(&permit);
        let slot = asking.join().unwrap();
        assert!(seen.requested(&permit) && slot.watch().requested(&permit), "求め終えた後に、今の実行への求めが見えない");
        assert!(!midway || seen.requested(&permit));
    });
}

/// 実時間の時計を二つのスレッドから読んでも、どちらのスレッドでも時刻は戻らない。
#[test]
fn an_elapsed_clock_read_from_two_threads_never_goes_back() {
    loom::model(|| {
        let clock = Arc::new(Clock::elapsed());
        let other = Arc::clone(&clock);
        let reading = thread::spawn(move || {
            let first = other.now();
            assert!(other.now() >= first, "時計が戻った");
            first
        });
        let first = clock.now();
        let theirs = reading.join().unwrap();
        assert!(clock.now() >= first && clock.now() >= theirs, "時計が戻った");
    });
}
