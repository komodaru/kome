//! カーネル全体のシナリオ試験と、検査 (`audit`) が違反を検出できることの試験。
//!
//! どの試験も、操作のたびに `audit` を通す (`ok` と `drain`)。

use alloc::collections::BTreeMap;
use crate::kernel::{Due, DueEntry};
use crate::mem::Protecting;
use crate::process::Charged;
use crate::thread::Run;
use crate::*;

const W0: WorkerId = WorkerId::new(0);
const W1: WorkerId = WorkerId::new(1);
const PAGE: u64 = 0x1000;

fn kernel_with(limits: Limits) -> Kernel {
    Kernel::new(InstanceId::new(1), limits).unwrap().0
}

fn kernel() -> Kernel {
    kernel_with(Limits::DEFAULT.with_workers(2))
}

/// 繰り返しの回数。Miri は一歩ごとの検査が千倍ほど遅いので、同じ経路を少ない回数で通す。
/// 回数そのものが意味を持つ再現 (数千回で増え続けること) は、通常の試験が全回数で確かめる。
pub(crate) fn rounds(full: usize) -> usize {
    rounds_or(full, 48)
}

/// 繰り返しの回数を、Miri の下では `miri` 回までにする。一回が重い試験 (一回に数十の操作と監査を行う) は
/// 48 回より少なく、50 回ごとに確かめる試験はその確かめを何度か通る回数にする。Miri の CI ジョブには
/// 90 分の上限があり、全ての試験の合計がそこに収まる回数を選ぶ (kome-lint の miri-rounds)。
pub(crate) fn rounds_or(full: usize, miri: usize) -> usize {
    if cfg!(miri) { full.min(miri) } else { full }
}

/// 操作を行い、検査を通してから結果を返す。
macro_rules! ok {
    ($kernel:expr, $result:expr) => {{
        let result = $result;
        $kernel.audit().unwrap();
        result.unwrap()
    }};
}

fn drain(kernel: &mut Kernel) -> Vec<Effect> {
    kernel.audit().unwrap();
    core::iter::from_fn(|| kernel.poll_effect()).collect()
}

fn process(kernel: &mut Kernel) -> (ProcessId, ObjectId) {
    let made = kernel.create_process(AddrWidth::Bits32, PageSize::new(PAGE).unwrap());
    ok!(kernel, made)
}

fn thread(kernel: &mut Kernel, process: ProcessId) -> (ThreadId, ObjectId) {
    let made = kernel.create_thread(process, Start::Ready);
    ok!(kernel, made)
}

/// 新しいプロセスのスレッド一つと、その文脈 `context` を置いた置き場。
fn one_thread_with_context(kernel: &mut Kernel, context: u32) -> (ThreadId, Contexts<u32>) {
    let (p, _) = process(kernel);
    let (t, _) = thread(kernel, p);
    let mut contexts = Contexts::new(kernel);
    contexts.insert(kernel, t, context).unwrap();
    (t, contexts)
}

/// カーネルから作った表が、リポジトリのファイル (`path` はリポジトリの根から) と同じであること。
/// `KOME_UPDATE_GOLDEN=1` のときは、先にファイルを書き直す。
pub(crate) fn golden(path: &str, made: &str) {
    let file = format!("{}/../../{path}", env!("CARGO_MANIFEST_DIR"));
    if std::env::var("KOME_UPDATE_GOLDEN").is_ok_and(|v| !v.is_empty()) {
        std::fs::write(&file, made).unwrap();
    }
    let on_disk = std::fs::read_to_string(&file).unwrap();
    assert_eq!(on_disk, made, "{path} がカーネルと違う。KOME_UPDATE_GOLDEN=1 で書き直す");
}

/// 受け付けない実行権は、理由つきで返り、状態を変えない。
fn rejected(kernel: &mut Kernel, permit: RunPermit, before: &Snapshot, error: Error) {
    assert_eq!(kernel.relinquish(permit, Stop::Trap, Budget::new(1)).map_err(|refused| refused.error()), Err(error));
    assert_eq!(*kernel, *before);
}

/// 一つのスレッドがサービス中で、待つ相手の event が一つある状態。
fn serviced_with_event() -> (Kernel, ProcessId, ThreadId, ObjectId) {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let e = event(&mut k, p);
    assert_eq!(trap(&mut k, W0), t);
    (k, p, t, e)
}

/// 二つのスレッドのうち、先に作ったほうを W0 へ貸した状態。
fn first_of_two_lent() -> (Kernel, ProcessId, ThreadId, ThreadId, RunPermit) {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (first, _) = thread(&mut k, p);
    let (second, _) = thread(&mut k, p);
    let permit = ok!(k, k.grant(W0)).unwrap();
    (k, p, first, second, permit)
}

/// 先頭の実行可能なスレッドを一度実行させ、サービス中にして返す。
fn trap(kernel: &mut Kernel, worker: WorkerId) -> ThreadId {
    let permit = ok!(kernel, kernel.grant(worker)).unwrap();
    let thread = permit.thread();
    assert_eq!(ok!(kernel, kernel.relinquish(permit, Stop::Trap, Budget::new(1))), ThreadFate::Servicing);
    thread
}

fn event(kernel: &mut Kernel, process: ProcessId) -> ObjectId {
    let made = kernel.create_object(process, SignalSpec::new(SignalMode::Keep, 1));
    ok!(kernel, made)
}

fn semaphore(kernel: &mut Kernel, process: ProcessId, initial: u64, max: u64) -> ObjectId {
    let made = kernel.create_object(process, SignalSpec::new(SignalMode::Consume, max).starting_at(initial));
    ok!(kernel, made)
}

fn wait_any(kernel: &mut Kernel, thread: ThreadId, targets: &[ObjectId]) -> WaitStart {
    let started = kernel.wait(thread, targets, WaitMode::Any, Deadline::Never, Interruptible::No);
    ok!(kernel, started)
}

fn range(start: u64, len: u64) -> GuestRange {
    GuestRange::new(GuestAddr::new(start), len).unwrap()
}

fn at(nanos: u64) -> Instant {
    Instant::from_nanos(nanos)
}

fn is_empty(kernel: &Kernel) -> bool {
    kernel.processes.len() == 0
        && kernel.threads.len() == 0
        && kernel.objects.len() == 0
        && kernel.backings.len() == 0
        && kernel.timers.len() == 0
        && kernel.ios.len() == 0
        && kernel.effects.promised() == 0
        && kernel.ready.len() == 0
        && kernel.running.is_empty()
        && kernel.due.is_empty()
        && kernel.backing_bytes == 0
}

// ---- プロセスとスレッド ----

#[test]
fn process_is_created_run_exited_and_reclaimed() {
    let mut k = kernel();
    let (p, p_exit) = process(&mut k);
    let (t, t_exit) = thread(&mut k, p);
    assert_eq!(trap(&mut k, W0), t);
    ok!(k, k.terminate_thread(t, ExitCode::new(7)));
    assert_eq!(
        drain(&mut k),
        vec![
            Effect::ObjectReclaimed { object: t_exit },
            Effect::ThreadExited { thread: t, process: p, code: ExitCode::new(7) },
            Effect::ObjectReclaimed { object: p_exit },
            Effect::ProcessExited { process: p, code: ExitCode::new(7) },
            Effect::ProcessReclaimed { process: p },
        ]
    );
    assert!(is_empty(&k), "資源が回収されていない");
    assert_eq!(k.thread_phase(t), Err(Error::Stale(Tag::Thread)));
    assert_eq!(k.process_phase(p), Err(Error::Stale(Tag::Process)));
}

#[test]
fn exit_signal_outlives_the_thread_while_someone_holds_it() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (watcher, _) = thread(&mut k, p);
    let (worker, worker_exit) = thread(&mut k, p);
    ok!(k, k.retain_object(p, worker_exit));
    assert_eq!(trap(&mut k, W0), watcher);
    assert_eq!(wait_any(&mut k, watcher, &[worker_exit]), WaitStart::Blocked);
    ok!(k, k.terminate_thread(worker, ExitCode::new(3)));
    assert_eq!(
        drain(&mut k),
        vec![
            Effect::WaitDone { thread: watcher, outcome: WaitOutcome::Signaled { index: 0 } },
            Effect::ThreadExited { thread: worker, process: p, code: ExitCode::new(3) },
        ]
    );
    assert_eq!(k.observe().signal_count(worker_exit), Ok(1));
    ok!(k, k.release_object(p, worker_exit));
    assert_eq!(drain(&mut k), vec![Effect::ObjectReclaimed { object: worker_exit }]);
}

/// 終了の通知は kome が数を決める (レビュー 38ccff8 §E1)。外から立てる・下ろす・タイマや I/O の通知先に
/// する、のどれも何も変えずに拒み、待つ者は本当の終了でだけ起きる。
#[test]
fn an_exit_signal_moves_only_with_the_exit() {
    let mut k = kernel();
    let (p, process_exit) = process(&mut k);
    let (watcher, _) = thread(&mut k, p);
    let (target, target_exit) = thread(&mut k, p);
    ok!(k, k.retain_object(p, target_exit));
    ok!(k, k.retain_object(p, process_exit));
    assert_eq!(trap(&mut k, W0), watcher);
    assert_eq!(wait_any(&mut k, watcher, &[target_exit]), WaitStart::Blocked);
    let driven = Error::Refused(Refusal::DrivenObject);
    for exit in [target_exit, process_exit] {
        let before = k.snapshot().unwrap();
        assert_eq!(k.signal(p, exit, SignalOp::Set(1)), Err(driven), "終わっていないものの終了を外から立てた");
        assert_eq!(k.signal(p, exit, SignalOp::Add(1)), Err(driven));
        assert_eq!(k.create_timer(p, exit), Err(driven), "終了の通知をタイマで立てられる");
        assert_eq!(k.prepare_io(p, IoLinks::NONE.with_notify(exit)), Err(driven), "終了の通知を I/O の完了で立てられる");
        assert_eq!(k, before);
    }
    assert_eq!(k.thread_phase(watcher), Ok(ThreadPhase::Blocked));
    ok!(k, k.terminate_thread(target, ExitCode::new(3)));
    assert_eq!(k.thread_phase(watcher), Ok(ThreadPhase::Servicing));
    // 終わったスレッドの通知は下ろせない。後から待つ者もすぐに成立する。
    assert_eq!(k.signal(p, target_exit, SignalOp::Set(0)), Err(driven), "終わったスレッドの終了の通知を下ろせた");
    assert_eq!(k.observe().signal_count(target_exit), Ok(1));
    assert_eq!(wait_any(&mut k, watcher, &[target_exit]), WaitStart::Done(WaitOutcome::Signaled { index: 0 }));
    // 終了の通知は待機の対象と I/O の対象 (固定するだけ) には使える。
    let io = ok!(k, k.prepare_io(p, IoLinks::NONE.with_target(process_exit)));
    ok!(k, k.release_io(io));
}

#[test]
fn exit_process_waits_for_running_threads_to_stop() {
    let (mut k, p, running, idle, permit) = first_of_two_lent();
    assert_eq!(permit.thread(), running);
    ok!(k, k.exit_process(p, ExitCode::new(9)));
    assert_eq!(k.process_phase(p), Ok(ProcessPhase::Exiting));
    assert_eq!(k.thread_phase(idle), Err(Error::Stale(Tag::Thread)));
    let effects = drain(&mut k);
    assert!(effects.contains(&Effect::Interrupt { worker: W0, thread: running, run: permit.run() }));
    assert!(!effects.iter().any(|e| matches!(e, Effect::ProcessExited { .. })), "実行中のスレッドが残るのに終了を通知した");
    assert_eq!(k.create_thread(p, Start::Ready), Err(Error::Refused(Refusal::ProcessExiting)));
    assert_eq!(k.exit_process(p, ExitCode::new(1)), Err(Error::Refused(Refusal::ProcessExiting)));
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Yielded, Budget::new(5))), ThreadFate::Exited(ExitCode::new(9)));
    let effects = drain(&mut k);
    assert!(effects.contains(&Effect::ProcessExited { process: p, code: ExitCode::new(9) }));
    assert!(is_empty(&k));
}

#[test]
fn threads_run_in_fifo_order_and_a_preempted_thread_goes_to_the_back() {
    let (mut k, _, a, b, first) = first_of_two_lent();
    assert_eq!(first.thread(), a);
    assert_eq!(first.budget(), Limits::DEFAULT.quantum());
    assert_eq!(ok!(k, k.relinquish(first, Stop::Yielded, Budget::new(100_003))), ThreadFate::Ready);
    assert_eq!(k.executed(a), Ok(100_003), "区切りの検査で貸した量を超えた実行量を数える");
    let second = ok!(k, k.grant(W0)).unwrap();
    assert_eq!(second.thread(), b);
    let third = ok!(k, k.grant(W1)).unwrap();
    assert_eq!(third.thread(), a);
    assert!(third.run() > second.run(), "実行の番号は Kernel の中で増え続ける");
    assert_eq!(k.grant(WorkerId::new(2)), Err(Error::Exhausted(Resource::Workers)));
    let _ = k.relinquish(second, Stop::Trap, Budget::new(0));
    let _ = k.relinquish(third, Stop::Trap, Budget::new(0));
    k.audit().unwrap();
}

/// 落とした実行権の実行を、貸した側が取り戻す (レビュー e1a4c2c §2.1、再現 K1)。
#[test]
fn an_abandoned_run_frees_its_thread_and_its_worker() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let permit = ok!(k, k.grant(W0)).unwrap();
    let (worker, run) = (permit.worker(), permit.run());
    // 中断を求めて、取り出さないまま取り戻す。終わった実行への要求はキューから外れる。
    ok!(k, k.preempt_thread(t));
    assert_eq!(k.pending_effects(), 1);
    assert_eq!(ok!(k, k.abandon_run(worker, run)), ThreadFate::Servicing);
    assert_eq!(k.pending_effects(), 0, "取り戻した実行への中断の要求が残っている");
    assert_eq!((k.thread_phase(t), k.running_count()), (Ok(ThreadPhase::Servicing), 0));
    // 元の実行権は返し済みと同じ扱いで、何も変えずに戻ってくる。
    let before = k.snapshot().unwrap();
    let refused = k.relinquish(permit, Stop::Yielded, Budget::new(0)).unwrap_err();
    assert_eq!(refused.error(), Error::Refused(Refusal::StalePermit));
    assert_eq!(k.abandon_run(worker, run), Err(Error::Refused(Refusal::NotRunning)));
    assert_eq!(k, before);
    // worker は空いたので、また借りられる。
    ok!(k, k.continue_thread(t));
    let again = ok!(k, k.grant(W0)).unwrap();
    assert_ne!(again.run(), run);
    let _ = k.relinquish(again, Stop::Trap, Budget::new(0));
}

/// 落とした実行権のスレッドに終了要求があれば、取り戻すとスレッドは終わり、プロセスも終われる。
/// 貸したままでは拒まれる写しの復元も、取り戻した後はできる (再現 K1)。
#[test]
fn an_abandoned_run_lets_the_process_exit_and_the_state_be_restored() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let permit = ok!(k, k.grant(W0)).unwrap();
    let (worker, run) = (permit.worker(), permit.run());
    drop(permit);
    ok!(k, k.terminate_thread(t, ExitCode::new(1)));
    ok!(k, k.exit_process(p, ExitCode::new(1)));
    assert_eq!(k.process_phase(p), Ok(ProcessPhase::Exiting));
    assert_eq!(k.snapshot().unwrap().restore(InstanceId::new(2)).map(|_| ()), Err(Error::Refused(Refusal::PermitsLent)));
    assert_eq!(ok!(k, k.abandon_run(worker, run)), ThreadFate::Exited(ExitCode::new(1)));
    let effects = drain(&mut k);
    assert!(effects.contains(&Effect::ThreadExited { thread: t, process: p, code: ExitCode::new(1) }), "{effects:?}");
    assert!(effects.contains(&Effect::ProcessExited { process: p, code: ExitCode::new(1) }), "{effects:?}");
    assert!(is_empty(&k));
    assert!(k.snapshot().unwrap().restore(InstanceId::new(2)).is_ok());
}

/// 取り戻すのは名指しした worker の名指しした実行だけである。違えば何も変えない。
#[test]
fn abandoning_a_run_the_worker_does_not_hold_changes_nothing() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    thread(&mut k, p);
    thread(&mut k, p);
    let first = ok!(k, k.grant(W0)).unwrap();
    let earlier = first.run();
    let _ = k.relinquish(first, Stop::Yielded, Budget::new(0));
    let current = ok!(k, k.grant(W0)).unwrap();
    let before = k.snapshot().unwrap();
    assert_eq!(k.abandon_run(W1, current.run()), Err(Error::Refused(Refusal::NotRunning)), "別の worker の実行を取り戻した");
    assert_eq!(k.abandon_run(W0, earlier), Err(Error::Refused(Refusal::StalePermit)), "終わった実行の番号で今の実行を取り戻した");
    assert_eq!(k, before);
    let _ = k.relinquish(current, Stop::Trap, Budget::new(0));
}

/// 資源を作れるだけ作っても、実行権は貸せる。中断の要求の席はスレッドを作るときに取ってある
/// (レビュー e1a4c2c §2.5、再現 K4)。
#[test]
fn creating_objects_until_the_seats_run_out_never_stops_a_grant() {
    let mut k = kernel_with(Limits::DEFAULT.with_effects(16));
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let mut made = 0u32;
    while k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)).is_ok() {
        made += 1;
    }
    assert_eq!(made, 10, "プロセス 3 席とスレッド 3 席の残り");
    for _ in 0..3 {
        let permit = ok!(k, k.grant(W0)).unwrap();
        assert_eq!(permit.thread(), t);
        ok!(k, k.preempt_thread(t));
        assert_eq!(ok!(k, k.relinquish(permit, Stop::Interrupted, Budget::new(0))), ThreadFate::Ready);
    }
    // 取り出した後の中断の要求の席も、スレッドの予約に残る。
    let permit = ok!(k, k.grant(W0)).unwrap();
    ok!(k, k.preempt_thread(t));
    assert!(matches!(k.poll_effect(), Some(Effect::Interrupt { .. })));
    assert_eq!(k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)), Err(Error::Exhausted(Resource::Effects)));
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Interrupted, Budget::new(0))), ThreadFate::Ready);
    assert!(ok!(k, k.grant(W0)).is_some());
}

#[test]
fn a_worker_holds_one_permit_and_a_thread_is_lent_once() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (_only, _) = thread(&mut k, p);
    let permit = ok!(k, k.grant(W0)).unwrap();
    assert_eq!(k.grant(W0), Err(Error::Refused(Refusal::WorkerBusy)));
    assert_eq!(ok!(k, k.grant(W1)), None, "実行中のスレッドをもう一度貸した");
    let _ = k.relinquish(permit, Stop::Trap, Budget::new(0));
}

#[test]
fn a_stale_or_foreign_permit_changes_nothing() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (_t, _) = thread(&mut k, p);
    // 同じ識別を名乗る別の状態 (識別を一意に選ぶ約束を、呼び出し側が破った場合)。
    let mut twin = kernel();
    assert_eq!(twin.instance(), k.instance());
    let (tp, _) = process(&mut twin);
    let _ = thread(&mut twin, tp);
    let first = ok!(twin, twin.grant(W0)).unwrap();
    assert_eq!(ok!(twin, twin.relinquish(first, Stop::Yielded, Budget::new(1))), ThreadFate::Ready);
    let second = ok!(twin, twin.grant(W0)).unwrap();
    // k が貸していないときに届いた実行権。
    let before = k.snapshot().unwrap();
    let idle = ok!(twin, twin.relinquish(second, Stop::Yielded, Budget::new(1)));
    assert_eq!(idle, ThreadFate::Ready);
    let third = ok!(twin, twin.grant(W0)).unwrap();
    rejected(&mut k, third, &before, Error::Refused(Refusal::StalePermit));
    // k は 1 回目の実行を貸しているので、4 回目の実行の実行権は古い。
    let mine = ok!(k, k.grant(W0)).unwrap();
    let fourth = {
        let again = ok!(twin, twin.grant(W1));
        assert_eq!(again, None, "実行中のスレッドをもう一度貸した");
        let mut late = kernel();
        let (lp, _) = process(&mut late);
        let _ = thread(&mut late, lp);
        for _ in 0..3 {
            let permit = ok!(late, late.grant(W0)).unwrap();
            assert_eq!(ok!(late, late.relinquish(permit, Stop::Yielded, Budget::new(1))), ThreadFate::Ready);
        }
        ok!(late, late.grant(W0)).unwrap()
    };
    let before = k.snapshot().unwrap();
    rejected(&mut k, fourth, &before, Error::Refused(Refusal::StalePermit));
    // 別の worker が同じ回の実行権を名乗っても受け取らない。
    let other_worker = {
        let mut late = kernel();
        let (lp, _) = process(&mut late);
        let _ = thread(&mut late, lp);
        ok!(late, late.grant(W1)).unwrap()
    };
    rejected(&mut k, other_worker, &before, Error::Refused(Refusal::StalePermit));
    let mut other = Kernel::new(InstanceId::new(2), Limits::DEFAULT).unwrap().0;
    let (op, _) = process(&mut other);
    let _ = thread(&mut other, op);
    let foreign = other.grant(W0).unwrap().unwrap();
    rejected(&mut k, foreign, &before, Error::Foreign);
    assert_eq!(ok!(k, k.relinquish(mine, Stop::Trap, Budget::new(1))), ThreadFate::Servicing);
}

#[test]
fn a_snapshot_is_restored_only_as_another_instance_with_nothing_lent() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let quiet = k.snapshot().unwrap();
    assert_eq!(quiet.instance(), k.instance());
    assert_eq!(quiet.restore(k.instance()).err(), Some(Error::Refused(Refusal::SameInstance)));
    let permit = ok!(k, k.grant(W0)).unwrap();
    let lent = k.snapshot().unwrap();
    assert_eq!(lent.restore(InstanceId::new(7)).err(), Some(Error::Refused(Refusal::PermitsLent)));
    // 復元した状態は、元の実行インスタンスの実行権を受け取らない。
    let mut restored = quiet.restore(InstanceId::new(7)).unwrap().0;
    assert_eq!(restored.instance(), InstanceId::new(7));
    let before = restored.snapshot().unwrap();
    rejected(&mut restored, permit, &before, Error::Foreign);
    // 発行済みの I/O があると復元できない。完了通知は元の実行インスタンス宛てだからである。
    let own = ok!(restored, restored.grant(W0)).unwrap();
    assert_eq!(own.thread(), t);
    assert_eq!(ok!(restored, restored.relinquish(own, Stop::Trap, Budget::new(1))), ThreadFate::Servicing);
    let io = ok!(restored, restored.prepare_io(p, IoLinks::NONE));
    let prepared = restored.snapshot().unwrap();
    assert!(prepared.restore(InstanceId::new(8)).is_ok());
    ok!(restored, restored.issue_io(io));
    let issued = restored.snapshot().unwrap();
    assert_eq!(issued.restore(InstanceId::new(8)).err(), Some(Error::Refused(Refusal::IoInFlight)));
    ok!(restored, restored.cancel_io(io));
    let cancelling = restored.snapshot().unwrap();
    assert_eq!(cancelling.restore(InstanceId::new(8)).err(), Some(Error::Refused(Refusal::IoInFlight)));
    let done = Completion::new(restored.instance(), CompletionKind::Io { io, outcome: IoOutcome::Cancelled { transferred: 0 } });
    ok!(restored, restored.complete(done));
    let settled = restored.snapshot().unwrap();
    let mut third = settled.restore(InstanceId::new(8)).unwrap().0;
    assert_eq!(third.complete(done), Err(Error::Foreign));
    assert!(third.audit().is_ok());
}

#[test]
fn a_restored_state_behaves_like_the_original() {
    // 同じ操作を、元の状態と復元した状態に与える。返答も Effect も状態も同じになる
    // (確保済みの容量も写るので、復元した状態でも実行権の貸し出しと Effect の発行が通る)。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (_t, _) = thread(&mut k, p);
    let object = ok!(k, k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)));
    let snapshot = k.snapshot().unwrap();
    let mut restored = snapshot.restore(InstanceId::new(9)).unwrap().0;
    for kernel in [&mut k, &mut restored] {
        let permit = kernel.grant(W0).unwrap().unwrap();
        assert_eq!(kernel.relinquish(permit, Stop::Trap, Budget::new(5)).ok(), Some(ThreadFate::Servicing));
        let (q, _) = process(kernel);
        let _ = thread(kernel, q);
        assert!(kernel.signal(p, object, SignalOp::Set(1)).is_ok());
        assert!(kernel.exit_process(p, ExitCode::new(3)).is_ok());
        assert!(kernel.audit().is_ok());
    }
    assert_eq!(k.census(), restored.census());
    assert_eq!(k.pending_effects(), restored.pending_effects());
    assert!(k.pending_effects() > 0);
    for at in 0..k.pending_effects() {
        assert_eq!(k.peek_effect(at), restored.peek_effect(at));
    }
    assert_eq!(k.peek_effect(k.pending_effects()), None);
    while let Some(effect) = k.poll_effect() {
        assert_eq!(restored.poll_effect(), Some(effect));
    }
    // 実行インスタンスと、復元の後に作った資源の発行元が違う。
    assert_ne!(k, restored);
    // 祖先の識別へは戻せない (祖先が発行した ID と見分けが付かなくなる)。
    let again = restored.snapshot().unwrap();
    assert_eq!(again.restore(k.instance()).err(), Some(Error::Refused(Refusal::SameInstance)));
    assert_eq!(again.restore(InstanceId::new(10)).map(|(third, _)| third.census()), Ok(restored.census()));
}

#[test]
fn suspension_combines_with_every_run_state() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (a, _) = thread(&mut k, p);
    let made = k.create_thread(p, Start::Suspended);
    let (b, _) = ok!(k, made);
    // 実行待ち + 停止: 貸さない。
    assert_eq!(ok!(k, k.suspend_thread(a)), 0);
    assert_eq!(ok!(k, k.grant(W0)), None);
    assert_eq!(ok!(k, k.unsuspend_thread(a)), 1);
    assert_eq!(k.unsuspend_thread(a), Err(Error::Refused(Refusal::NotSuspended)));
    // 実行中 + 停止: 中断を一度だけ要求し、返ってきたら貸さない。
    let permit = ok!(k, k.grant(W0)).unwrap();
    assert_eq!(ok!(k, k.suspend_thread(a)), 0);
    assert_eq!(ok!(k, k.suspend_thread(a)), 1);
    assert_eq!(drain(&mut k), vec![Effect::Interrupt { worker: W0, thread: a, run: permit.run() }]);
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Yielded, Budget::new(1))), ThreadFate::Ready);
    assert_eq!(ok!(k, k.grant(W0)), None);
    assert_eq!(ok!(k, k.unsuspend_thread(a)), 2);
    assert_eq!(ok!(k, k.unsuspend_thread(a)), 1);
    // 待機中 + 停止: 待機は確定するが、停止が解けるまで貸さない。
    let e = event(&mut k, p);
    assert_eq!(trap(&mut k, W0), a);
    assert_eq!(wait_any(&mut k, a, &[e]), WaitStart::Blocked);
    assert_eq!(ok!(k, k.suspend_thread(a)), 0);
    assert_eq!(ok!(k, k.signal(p, e, SignalOp::Set(1))), 0);
    assert_eq!(drain(&mut k), vec![Effect::WaitDone { thread: a, outcome: WaitOutcome::Signaled { index: 0 } }]);
    ok!(k, k.continue_thread(a));
    assert_eq!(ok!(k, k.grant(W0)), None);
    assert_eq!(ok!(k, k.unsuspend_thread(a)), 1);
    assert_eq!(ok!(k, k.unsuspend_thread(b)), 1);
    assert_eq!(ok!(k, k.grant(W0)).map(|permit| permit.thread()), Some(a));
    assert_eq!(k.suspend_count(b), Ok(0));
}

#[test]
fn continue_requires_a_servicing_thread() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    assert_eq!(k.continue_thread(t), Err(Error::Refused(Refusal::NotServicing)));
    assert_eq!(trap(&mut k, W0), t);
    ok!(k, k.continue_thread(t));
    assert_eq!(k.thread_phase(t), Ok(ThreadPhase::Ready));
    assert_eq!(k.process_of(t), Ok(p));
    assert_eq!(k.thread_count(p), Ok(1));
}

// ---- 資源と待機 ----

#[test]
fn a_satisfied_wait_does_not_register() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let sem = semaphore(&mut k, p, 1, 5);
    let ev = event(&mut k, p);
    ok!(k, k.signal(p, ev, SignalOp::Set(1)));
    assert_eq!(trap(&mut k, W0), t);
    assert_eq!(wait_any(&mut k, t, &[sem]), WaitStart::Done(WaitOutcome::Signaled { index: 0 }));
    assert_eq!(k.observe().signal_count(sem), Ok(0), "消費する資源の数が減っていない");
    assert_eq!(wait_any(&mut k, t, &[sem, ev]), WaitStart::Done(WaitOutcome::Signaled { index: 1 }));
    assert_eq!(k.observe().signal_count(ev), Ok(1), "消費しない資源の数が変わった");
    assert_eq!(k.thread_phase(t), Ok(ThreadPhase::Servicing));
    assert!(drain(&mut k).is_empty());
}

#[test]
fn waiters_are_woken_in_registration_order() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let threads: Vec<ThreadId> = (0..3).map(|_| thread(&mut k, p).0).collect();
    let sem = semaphore(&mut k, p, 0, 10);
    for t in &threads {
        assert_eq!(trap(&mut k, W0), *t);
        assert_eq!(wait_any(&mut k, *t, &[sem]), WaitStart::Blocked);
    }
    assert_eq!(ok!(k, k.signal(p, sem, SignalOp::Add(2))), 0);
    let expected: Vec<Effect> = threads[..2]
        .iter()
        .map(|thread| Effect::WaitDone { thread: *thread, outcome: WaitOutcome::Signaled { index: 0 } })
        .collect();
    assert_eq!(drain(&mut k), expected);
    assert_eq!(k.observe().signal_count(sem), Ok(0));
    assert_eq!(k.thread_phase(threads[2]), Ok(ThreadPhase::Blocked));
    assert_eq!(k.signal(p, sem, SignalOp::Add(11)), Err(Error::Refused(Refusal::SignalOverflow)));
    assert_eq!(k.signal(p, sem, SignalOp::Set(11)), Err(Error::Refused(Refusal::SignalOverflow)));
}

/// 一度の走査で待機列を詰める settle (レビュー 40582d5 §4) を、独立の模型と比べる。資源 3 つ (数を保つか
/// 消費するかは無作為) に、無作為な対象と「どれか」/「すべて」の待機を登録し、無作為な通知のたびに、起きた
/// 順、残った待機列の順、数、固定の数が模型と同じで、検査を通る。成立しない「すべて」の待機が先頭に残る形
/// (先頭が `WaitAll([x, y])`、後ろが `WaitAny([x])`) も必ず含める。資源を閉じて、最後の待機者が去ったときに
/// 破棄されること (`ObjectReclaimed` が全ての `WaitDone` の後) も確かめる。
#[test]
fn a_satisfied_wait_leaves_every_queue_while_blocked_ones_keep_their_order() {
    /// 模型の一つの待機。
    #[derive(Clone)]
    struct Waiting {
        all: bool,
        targets: Vec<usize>,
    }
    let mut seed = 0x5eed_u64;
    let mut next = |bound: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % bound
    };
    for round in 0..rounds_or(200, 12) {
        let mut k = kernel_with(Limits::DEFAULT.with_threads(64).with_workers(2));
        let (p, _) = process(&mut k);
        let consume: Vec<bool> = (0..3).map(|_| next(2) == 0).collect();
        let objects: Vec<ObjectId> = consume
            .iter()
            .map(|consume| {
                let mode = if *consume { SignalMode::Consume } else { SignalMode::Keep };
                let made = k.create_object(p, SignalSpec::new(mode, 4));
                ok!(k, made)
            })
            .collect();
        let mut counts = [0u64; 3];
        let mut queues: Vec<Vec<usize>> = vec![Vec::new(); 3];
        let mut waits: Vec<Option<Waiting>> = Vec::new();
        let mut threads: Vec<ThreadId> = Vec::new();
        // 先頭に成立しない「すべて」(0 と 1)、後ろに「どれか」(0) を並べる形と、無作為な形。
        let shape: Vec<Waiting> = if round % 4 == 0 {
            let half = 1 + usize::try_from(next(6)).unwrap();
            (0..half).map(|_| Waiting { all: true, targets: vec![0, 1] }).chain((0..half).map(|_| Waiting { all: false, targets: vec![0] })).collect()
        } else {
            (0..1 + next(12))
                .map(|_| {
                    let first = usize::try_from(next(3)).unwrap();
                    let mut targets = vec![first];
                    if next(2) == 0 {
                        targets.push((first + 1 + usize::try_from(next(2)).unwrap()) % 3);
                    }
                    Waiting { all: targets.len() > 1 && next(2) == 0, targets }
                })
                .collect()
        };
        for want in shape {
            let (t, _) = thread(&mut k, p);
            assert_eq!(trap(&mut k, W0), t);
            let mode = if want.all { WaitMode::All } else { WaitMode::Any };
            let targets: Vec<ObjectId> = want.targets.iter().map(|at| objects[*at]).collect();
            let started = k.wait(t, &targets, mode, Deadline::Never, Interruptible::No);
            assert_eq!(ok!(k, started), WaitStart::Blocked);
            for at in &want.targets {
                queues[*at].push(threads.len());
            }
            threads.push(t);
            waits.push(Some(want));
        }
        assert!(drain(&mut k).is_empty());
        for _ in 0..6 {
            let at = usize::try_from(next(3)).unwrap();
            let value = 1 + next(4);
            ok!(k, k.signal(p, objects[at], SignalOp::Set(value)));
            counts[at] = value;
            // 模型: 待機列を登録順に見て、数が 0 になるまで、成立した待機を確定する。
            let mut expected = Vec::new();
            let mut pos = 0;
            while pos < queues[at].len() && counts[at] > 0 {
                let who = queues[at][pos];
                let wait = waits[who].clone().unwrap();
                let outcome = if wait.all {
                    wait.targets.iter().all(|target| counts[*target] > 0).then_some(WaitOutcome::AllSignaled)
                } else {
                    wait.targets.iter().position(|target| counts[*target] > 0).map(|index| WaitOutcome::Signaled { index: u32::try_from(index).unwrap() })
                };
                match outcome {
                    Some(outcome) => {
                        let taken: Vec<usize> = match outcome {
                            WaitOutcome::Signaled { index } => vec![wait.targets[usize::try_from(index).unwrap()]],
                            WaitOutcome::AllSignaled | WaitOutcome::TimedOut | WaitOutcome::Interrupted => wait.targets.clone(),
                        };
                        for target in taken {
                            if consume[target] {
                                counts[target] -= 1;
                            }
                        }
                        for target in &wait.targets {
                            queues[*target].retain(|other| *other != who);
                        }
                        waits[who] = None;
                        expected.push(Effect::WaitDone { thread: threads[who], outcome });
                    }
                    None => pos += 1,
                }
            }
            assert_eq!(drain(&mut k), expected, "round {round}");
            for (object, queue) in objects.iter().zip(&queues) {
                let listed: Vec<ThreadId> = k.objects.get(*object).unwrap().waiters.iter().copied().collect();
                let model: Vec<ThreadId> = queue.iter().map(|who| threads[*who]).collect();
                assert_eq!(listed, model, "round {round}: 待機列の順");
                assert_eq!(k.objects.get(*object).unwrap().pins, u32::try_from(queue.len()).unwrap(), "round {round}: 固定の数");
            }
            for (object, count) in objects.iter().zip(counts) {
                assert_eq!(k.observe().signal_count(*object), Ok(count), "round {round}: 数");
            }
        }
        // 閉じた資源は、最後の待機者が去ったとき、その WaitDone の後に破棄される (他の資源の通知で去る待機者も含む)。
        let last = objects[0];
        ok!(k, k.release_object(p, last));
        for other in [objects[1], objects[2]] {
            ok!(k, k.signal(p, other, SignalOp::Set(4)));
            let effects = drain(&mut k);
            match k.objects.get(last) {
                Some(alive) => assert!(!alive.waiters.is_empty() && !effects.contains(&Effect::ObjectReclaimed { object: last }), "round {round}: 待機者が去ったのに破棄しない"),
                None => {
                    let reclaimed = effects.iter().position(|effect| *effect == Effect::ObjectReclaimed { object: last });
                    let on_last: Vec<ThreadId> = queues[0].iter().map(|who| threads[*who]).collect();
                    if let Some(reclaimed) = reclaimed {
                        let late = effects[reclaimed..].iter().any(|effect| matches!(effect, Effect::WaitDone { thread, .. } if on_last.contains(thread)));
                        assert!(!late, "round {round}: 破棄の通知が、その資源を待っていた待機の通知より前: {effects:?}");
                    }
                }
            }
        }
    }
}

/// レビュー 3d324ba §3: 成立しない WaitAll([z, y]) が z の待機列の先頭に N 本残り、後ろの N 本の
/// WaitAny([x, z]) が x の通知一回で起きる。z の列からは一本ずつ外さず、跡を数えて最後に一度だけ詰める。
/// 残る待機の登録順・固定の数・跡の印が消えること、閉じた資源が最後の待機者の WaitDone の後に破棄される
/// ことを確かめる。跡の数が待機列と食い違えば内部の障害として拒む。
#[test]
fn waking_many_waits_that_share_another_target_compacts_that_queue_once() {
    // Miri の下では一本ごとの登録と監査が重いので、本数を減らす (miri-rounds と同じ理由)。
    let n = rounds_or(48, 6);
    let mut k = kernel_with(Limits::DEFAULT.with_threads(u32::try_from(2 * n + 4).unwrap()).with_workers(2));
    let (p, _) = process(&mut k);
    let made = [SignalMode::Keep, SignalMode::Keep, SignalMode::Keep, SignalMode::Keep].map(|mode| k.create_object(p, SignalSpec::new(mode, 1)));
    let [x, y, z, lone] = made.map(|object| ok!(k, object));
    let park = |k: &mut Kernel, targets: &[ObjectId], mode: WaitMode| {
        let (t, _) = thread(k, p);
        assert_eq!(trap(k, W0), t);
        assert_eq!(ok!(k, k.wait(t, targets, mode, Deadline::Never, Interruptible::No)), WaitStart::Blocked);
        t
    };
    let heads: Vec<ThreadId> = (0..n).map(|_| park(&mut k, &[z, y], WaitMode::All)).collect();
    let tails: Vec<ThreadId> = (0..n).map(|_| park(&mut k, &[x, z], WaitMode::Any)).collect();
    // `lone` を待つのは後ろの待機だけ。閉じておくと、最後の待機者が去ったところで破棄される。
    let lonely: Vec<ThreadId> = (0..4).map(|_| park(&mut k, &[x, lone], WaitMode::Any)).collect();
    ok!(k, k.release_object(p, lone));
    assert!(drain(&mut k).is_empty());
    ok!(k, k.signal(p, x, SignalOp::Set(1)));
    let effects = drain(&mut k);
    let woken: Vec<ThreadId> = effects.iter().filter_map(|effect| {
        if let Effect::WaitDone { thread, outcome: WaitOutcome::Signaled { index: 0 } } = effect { Some(*thread) } else { None }
    }).collect();
    assert_eq!(woken, tails.iter().chain(&lonely).copied().collect::<Vec<ThreadId>>(), "登録順に起きる");
    assert_eq!(effects.last(), Some(&Effect::ObjectReclaimed { object: lone }), "破棄は全ての WaitDone の後");
    assert!(!k.objects.contains(lone));
    for (object, waiting) in [(z, &heads), (y, &heads), (x, &Vec::new())] {
        let entry = k.objects.get(object).unwrap();
        assert_eq!(entry.waiters.iter().copied().collect::<Vec<ThreadId>>(), *waiting, "残る待機は登録順のまま");
        assert_eq!(entry.pins, u32::try_from(waiting.len()).unwrap());
        assert_eq!(entry.sweep, None, "跡の印が残っている");
    }
    assert_eq!(k.audit(), Ok(()));
    // 跡の数が待機列と食い違う (跡を二つと数えたのに一つしか無い) なら、詰めずに内部の障害として拒む。
    let t = tails[0];
    assert_eq!(ok!(k, k.wait(t, &[x, z], WaitMode::All, Deadline::Never, Interruptible::No)), WaitStart::Blocked);
    let thread = k.threads.get_mut(t).unwrap();
    let Run::Blocked(wait) = core::mem::replace(&mut thread.run, Run::Servicing) else { panic!("待機していない") };
    drop(wait);
    k.objects.get_mut(z).unwrap().sweep = Some(crate::object::Sweep { stale: 2, next: None });
    assert_eq!(k.sweep_stale(Some(z)), Err(Error::Broken(Invariant::WaitOnce)));
}

#[test]
fn wait_all_takes_everything_at_once_or_nothing() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (all, _) = thread(&mut k, p);
    let (any, _) = thread(&mut k, p);
    let a = semaphore(&mut k, p, 0, 1);
    let b = semaphore(&mut k, p, 0, 1);
    assert_eq!(trap(&mut k, W0), all);
    let started = k.wait(all, &[a, b], WaitMode::All, Deadline::Never, Interruptible::No);
    assert_eq!(ok!(k, started), WaitStart::Blocked);
    assert_eq!(trap(&mut k, W0), any);
    assert_eq!(wait_any(&mut k, any, &[a]), WaitStart::Blocked);
    // a だけが成立: 「すべて」の待機は a を先に取らない。後から登録した待機が a を取る。
    ok!(k, k.signal(p, a, SignalOp::Add(1)));
    assert_eq!(drain(&mut k), vec![Effect::WaitDone { thread: any, outcome: WaitOutcome::Signaled { index: 0 } }]);
    assert_eq!(k.observe().signal_count(a), Ok(0));
    ok!(k, k.signal(p, b, SignalOp::Add(1)));
    assert!(drain(&mut k).is_empty());
    assert_eq!(k.observe().signal_count(b), Ok(1), "「すべて」の待機が一部だけを消費した");
    ok!(k, k.signal(p, a, SignalOp::Add(1)));
    assert_eq!(drain(&mut k), vec![Effect::WaitDone { thread: all, outcome: WaitOutcome::AllSignaled }]);
    assert_eq!((k.observe().signal_count(a), k.observe().signal_count(b)), (Ok(0), Ok(0)));
}

#[test]
fn wait_validates_before_changing_anything() {
    let mut k = kernel_with(Limits::DEFAULT.with_wait_targets(2));
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let a = event(&mut k, p);
    let b = event(&mut k, p);
    let c = event(&mut k, p);
    assert_eq!(
        k.wait(t, &[a], WaitMode::Any, Deadline::Never, Interruptible::No),
        Err(Error::Refused(Refusal::NotServicing))
    );
    assert_eq!(trap(&mut k, W0), t);
    let before = k.snapshot().unwrap();
    let refused = [
        (vec![a, a], Error::Refused(Refusal::DuplicateTarget)),
        (vec![a, b, c], Error::Exhausted(Resource::WaitTargets)),
    ];
    for (targets, error) in refused {
        assert_eq!(k.wait(t, &targets, WaitMode::Any, Deadline::Never, Interruptible::No), Err(error));
        assert_eq!(k, before);
    }
    ok!(k, k.release_object(p, c));
    assert_eq!(k.wait(t, &[c], WaitMode::Any, Deadline::Never, Interruptible::No), Err(Error::Stale(Tag::Object)));
}

#[test]
fn a_closed_object_lives_until_its_waiters_leave() {
    let (mut k, p, t, e) = serviced_with_event();
    let started = k.wait(t, &[e], WaitMode::Any, Deadline::Never, Interruptible::Yes);
    assert_eq!(ok!(k, started), WaitStart::Blocked);
    ok!(k, k.release_object(p, e));
    assert_eq!(k.release_object(p, e), Err(Error::Refused(Refusal::NotHeld)));
    assert!(drain(&mut k).is_empty(), "待機が残っているのに資源を破棄した");
    ok!(k, k.interrupt_wait(t));
    assert_eq!(drain(&mut k), vec![Effect::ObjectReclaimed { object: e }]);
    assert_eq!(k.thread_phase(t), Ok(ThreadPhase::Servicing));
    assert_eq!(k.interrupt_wait(t), Err(Error::Refused(Refusal::NotWaiting)));
}

/// 待っている間に保持を外した資源 (別のプロセスの終了の通知) は、通知で最後の待機が成立し、通知した側
/// (終わるプロセス) が固定を外したところで破棄する。settle は待機の固定をまとめて外すが、通知した側の固定が
/// 残るので settle の中では破棄しない。破棄の通知は待機の結果の通知より後に出る。
#[test]
fn a_released_object_is_reclaimed_when_its_last_waiter_is_woken() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (watcher, _) = thread(&mut k, p);
    let (other, target_exit) = process(&mut k);
    let (target, _) = thread(&mut k, other);
    ok!(k, k.retain_object(p, target_exit));
    assert_eq!(trap(&mut k, W0), watcher);
    assert_eq!(wait_any(&mut k, watcher, &[target_exit]), WaitStart::Blocked);
    ok!(k, k.release_object(p, target_exit));
    drain(&mut k);
    ok!(k, k.terminate_thread(target, ExitCode::new(3)));
    let effects = drain(&mut k);
    let done = effects.iter().position(|effect| matches!(effect, Effect::WaitDone { thread, .. } if *thread == watcher));
    let reclaimed = effects.iter().position(|effect| *effect == Effect::ObjectReclaimed { object: target_exit });
    assert!(matches!((done, reclaimed), (Some(done), Some(reclaimed)) if done < reclaimed), "{effects:?}");
    assert_eq!(k.observe().signal_count(target_exit), Err(Error::Stale(Tag::Object)));
    k.audit().unwrap();
}

/// 待機の対象の列は、スレッドが持つ容量を使い回す。二度目からの待機は、対象の列のために確保しない。
#[test]
fn a_thread_reuses_the_room_of_its_earlier_wait() {
    let (mut k, p, t, e) = serviced_with_event();
    let other = event(&mut k, p);
    let room = |k: &Kernel| k.threads.get(t).map(|entry| (entry.spare.len(), entry.spare.capacity()));
    assert_eq!(room(&k), Some((0, 0)));
    // 起こされて終わる待機。
    assert_eq!(k.wait(t, &[e, other], WaitMode::Any, Deadline::Never, Interruptible::Yes), Ok(WaitStart::Blocked));
    assert_eq!(room(&k), Some((0, 0)), "待っている間は、列は待機が持つ");
    k.signal(p, e, SignalOp::Add(1)).unwrap();
    let kept = room(&k).unwrap();
    assert!(kept.0 == 0 && kept.1 >= 2, "終わった待機の列が、空になって残っていない: {kept:?}");
    k.signal(p, e, SignalOp::Set(0)).unwrap();
    // 中断で終わる待機。同じ容量のまま使い回す。
    assert_eq!(k.wait(t, &[other, e], WaitMode::All, Deadline::Never, Interruptible::Yes), Ok(WaitStart::Blocked));
    k.interrupt_wait(t).unwrap();
    assert_eq!(room(&k), Some(kept));
    // 残した容量は、状態の一部ではない (写しどうしは等しい)。
    let copy = k.snapshot().unwrap();
    assert_eq!(copy, k.snapshot().unwrap());
    k.audit().unwrap();
}

#[test]
fn only_interruptible_waits_are_interrupted() {
    let (mut k, _, t, e) = serviced_with_event();
    assert_eq!(wait_any(&mut k, t, &[e]), WaitStart::Blocked);
    assert_eq!(k.interrupt_wait(t), Err(Error::Refused(Refusal::NotInterruptible)));
    assert_eq!(k.thread_phase(t), Ok(ThreadPhase::Blocked));
}

#[test]
fn terminating_a_blocked_thread_removes_its_wait() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (keeper, _) = thread(&mut k, p);
    let (t, _) = thread(&mut k, p);
    let e = event(&mut k, p);
    let _ = keeper;
    assert_eq!(trap(&mut k, W0), keeper);
    assert_eq!(trap(&mut k, W0), t);
    let started = k.wait(t, &[e], WaitMode::Any, Deadline::At(at(50)), Interruptible::No);
    assert_eq!(ok!(k, started), WaitStart::Blocked);
    ok!(k, k.terminate_thread(t, ExitCode::new(0)));
    assert_eq!(k.next_deadline(), None);
    ok!(k, k.signal(p, e, SignalOp::Set(1)));
    let effects = drain(&mut k);
    assert!(!effects.iter().any(|e| matches!(e, Effect::WaitDone { .. })), "終了したスレッドの待機が確定した");
}

#[test]
fn spec_must_be_consistent() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    for spec in [SignalSpec::new(SignalMode::Keep, 0), SignalSpec::new(SignalMode::Consume, 2).starting_at(3)] {
        assert_eq!(k.create_object(p, spec), Err(Error::Refused(Refusal::BadSignalSpec)));
    }
}

// ---- 時刻とタイマ ----

/// 時刻を進めるのは、その `Kernel` と一緒に渡された権利だけである。別の `Kernel` の権利と、写しの元の権利は
/// `Foreign` で拒まれ、何も変えない (`Kernel` を借りただけの者が進められないことは、型が拒む: `Timekeeper` の
/// compile_fail 試験)。
#[test]
fn only_the_keeper_of_a_kernel_moves_its_time() {
    let (mut k, mut keeper) = Kernel::new(InstanceId::new(1), Limits::DEFAULT).unwrap();
    let (mut other, mut others) = Kernel::new(InstanceId::new(2), Limits::DEFAULT).unwrap();
    assert_eq!(keeper.instance(), k.instance());
    assert_eq!(others.advance(&mut k, at(5)), Err(Error::Foreign));
    assert_eq!(keeper.advance(&mut other, at(5)), Err(Error::Foreign));
    assert_eq!((k.now(), other.now()), (at(0), at(0)));
    assert!(!keeper.advance(&mut k, at(5)).unwrap().more());
    assert_eq!(k.now(), at(5));
    let (mut copy, mut copied) = k.snapshot().unwrap().restore(InstanceId::new(3)).unwrap();
    assert_eq!(copied.instance(), copy.instance());
    assert_eq!(keeper.advance(&mut copy, at(6)), Err(Error::Foreign));
    assert_eq!(copy.now(), at(5));
    assert!(!copied.advance(&mut copy, at(6)).unwrap().more());
    assert_eq!(copy.now(), at(6));
    k.audit().unwrap();
    copy.audit().unwrap();
}

#[test]
fn a_wait_times_out_exactly_once_at_its_deadline() {
    let (mut k, p, t, e) = serviced_with_event();
    let poll = k.wait(t, &[e], WaitMode::Any, Deadline::At(at(0)), Interruptible::No);
    assert_eq!(ok!(k, poll), WaitStart::Done(WaitOutcome::TimedOut));
    let started = k.wait(t, &[e], WaitMode::Any, Deadline::At(at(100)), Interruptible::No);
    assert_eq!(ok!(k, started), WaitStart::Blocked);
    assert_eq!(k.next_deadline(), Some(at(100)));
    assert_eq!(ok!(k, k.advance(at(99))).fired(), 0);
    assert_eq!(ok!(k, k.advance(at(100))).fired(), 1);
    assert_eq!(drain(&mut k), vec![Effect::WaitDone { thread: t, outcome: WaitOutcome::TimedOut }]);
    // 時間切れの後に来た通知は、確定済みの待機を変えない。
    ok!(k, k.signal(p, e, SignalOp::Set(1)));
    assert!(drain(&mut k).is_empty());
    assert_eq!(k.advance(at(99)), Err(Error::Refused(Refusal::TimeReversed)));
    assert_eq!(k.now(), at(100));
}

#[test]
fn a_pure_sleep_ends_only_by_time() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    assert_eq!(trap(&mut k, W0), t);
    for mode in [WaitMode::Any, WaitMode::All] {
        let started = k.wait(t, &[], mode, Deadline::At(at(k.now().nanos() + 10)), Interruptible::No);
        assert_eq!(ok!(k, started), WaitStart::Blocked, "対象の無い待機が成立した");
        let to = k.next_deadline().unwrap();
        assert_eq!(ok!(k, k.advance(to)).fired(), 1);
        assert_eq!(drain(&mut k), vec![Effect::WaitDone { thread: t, outcome: WaitOutcome::TimedOut }]);
    }
}

#[test]
fn same_instant_deadlines_fire_in_registration_order() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (first, _) = thread(&mut k, p);
    let (second, _) = thread(&mut k, p);
    let sem = semaphore(&mut k, p, 0, 1);
    // 1 番目: 時刻 10 に時間切れ。2 番目: 時刻 10 に sem を増やすタイマ。3 番目: sem を待ち、時刻 10 に時間切れ。
    assert_eq!(trap(&mut k, W0), first);
    let started = k.wait(first, &[sem], WaitMode::Any, Deadline::At(at(10)), Interruptible::No);
    assert_eq!(ok!(k, started), WaitStart::Blocked);
    let timer = ok!(k, k.create_timer(p, sem));
    ok!(k, k.arm_timer(timer, at(10), None));
    assert_eq!(trap(&mut k, W0), second);
    let started = k.wait(second, &[sem], WaitMode::Any, Deadline::At(at(10)), Interruptible::No);
    assert_eq!(ok!(k, started), WaitStart::Blocked);
    assert_eq!(ok!(k, k.advance(at(10))).fired(), 2, "タイマで起きた待機の期限まで処理した");
    assert_eq!(
        drain(&mut k),
        vec![
            Effect::WaitDone { thread: first, outcome: WaitOutcome::TimedOut },
            Effect::WaitDone { thread: second, outcome: WaitOutcome::Signaled { index: 0 } },
        ]
    );
}

#[test]
fn periodic_timer_refires_and_stops_when_disarmed() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let sem = semaphore(&mut k, p, 0, 100);
    let timer = ok!(k, k.create_timer(p, sem));
    let min = Limits::DEFAULT.min_period();
    let period = min.get();
    assert_eq!(
        k.arm_timer(timer, at(5), Period::new(Duration::from_nanos(period.nanos() - 1))),
        Err(Error::Refused(Refusal::PeriodTooShort))
    );
    ok!(k, k.arm_timer(timer, at(5), Some(min)));
    assert_eq!(ok!(k, k.advance(at(5 + 2 * period.nanos()))).fired(), 3);
    assert_eq!(k.observe().signal_count(sem), Ok(3));
    assert_eq!(k.next_deadline(), Some(at(5 + 3 * period.nanos())));
    // 置き換え: 古い期限は残らない。
    ok!(k, k.arm_timer(timer, at(k.now().nanos() + 1), None));
    assert_eq!(k.next_deadline(), Some(at(k.now().nanos() + 1)));
    assert!(ok!(k, k.disarm_timer(timer)));
    assert!(!ok!(k, k.disarm_timer(timer)));
    assert_eq!(k.next_deadline(), None);
    ok!(k, k.release_object(p, sem));
    assert!(drain(&mut k).is_empty(), "タイマが使っている資源を破棄した");
    ok!(k, k.drop_timer(timer));
    assert_eq!(drain(&mut k), vec![Effect::ObjectReclaimed { object: sem }]);
    assert_eq!(k.drop_timer(timer), Err(Error::Stale(Tag::Timer)));
}

#[test]
fn a_timer_set_in_the_past_fires_at_the_current_time() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let e = event(&mut k, p);
    let timer = ok!(k, k.create_timer(p, e));
    assert!(!ok!(k, k.advance(at(1000))).more());
    ok!(k, k.arm_timer(timer, at(10), None));
    assert_eq!(ok!(k, k.advance(at(1000))).fired(), 1);
    assert_eq!(k.now(), at(1000));
    assert_eq!(k.observe().signal_count(e), Ok(1));
}

#[test]
fn a_period_that_leaves_the_time_range_stops_the_timer() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let e = event(&mut k, p);
    let timer = ok!(k, k.create_timer(p, e));
    ok!(k, k.arm_timer(timer, at(u64::MAX - 5), Some(Limits::DEFAULT.min_period())));
    assert_eq!(ok!(k, k.advance(at(u64::MAX))).fired(), 1);
    assert_eq!(k.next_deadline(), None);
    assert!(!ok!(k, k.disarm_timer(timer)));
}

// ---- I/O ----

/// 準備して発行し、通知先を待つスレッドを用意する。
fn issued_io(k: &mut Kernel) -> (ProcessId, ThreadId, ObjectId, IoId) {
    let (p, _) = process(k);
    let (t, _) = thread(k, p);
    let done = event(k, p);
    let io = ok!(k, k.prepare_io(p, IoLinks::NONE.with_notify(done)));
    ok!(k, k.issue_io(io));
    assert_eq!(drain(k), vec![Effect::IoSubmit { io }]);
    assert_eq!(trap(k, W0), t);
    assert_eq!(wait_any(k, t, &[done]), WaitStart::Blocked);
    (p, t, done, io)
}

fn completion(k: &Kernel, io: IoId, outcome: IoOutcome) -> Completion {
    Completion::new(k.instance(), CompletionKind::Io { io, outcome })
}

const DONE: IoOutcome = IoOutcome::Done { transferred: 12 };

#[test]
fn completion_wakes_the_waiter_only_after_publication() {
    let mut k = kernel();
    let (_p, t, done, io) = issued_io(&mut k);
    assert_eq!(ok!(k, k.complete(completion(&k, io, DONE))), IoSettled::Held(DONE));
    assert_eq!(k.io_phase(io), Ok(IoPhase::Settled));
    assert!(drain(&mut k).is_empty(), "出力を公開する前に待機を解除した");
    assert_eq!(k.observe().signal_count(done), Ok(0));
    assert_eq!(ok!(k, k.publish_io(io)), DONE);
    assert_eq!(drain(&mut k), vec![Effect::WaitDone { thread: t, outcome: WaitOutcome::Signaled { index: 0 } }]);
    assert_eq!(k.publish_io(io), Err(Error::Refused(Refusal::IoNotPublishable)));
    assert_eq!(k.io_outcome(io), Ok(Some(DONE)));
    ok!(k, k.release_io(io));
    assert_eq!(k.io_phase(io), Err(Error::Stale(Tag::Io)));
}

#[test]
fn a_second_or_late_or_foreign_completion_changes_nothing() {
    let mut k = kernel();
    let (_p, _t, _done, io) = issued_io(&mut k);
    let foreign = Completion::new(InstanceId::new(99), CompletionKind::Io { io, outcome: DONE });
    let before = k.snapshot().unwrap();
    assert_eq!(k.complete(foreign), Err(Error::Foreign));
    assert_eq!(k, before);
    ok!(k, k.complete(completion(&k, io, DONE)));
    let before = k.snapshot().unwrap();
    let again = completion(&k, io, IoOutcome::Failed { error: HostError::new(5), transferred: 0 });
    assert_eq!(k.complete(again), Err(Error::Refused(Refusal::IoSettled)), "終端済みの I/O が再度終端した");
    assert_eq!(k, before);
    assert_eq!(k.io_outcome(io), Ok(Some(DONE)));
    ok!(k, k.release_io(io));
    let before = k.snapshot().unwrap();
    assert_eq!(k.complete(completion(&k, io, DONE)), Err(Error::Stale(Tag::Io)));
    assert_eq!(k, before);
}

#[test]
fn cancel_is_a_request_and_the_host_decides_the_outcome() {
    for outcome in [DONE, IoOutcome::Cancelled { transferred: 3 }] {
        let mut k = kernel();
        let (_p, _t, _done, io) = issued_io(&mut k);
        assert_eq!(ok!(k, k.cancel_io(io)), CancelReply::Requested);
        assert_eq!(ok!(k, k.cancel_io(io)), CancelReply::AlreadyRequested);
        assert_eq!(drain(&mut k), vec![Effect::IoCancel { io }], "取消の要求は一度だけ出す");
        assert_eq!(k.io_phase(io), Ok(IoPhase::CancelRequested));
        assert_eq!(k.io_outcome(io), Ok(None));
        assert_eq!(k.release_io(io), Err(Error::Refused(Refusal::IoInFlight)), "取消を要求しただけで回収した");
        assert_eq!(ok!(k, k.complete(completion(&k, io, outcome))), IoSettled::Held(outcome));
        assert_eq!(k.cancel_io(io), Err(Error::Refused(Refusal::IoSettled)));
    }
}

#[test]
fn cancelling_before_issue_never_reaches_the_host() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let io = ok!(k, k.prepare_io(p, IoLinks::NONE));
    assert_eq!(k.complete(completion(&k, io, DONE)), Err(Error::Refused(Refusal::IoNotIssued)));
    assert_eq!(ok!(k, k.cancel_io(io)), CancelReply::Withdrawn);
    assert_eq!(k.io_outcome(io), Ok(Some(IoOutcome::Cancelled { transferred: 0 })));
    assert_eq!(k.issue_io(io), Err(Error::Refused(Refusal::IoSettled)));
    assert!(drain(&mut k).is_empty());
    ok!(k, k.release_io(io));
    let fresh = ok!(k, k.prepare_io(p, IoLinks::NONE));
    ok!(k, k.issue_io(fresh));
    assert_eq!(k.issue_io(fresh), Err(Error::Refused(Refusal::IoAlreadyIssued)));
    assert_eq!(k.release_io(fresh), Err(Error::Refused(Refusal::IoInFlight)));
}

#[test]
fn io_keeps_its_target_and_notify_alive() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let file = event(&mut k, p);
    let both = ok!(k, k.prepare_io(p, IoLinks::NONE.with_target(file).with_notify(file)));
    ok!(k, k.release_object(p, file));
    assert!(drain(&mut k).is_empty(), "未完了 I/O の対象を破棄した");
    ok!(k, k.release_io(both));
    assert_eq!(drain(&mut k), vec![Effect::ObjectReclaimed { object: file }]);
}

#[test]
fn process_exit_drains_in_flight_io_before_reclaim() {
    let mut k = kernel();
    let (p, t, done, io) = issued_io(&mut k);
    let prepared = ok!(k, k.prepare_io(p, IoLinks::NONE));
    ok!(k, k.exit_process(p, ExitCode::new(1)));
    let effects = drain(&mut k);
    assert!(effects.contains(&Effect::IoCancel { io }));
    assert!(effects.contains(&Effect::ProcessExited { process: p, code: ExitCode::new(1) }));
    assert!(!effects.contains(&Effect::ObjectReclaimed { object: done }), "未完了 I/O の通知先を破棄した");
    assert!(!effects.contains(&Effect::ProcessReclaimed { process: p }), "未完了 I/O が残るのに回収した");
    assert_eq!(k.process_phase(p), Ok(ProcessPhase::Draining));
    assert_eq!(k.io_phase(prepared), Err(Error::Stale(Tag::Io)));
    assert_eq!(k.thread_phase(t), Err(Error::Stale(Tag::Thread)));
    assert_eq!(k.prepare_io(p, IoLinks::NONE), Err(Error::Refused(Refusal::ProcessExiting)));
    // 取消を要求しても、正常完了が返ることがある。受け取るゲストはもういない。
    assert_eq!(ok!(k, k.complete(completion(&k, io, DONE))), IoSettled::Orphaned(DONE));
    assert_eq!(
        drain(&mut k),
        vec![Effect::ObjectReclaimed { object: done }, Effect::ProcessReclaimed { process: p }]
    );
    assert!(is_empty(&k));
}

#[test]
fn a_full_effect_queue_refuses_before_accepting() {
    // プロセス 3 席 + スレッド 3 席 (中断の要求を含む) + I/O 2 席 = 8 席。
    let mut k = kernel_with(Limits::DEFAULT.with_effects(8));
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let io = ok!(k, k.prepare_io(p, IoLinks::NONE));
    let before = k.snapshot().unwrap();
    assert_eq!(k.prepare_io(p, IoLinks::NONE), Err(Error::Exhausted(Resource::Effects)));
    assert_eq!(k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)), Err(Error::Exhausted(Resource::Effects)));
    assert_eq!(k.create_thread(p, Start::Ready), Err(Error::Exhausted(Resource::Effects)));
    assert_eq!(k, before);
    // 中断の要求の席はスレッドを作るときに取ってあるので、席が満杯でも貸せて、中断も求められる
    // (レビュー e1a4c2c §2.5)。返した実行への取り出されていない要求は、キューから外れる。
    let permit = ok!(k, k.grant(W0)).unwrap();
    ok!(k, k.preempt_thread(t));
    assert_eq!(k.pending_effects(), 1);
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Interrupted, Budget::new(0))), ThreadFate::Ready);
    assert_eq!(k.pending_effects(), 0, "終わった実行への中断の要求が残っている");
    // 受理済みの操作の Effect は、満杯でも出せる。
    ok!(k, k.issue_io(io));
    ok!(k, k.cancel_io(io));
    ok!(k, k.terminate_thread(t, ExitCode::new(0)));
    let effects = drain(&mut k);
    assert_eq!(effects.len(), 6, "{effects:?}");
    assert!(effects.contains(&Effect::IoSubmit { io }) && effects.contains(&Effect::IoCancel { io }));
    assert_eq!(ok!(k, k.complete(completion(&k, io, DONE))), IoSettled::Orphaned(DONE));
    assert_eq!(drain(&mut k), vec![Effect::ProcessReclaimed { process: p }]);
}

// ---- メモリ ----

fn backed(backing: BackingId, offset: u64) -> MapSource {
    MapSource::Backing { backing, offset: BackingOffset::new(offset) }
}

fn read(k: &Kernel, p: ProcessId, start: u64, len: u64) -> Result<Span, MemFault> {
    k.translate(p, range(start, len), Access::Read).unwrap()
}

#[test]
fn translate_follows_mappings_and_reports_the_first_fault() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let a = ok!(k, k.create_backing(p, 4 * PAGE));
    let b = ok!(k, k.create_backing(p, PAGE));
    ok!(k, k.map(p, range(0x10000, 2 * PAGE), backed(a, PAGE), Prot::READ_WRITE));
    ok!(k, k.map(p, range(0x12000, PAGE), backed(b, 0), Prot::READ));
    ok!(k, k.map(p, range(0x13000, PAGE), MapSource::Reserved, Prot::READ_WRITE));
    let span = read(&k, p, 0x10ff8, 0x2000).unwrap();
    assert_eq!((span.backing(), span.offset().get(), span.bytes()), (a, PAGE + 0xff8, 0x1008), "境界をまたぐ区間");
    let span = read(&k, p, 0x12000, 0x2000).unwrap();
    assert_eq!((span.backing(), span.offset().get(), span.bytes()), (b, 0, PAGE));
    let fault = |access, addr| k.translate(p, range(addr, 1), access).unwrap().unwrap_err();
    assert_eq!(fault(Access::Write, 0x12fff).kind(), MemFaultKind::Denied);
    assert_eq!(fault(Access::Execute, 0x10000).kind(), MemFaultKind::Denied);
    assert_eq!(fault(Access::Read, 0x13000).kind(), MemFaultKind::Reserved);
    assert_eq!(fault(Access::Read, 0x14000).kind(), MemFaultKind::Unmapped);
    assert_eq!(fault(Access::Read, 0xffff).addr(), GuestAddr::new(0xffff));
    let info = k.mapping_at(p, GuestAddr::new(0x13800)).unwrap().unwrap();
    assert_eq!((info.range(), info.prot(), info.source()), (range(0x13000, PAGE), Prot::NONE, MapSource::Reserved));
    assert_eq!(k.mapping_at(p, GuestAddr::new(0)), Ok(None));
}

#[test]
fn map_refuses_bad_placements_without_changing_state() {
    let mut k = kernel_with(Limits::DEFAULT.with_mappings(2).with_backing_bytes(8 * PAGE));
    let (p, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, 2 * PAGE));
    ok!(k, k.map(p, range(0x2000, 2 * PAGE), backed(b, 0), Prot::READ));
    let before = k.snapshot().unwrap();
    let rw = Prot::READ_WRITE;
    let refused = [
        (range(0x3000, PAGE), MapSource::Reserved, Refusal::Overlap),
        (range(0x1000, 2 * PAGE), MapSource::Reserved, Refusal::Overlap),
        (range(0x4800, PAGE), MapSource::Reserved, Refusal::Misaligned),
        (range(0x5000, PAGE + 1), MapSource::Reserved, Refusal::Misaligned),
        (range(0x5000, PAGE), backed(b, 0x800), Refusal::Misaligned),
        (range(0x5000, 2 * PAGE), backed(b, PAGE), Refusal::BeyondBacking),
        (range(0x5000, PAGE), backed(b, 2 * PAGE), Refusal::BeyondBacking),
        (range(0xffff_f000, 2 * PAGE), MapSource::Reserved, Refusal::OutOfSpace),
    ];
    for (place, source, refusal) in refused {
        assert_eq!(k.map(p, place, source, rw), Err(Error::Refused(refusal)), "{place:?}");
        assert_eq!(k, before);
    }
    ok!(k, k.map(p, range(0xffff_f000, PAGE), MapSource::Reserved, rw));
    assert_eq!(k.map(p, range(0x8000, PAGE), MapSource::Reserved, rw), Err(Error::Exhausted(Resource::Mappings)));
    assert_eq!(k.create_backing(p, 0), Err(Error::Refused(Refusal::EmptyBacking)));
    assert_eq!(k.create_backing(p, 6 * PAGE + 1), Err(Error::Exhausted(Resource::BackingBytes)));
    assert_eq!(k.observe().backing_len(b), Ok(2 * PAGE));
}

#[test]
fn unmap_splits_and_keeps_offsets() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, 8 * PAGE));
    ok!(k, k.map(p, range(0x10000, 8 * PAGE), backed(b, 0), Prot::READ));
    let generation = k.map_generation(p).unwrap();
    assert_eq!(ok!(k, k.unmap(p, range(0x12000, 2 * PAGE))), 2 * PAGE);
    assert!(k.map_generation(p).unwrap() > generation);
    assert_eq!(k.mapping_count(p), Ok(2));
    assert_eq!(read(&k, p, 0x11fff, 2).unwrap().bytes(), 1);
    assert_eq!(read(&k, p, 0x12000, 1).unwrap_err().kind(), MemFaultKind::Unmapped);
    assert_eq!(read(&k, p, 0x14000, 1).unwrap().offset().get(), 4 * PAGE, "分割した後ろ側の位置がずれた");
    // 端をまたぐ範囲: 左右を削り、間のマッピングは無いまま。
    assert_eq!(ok!(k, k.unmap(p, range(0x11000, 4 * PAGE))), 2 * PAGE);
    assert_eq!(read(&k, p, 0x10000, 0x10000).unwrap().bytes(), PAGE);
    assert_eq!(read(&k, p, 0x15000, 1).unwrap().offset().get(), 5 * PAGE);
    let before = k.snapshot().unwrap();
    assert_eq!(k.unmap(p, range(0x40000, PAGE)), Ok(0));
    assert_eq!(k, before, "何も外さない unmap が状態を変えた");
    assert_eq!(ok!(k, k.unmap(p, range(0, 0x1_0000_0000))), 4 * PAGE);
    assert_eq!(k.mapping_count(p), Ok(0));
    assert!(drain(&mut k).is_empty(), "保持が残る実体を解放した");
    ok!(k, k.release_backing(p, b));
    assert_eq!(drain(&mut k), vec![Effect::BackingReclaimed { backing: b }]);
}

#[test]
fn a_mapped_backing_outlives_its_last_hold() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, PAGE));
    ok!(k, k.retain_backing(q, b));
    // 同じ実体を二つの範囲と二つのプロセスへ見せる (別名)。
    ok!(k, k.map(p, range(0x1000, PAGE), backed(b, 0), Prot::READ_WRITE));
    ok!(k, k.map(p, range(0x5000, PAGE), backed(b, 0), Prot::READ));
    ok!(k, k.map(q, range(0x9000, PAGE), backed(b, 0), Prot::READ));
    ok!(k, k.release_backing(p, b));
    ok!(k, k.release_backing(q, b));
    assert_eq!(k.release_backing(q, b), Err(Error::Refused(Refusal::NotHeld)));
    ok!(k, k.unmap(p, range(0x1000, PAGE)));
    ok!(k, k.unmap(q, range(0x9000, PAGE)));
    assert!(drain(&mut k).is_empty(), "マッピングが残る実体を解放した");
    assert_eq!(read(&k, p, 0x5000, 1).unwrap().backing(), b);
    ok!(k, k.unmap(p, range(0x5000, PAGE)));
    assert_eq!(drain(&mut k), vec![Effect::BackingReclaimed { backing: b }]);
    assert_eq!(k.observe().backing_len(b), Err(Error::Stale(Tag::Backing)));
}

#[test]
fn protect_needs_full_coverage_and_splits_at_both_ends() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, 8 * PAGE));
    ok!(k, k.map(p, range(0x10000, 4 * PAGE), backed(b, 0), Prot::READ_WRITE));
    ok!(k, k.map(p, range(0x14000, PAGE), backed(b, 4 * PAGE), Prot::READ_WRITE));
    ok!(k, k.map(p, range(0x16000, PAGE), MapSource::Reserved, Prot::NONE));
    let before = k.snapshot().unwrap();
    assert_eq!(k.protect(p, range(0x14000, 2 * PAGE), Prot::READ), Err(Error::Refused(Refusal::NotMapped)));
    assert_eq!(k.protect(p, range(0xf000, 2 * PAGE), Prot::READ), Err(Error::Refused(Refusal::NotMapped)));
    assert_eq!(k.protect(p, range(0x16000, PAGE), Prot::READ), Err(Error::Refused(Refusal::NotBacked)));
    assert_eq!(k, before);
    // 一つのマッピングの内側: 三つに分かれる。
    ok!(k, k.protect(p, range(0x11000, PAGE), Prot::READ));
    assert_eq!(k.mapping_count(p), Ok(5));
    let write = |addr| k.translate(p, range(addr, 1), Access::Write).unwrap();
    assert!(write(0x10fff).is_ok() && write(0x12000).is_ok());
    assert_eq!(write(0x11000).unwrap_err().kind(), MemFaultKind::Denied);
    assert_eq!(read(&k, p, 0x11000, 1).unwrap().offset().get(), PAGE);
    assert_eq!(read(&k, p, 0x12000, 1).unwrap().offset().get(), 2 * PAGE);
    // 二つのマッピングにまたがる範囲。
    // 変更の後、二つの部分は同じ権限で同じ実体の続きなので、一つの項目になる。
    ok!(k, k.protect(p, range(0x13000, 2 * PAGE), Prot::NONE));
    assert_eq!(k.mapping_count(p), Ok(5));
    assert_eq!(k.mapping_at(p, GuestAddr::new(0x14000)).unwrap().map(|m| m.range()), Some(range(0x13000, 2 * PAGE)));
    assert_eq!(read(&k, p, 0x12000, 3 * PAGE).unwrap().bytes(), PAGE);
    assert_eq!(read(&k, p, 0x13000, 1).unwrap_err().kind(), MemFaultKind::Denied);
    assert_eq!(read(&k, p, 0x14fff, 1).unwrap_err().kind(), MemFaultKind::Denied);
    assert!(read(&k, p, 0x12fff, 1).is_ok());
}

#[test]
fn find_free_returns_the_lowest_aligned_gap() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    ok!(k, k.map(p, range(0x10000, PAGE), MapSource::Reserved, Prot::NONE));
    ok!(k, k.map(p, range(0x12000, PAGE), MapSource::Reserved, Prot::NONE));
    let page = PageSize::new(PAGE).unwrap();
    let big = PageSize::new(0x10000).unwrap();
    let all = range(0x10000, 0xffff_0000);
    let find = |len, align, within| k.find_free(p, len, align, within).unwrap().map(GuestAddr::get);
    assert_eq!(find(PAGE, page, all), Some(0x11000));
    assert_eq!(find(2 * PAGE, page, all), Some(0x13000));
    assert_eq!(find(PAGE, big, all), Some(0x20000));
    assert_eq!(find(PAGE, PageSize::new(1).unwrap(), range(0x10800, 0x10000)), Some(0x11000), "空間の粒度に揃える");
    assert_eq!(find(2 * PAGE, page, range(0x10000, 3 * PAGE)), None);
    assert_eq!(find(0, page, all), None);
    assert_eq!(find(PAGE, page, range(0xffff_f000, PAGE)), Some(0xffff_f000));
    assert_eq!(find(2 * PAGE, page, range(0xffff_f000, PAGE)), None);
}

#[test]
fn a_reducing_change_bars_the_process_until_old_runs_stop() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let (runner, _) = thread(&mut k, p);
    let (caller, _) = thread(&mut k, p);
    let b = ok!(k, k.create_backing(p, 2 * PAGE));
    ok!(k, k.map(p, range(0x1000, 2 * PAGE), backed(b, 0), Prot::READ_WRITE));
    ok!(k, k.release_backing(p, b));
    let old = ok!(k, k.grant(W0)).unwrap();
    assert_eq!((old.thread(), old.map()), (runner, k.map_generation(p).unwrap()));
    assert_eq!(trap(&mut k, W1), caller);
    // caller の依頼で unmap する。runner は古い世代で実行中である。
    ok!(k, k.unmap(p, range(0x1000, PAGE)));
    ok!(k, k.protect(p, range(0x2000, PAGE), Prot::READ));
    ok!(k, k.unmap(p, range(0x2000, PAGE)));
    assert_eq!(
        drain(&mut k),
        vec![Effect::Interrupt { worker: W0, thread: runner, run: old.run() }],
        "中断は一度だけ要求し、使用中の実体は解放しない"
    );
    // 変更の完了を見るはずの caller は、古い実行が止まるまで再開しない。
    ok!(k, k.continue_thread(caller));
    assert_eq!(ok!(k, k.grant(W1)), None, "古い世代の実行が残るのに実行権を貸した");
    // 別のプロセスは妨げない。
    let (other, _) = thread(&mut k, q);
    let unrelated = ok!(k, k.grant(W1)).unwrap();
    assert_eq!(unrelated.thread(), other);
    let _ = k.relinquish(unrelated, Stop::Trap, Budget::new(0));
    assert_eq!(ok!(k, k.relinquish(old, Stop::Yielded, Budget::new(1))), ThreadFate::Ready);
    assert_eq!(drain(&mut k), vec![Effect::BackingReclaimed { backing: b }]);
    let fresh = ok!(k, k.grant(W0)).unwrap();
    assert_eq!((fresh.thread(), fresh.map()), (caller, k.map_generation(p).unwrap()));
    let _ = k.relinquish(fresh, Stop::Trap, Budget::new(0));
}

#[test]
fn unmapping_a_reservation_interrupts_nobody() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (_runner, _) = thread(&mut k, p);
    ok!(k, k.map(p, range(0x1000, PAGE), MapSource::Reserved, Prot::NONE));
    let permit = ok!(k, k.grant(W0)).unwrap();
    ok!(k, k.unmap(p, range(0x1000, PAGE)));
    assert!(drain(&mut k).is_empty());
    let _ = k.relinquish(permit, Stop::Trap, Budget::new(0));
}

#[test]
fn process_exit_releases_holds_and_mappings() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, PAGE));
    ok!(k, k.retain_backing(p, b));
    ok!(k, k.map(p, range(0x1000, PAGE), backed(b, 0), Prot::READ));
    let e = event(&mut k, p);
    ok!(k, k.retain_object(p, e));
    let timer = ok!(k, k.create_timer(p, e));
    ok!(k, k.arm_timer(timer, at(5), None));
    ok!(k, k.exit_process(p, ExitCode::new(0)));
    let effects = drain(&mut k);
    assert!(effects.contains(&Effect::BackingReclaimed { backing: b }));
    assert!(effects.contains(&Effect::ObjectReclaimed { object: e }));
    assert!(is_empty(&k));
}

#[test]
fn limits_are_refusals() {
    let limits = Limits::DEFAULT.with_processes(1).with_threads(1).with_objects(3).with_holdings(1).with_timers(1).with_ios(1);
    let mut k = kernel_with(limits);
    let (p, _) = process(&mut k);
    let page = PageSize::new(PAGE).unwrap();
    assert_eq!(k.create_process(AddrWidth::Bits64, page), Err(Error::Exhausted(Resource::Processes)));
    let (_t, _) = thread(&mut k, p);
    assert_eq!(k.create_thread(p, Start::Ready), Err(Error::Exhausted(Resource::Threads)));
    let e = event(&mut k, p);
    let before = k.snapshot().unwrap();
    assert_eq!(k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)), Err(Error::Exhausted(Resource::Holdings)));
    let _timer = ok!(k, k.create_timer(p, e));
    assert_eq!(k.create_timer(p, e), Err(Error::Exhausted(Resource::Timers)));
    let _io = ok!(k, k.prepare_io(p, IoLinks::NONE));
    assert_eq!(k.prepare_io(p, IoLinks::NONE), Err(Error::Exhausted(Resource::Ios)));
    let _ = before;
    assert_eq!(
        Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_quantum(Budget::new(0))).err(),
        Some(Error::Refused(Refusal::BadLimits))
    );
}

#[test]
fn apply_is_the_same_as_calling_the_method() {
    let (mut by_input, mut keeper) = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(2)).unwrap();
    let mut by_call = kernel();
    let page = PageSize::new(PAGE).unwrap();
    let Reply::Process(p, _) = by_input.apply(Input::CreateProcess(AddrWidth::Bits32, page)).unwrap() else {
        panic!()
    };
    let (q, _) = by_call.create_process(AddrWidth::Bits32, page).unwrap();
    assert_eq!(p, q);
    let Reply::Thread(t, _) = by_input.apply(Input::CreateThread(p, Start::Ready)).unwrap() else { panic!() };
    by_call.create_thread(q, Start::Ready).unwrap();
    let Reply::Permit(Some(permit)) = by_input.apply(Input::Grant(W0)).unwrap() else { panic!() };
    let other = by_call.grant(W0).unwrap().unwrap();
    assert_eq!(by_input.apply(Input::Relinquish(permit, Stop::Trap, Budget::new(2))), Ok(Reply::Fate(ThreadFate::Servicing)));
    by_call.relinquish(other, Stop::Trap, Budget::new(2)).unwrap();
    let reply = by_input.apply(Input::Wait(t, &[], WaitMode::Any, Deadline::At(at(9)), Interruptible::No));
    assert_eq!(reply, Ok(Reply::Wait(WaitStart::Blocked)));
    by_call.wait(t, &[], WaitMode::Any, Deadline::At(at(9)), Interruptible::No).unwrap();
    let advanced = by_call.advance(at(9)).unwrap();
    assert_eq!((advanced.fired(), advanced.reached(), advanced.more()), (1, at(9), false));
    assert_eq!(by_input.apply(Input::Advance(&mut keeper, at(9))), Ok(Reply::Advanced(advanced)));
    assert_eq!(by_input, by_call);
    // Effect の取り出しも入力である。
    let polled = by_call.poll_effect();
    assert!(polled.is_some());
    assert_eq!(by_input.apply(Input::PollEffect), Ok(Reply::Effect(polled)));
    assert_eq!(by_input, by_call);
    // 受理されなかった実行権は、返答に入って戻る。
    ok!(by_input, by_input.continue_thread(t));
    let Reply::Permit(Some(permit)) = by_input.apply(Input::Grant(W0)).unwrap() else { panic!() };
    let Ok(Reply::Returned(permit, reason)) = by_call.apply(Input::Relinquish(permit, Stop::Trap, Budget::new(1))) else {
        panic!("貸していない状態が実行権を受理した")
    };
    assert_eq!(reason, Error::Refused(Refusal::StalePermit));
    assert_eq!(by_input.apply(Input::Relinquish(permit, Stop::Trap, Budget::new(1))), Ok(Reply::Fate(ThreadFate::Servicing)));
}

// ---- 検査が違反を検出できること (台帳の反例試験) ----

/// 生きたスレッド・資源・I/O・マッピング・待機・タイマを一通り持つ状態。
struct World {
    k: Kernel,
    p: ProcessId,
    ready: ThreadId,
    blocked: ThreadId,
    event: ObjectId,
    io: IoId,
    backing: BackingId,
    timer: TimerId,
    permit: RunPermit,
}

fn world() -> World {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (blocked, _) = thread(&mut k, p);
    let (running, _) = thread(&mut k, p);
    let (ready, _) = thread(&mut k, p);
    let event = event(&mut k, p);
    assert_eq!(trap(&mut k, W0), blocked);
    let started = k.wait(blocked, &[event], WaitMode::Any, Deadline::At(at(100)), Interruptible::No);
    assert_eq!(ok!(k, started), WaitStart::Blocked);
    let io = ok!(k, k.prepare_io(p, IoLinks::NONE.with_notify(event)));
    ok!(k, k.issue_io(io));
    let backing = ok!(k, k.create_backing(p, 2 * PAGE));
    ok!(k, k.map(p, range(0x1000, PAGE), backed(backing, 0), Prot::READ));
    ok!(k, k.map(p, range(0x2000, PAGE), backed(backing, PAGE), Prot::READ));
    let timer = ok!(k, k.create_timer(p, event));
    ok!(k, k.arm_timer(timer, at(200), None));
    let permit = ok!(k, k.grant(W0)).unwrap();
    assert_eq!(permit.thread(), running);
    k.audit().unwrap();
    World { k, p, ready, blocked, event, io, backing, timer, permit }
}

fn broken(k: &Kernel) -> Invariant {
    k.audit().unwrap_err().invariant()
}

#[test]
fn audit_detects_two_permits_for_one_thread() {
    let mut w = world();
    let thread = w.permit.thread();
    w.k.running.push(crate::kernel::Lent { worker: W1, thread }).unwrap();
    assert_eq!(broken(&w.k), Invariant::RunOnePermit);
}

#[test]
fn audit_detects_a_runnable_thread_missing_from_the_queue() {
    let mut w = world();
    assert_eq!(w.k.ready.pop().map(|waiting| waiting.thread), Some(w.ready));
    assert_eq!(broken(&w.k), Invariant::RunQueue);
}

#[test]
fn audit_detects_a_corrupt_free_list() {
    let mut w = world();
    let live = w.k.objects.len();
    w.k.objects.corrupt_live(live + 1);
    assert_eq!(broken(&w.k), Invariant::IdFresh);
    // 取り除いた ID は、もう一度取り除けない。
    let mut w = world();
    assert!(w.k.timers.remove(w.timer).is_some());
    assert!(w.k.timers.remove(w.timer).is_none());
}

#[test]
fn audit_detects_a_lost_wakeup() {
    let mut w = world();
    w.k.objects.get_mut(w.event).unwrap().corrupt_count(1);
    assert_eq!(broken(&w.k), Invariant::WaitNoLostWake);
}

/// 二つの資源を「すべて」で待つスレッド。片方だけ数が 1。
fn waiting_for_all() -> (Kernel, ThreadId, [ObjectId; 2]) {
    let (mut k, p, t, first) = serviced_with_event();
    let second = event(&mut k, p);
    ok!(k, k.signal(p, first, SignalOp::Set(1)));
    let started = k.wait(t, &[first, second], WaitMode::All, Deadline::Never, Interruptible::No);
    assert_eq!(ok!(k, started), WaitStart::Blocked);
    (k, t, [first, second])
}

#[test]
fn audit_detects_a_wrong_count_of_unset_targets() {
    for wrong in [0, 2] {
        let (mut k, t, _) = waiting_for_all();
        assert_eq!(wait_mut(&mut k, t).unset, 1);
        wait_mut(&mut k, t).unset = wrong;
        assert_eq!(broken(&k), Invariant::WaitNoLostWake);
    }
}

/// 数が 0 の対象が無いと数えた「すべて」の待機が成立しなければ、確かめ直しが内部の食い違いとして止める
/// (自前レビュー 282563c の週次の変異試験: 確かめ直しの条件を「どれか一つ」の側へ向けても、試験が落ちなかった)。
#[test]
fn a_wait_for_all_counted_as_ready_but_unsatisfied_is_an_internal_mismatch() {
    let (mut k, t, [first, _]) = waiting_for_all();
    let p = thread_mut(&mut k, t).process;
    wait_mut(&mut k, t).unset = 0;
    assert_eq!(k.signal(p, first, SignalOp::Set(1)).err(), Some(Error::Broken(Invariant::WaitNoLostWake)));
}

#[test]
fn audit_detects_a_wrong_count_of_waits_for_all() {
    for wrong in [0, 2] {
        let (mut k, _, [first, _]) = waiting_for_all();
        assert_eq!(k.objects.get(first).unwrap().all_waiters, 1);
        k.objects.get_mut(first).unwrap().all_waiters = wrong;
        assert_eq!(broken(&k), Invariant::WaitOnce);
    }
}

#[test]
fn audit_detects_a_wait_missing_from_its_target() {
    let mut w = world();
    w.k.objects.get_mut(w.event).unwrap().waiters.pop_front();
    assert_eq!(broken(&w.k), Invariant::WaitOnce);
}

#[test]
fn audit_detects_a_wait_resolved_twice() {
    let mut w = world();
    // 確定した待機の登録が対象の待機列に残っている。
    w.k.threads.get_mut(w.blocked).unwrap().run = Run::Servicing;
    assert_eq!(broken(&w.k), Invariant::ObjectRefs);
    let mut w = world();
    let blocked = w.blocked;
    w.k.objects.get_mut(w.event).unwrap().waiters.reserve(1).unwrap();
    w.k.objects.get_mut(w.event).unwrap().waiters.push_reserved(blocked, Invariant::WaitOnce).unwrap();
    assert_eq!(broken(&w.k), Invariant::WaitOnce);
}

#[test]
fn audit_detects_a_freed_backing_still_mapped() {
    let mut w = world();
    w.k.backings.get_mut(w.backing).unwrap().maps = 1;
    assert_eq!(broken(&w.k), Invariant::MemBackingAlive);
    let mut w = world();
    assert!(w.k.backings.remove(w.backing).is_some());
    assert_eq!(broken(&w.k), Invariant::MemBackingAlive);
}

#[test]
fn audit_detects_overlapping_mappings() {
    let mut w = world();
    w.k.processes.get_mut(w.p).unwrap().space.maps.get_mut(0).unwrap().last = 0x2fff;
    assert_eq!(broken(&w.k), Invariant::MemLayout);
}

#[test]
fn audit_detects_a_wrong_mapped_byte_count() {
    let mut w = world();
    let space = &mut w.k.processes.get_mut(w.p).unwrap().space;
    space.backed = space.backed.checked_add(PAGE).unwrap();
    assert_eq!(broken(&w.k), Invariant::MemLayout);
}

#[test]
fn audit_detects_limbo_without_old_runs() {
    let mut w = world();
    let backing = w.backing;
    w.k.processes.get_mut(w.p).unwrap().space.limbo.push(backing).unwrap();
    assert_eq!(broken(&w.k), Invariant::MemBarrier);
    let mut w = world();
    w.k.processes.get_mut(w.p).unwrap().stale_runners = 1;
    assert_eq!(broken(&w.k), Invariant::MemBarrier);
}

#[test]
fn audit_detects_a_lost_effect_promise() {
    let mut w = world();
    let promised = w.k.effects.promised();
    w.k.effects.corrupt_promised(promised - 1);
    assert_eq!(broken(&w.k), Invariant::EffectsKept);
}

#[test]
fn audit_detects_a_wrong_reference_count() {
    let mut w = world();
    w.k.objects.get_mut(w.event).unwrap().pins += 1;
    assert_eq!(broken(&w.k), Invariant::ObjectRefs);
    let mut w = world();
    w.k.objects.get_mut(w.event).unwrap().handles = 0;
    assert_eq!(broken(&w.k), Invariant::ObjectRefs);
}

#[test]
fn audit_detects_an_unordered_deadline_list() {
    let mut w = world();
    let first = w.k.due.remove(0).unwrap();
    w.k.due.push(first).unwrap();
    assert_eq!(broken(&w.k), Invariant::TimeOrder);
}

#[test]
fn audit_detects_a_thread_outside_its_process() {
    let mut w = world();
    w.k.processes.get_mut(w.p).unwrap().threads.pop();
    assert_eq!(broken(&w.k), Invariant::ProcessTree);
    let mut w = world();
    w.k.processes.get_mut(w.p).unwrap().ios = 0;
    assert_eq!(broken(&w.k), Invariant::ProcessTree);
    // 作った資源の量の記録 (タイマ、実体の長さ、通信路の容量) が表と食い違う。
    for wrong in [
        |charged: &mut Charged| charged.timers = charged.timers.wrapping_add(1),
        |charged: &mut Charged| charged.backing_bytes = charged.backing_bytes.wrapping_sub(PAGE),
        |charged: &mut Charged| charged.channel_bytes = charged.channel_bytes.wrapping_add(1),
    ] {
        let mut w = world();
        wrong(&mut w.k.processes.get_mut(w.p).unwrap().charged);
        assert_eq!(broken(&w.k), Invariant::ProcessTree);
    }
}

#[test]
fn audit_detects_an_io_pointing_at_nothing() {
    let mut w = world();
    // 破棄済みの資源を通知先にする (生きている通知先の固定数は合わせておく)。
    let gone = ok!(w.k, w.k.create_object(w.p, SignalSpec::new(SignalMode::Keep, 1)));
    ok!(w.k, w.k.release_object(w.p, gone));
    w.k.ios.get_mut(w.io).unwrap().notify = Some(gone);
    w.k.objects.get_mut(w.event).unwrap().pins -= 1;
    assert_eq!(broken(&w.k), Invariant::IoOnce);
}

#[test]
fn an_internal_fault_is_never_a_guest_refusal() {
    // 失敗の分類は型で分かれている。分類を増やしたら、ここがコンパイルできなくなる。
    fn class(error: Error) -> &'static str {
        match error {
            Error::Stale(_) | Error::Refused(_) => "ゲストへ返せる",
            Error::Exhausted(_) => "再試行できる",
            Error::Foreign => "別インスタンス",
            Error::Broken(_) => "内部の障害",
        }
    }
    let mut w = world();
    // 状態を壊してから操作すると、拒否ではなく内部の障害として報告する。
    w.k.effects.corrupt_promised(0);
    let error = w.k.cancel_io(w.io).unwrap_err();
    assert_eq!(error, Error::Broken(Invariant::EffectsKept));
    assert_eq!(class(error), "内部の障害");
    assert_eq!(class(Error::Refused(Refusal::IoSettled)), "ゲストへ返せる");
}

/// 実際の `Kernel::wait` が下す判定を、数 0..=2 の資源二つについて TLA+ の表として書き出す。
fn tla_wait_table() -> String {
    const NAMES: [&str; 2] = ["a", "b"];
    let orders: [&[usize]; 4] = [&[0], &[1], &[0, 1], &[1, 0]];
    let mut rows = Vec::new();
    for mode in [WaitMode::Any, WaitMode::All] {
        for order in orders {
            for a in 0..=2u64 {
                for b in 0..=2u64 {
                    let mut k = kernel();
                    let (p, _) = process(&mut k);
                    thread(&mut k, p);
                    let t = trap(&mut k, W0);
                    let objects = [semaphore(&mut k, p, a, 2), semaphore(&mut k, p, b, 2)];
                    let targets: Vec<ObjectId> = order.iter().map(|at| objects[*at]).collect();
                    let started = k.wait(t, &targets, mode, Deadline::Never, Interruptible::No);
                    let verdict = match ok!(k, started) {
                        WaitStart::Blocked => "Blocked",
                        WaitStart::Done(WaitOutcome::Signaled { index: 0 }) => "First",
                        WaitStart::Done(WaitOutcome::Signaled { index: 1 }) => "Second",
                        WaitStart::Done(WaitOutcome::AllSignaled) => "All",
                        WaitStart::Done(other) => panic!("期限も中断も無い待機が {other:?} で終わった"),
                    };
                    let after = objects.map(|o| k.observe().signal_count(o).unwrap());
                    let names: Vec<String> = order.iter().map(|at| format!("\"{}\"", NAMES[*at])).collect();
                    rows.push(format!(
                        "    (<<{a}, {b}, <<{}>>, \"{mode:?}\">> :> <<\"{verdict}\", {}, {}>>)",
                        names.join(", "),
                        after[0],
                        after[1]
                    ));
                }
            }
        }
    }
    format!(
        "----------------------------- MODULE WaitTable -----------------------------\n\
         (* crates/kome の Kernel::wait を実際に動かして生成した。手で書き換えない。\n\
         \x20  書き直す: KOME_UPDATE_GOLDEN=1 cargo test -p kome the_tla_wait_table_is_the_kernel *)\n\
         EXTENDS TLC\n\n\
         \\* (a の数, b の数, 対象の列, 条件) から (判定, 消費後の a の数, 消費後の b の数) への表。\n\
         WaitDecide ==\n{}\n\
         =============================================================================\n",
        rows.join(" @@\n")
    )
}

/// TLA+ のモデル (tla/WaitRace.tla) が使う判定は、このカーネルの判定そのものである。
#[test]
fn the_tla_wait_table_is_the_kernel() {
    golden("tla/WaitTable.tla", &tla_wait_table());
}

#[test]
fn peeking_shows_the_queue_without_taking_from_it() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    assert_eq!(k.peek_effect(0), None);
    ok!(k, k.exit_process(p, CODE));
    let count = k.pending_effects();
    assert!(count >= 2);
    let seen: Vec<Effect> = (0..count).map(|at| k.peek_effect(at).unwrap()).collect();
    assert!(seen.contains(&Effect::ThreadExited { thread: t, process: p, code: CODE }));
    assert_eq!(k.peek_effect(count), None);
    assert_eq!(k.pending_effects(), count, "見ただけで取り出した");
    assert_eq!(drain(&mut k), seen);
}

/// 見た後に実行が終わると、その実行への中断の要求は列から消え、後ろの `Effect` の位置が一つ前へ詰まる。
/// 他の `Effect` は消えず、順序も変わらない。
#[test]
fn a_peeked_interrupt_is_withdrawn_when_its_run_ends() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (a, _) = thread(&mut k, p);
    let (q, _) = process(&mut k);
    let permit = ok!(k, k.grant_thread(W0, a));
    ok!(k, k.preempt_thread(a));
    ok!(k, k.exit_process(q, CODE));
    let seen: Vec<Effect> = (0..k.pending_effects()).map(|at| k.peek_effect(at).unwrap()).collect();
    let interrupt = Effect::Interrupt { worker: W0, thread: a, run: permit.run() };
    assert_eq!(seen.first(), Some(&interrupt));
    assert!(seen.len() >= 2);
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Yielded, Budget::new(0))), ThreadFate::Ready);
    let rest: Vec<Effect> = seen.iter().copied().filter(|effect| *effect != interrupt).collect();
    assert_eq!(k.pending_effects(), rest.len());
    assert_eq!(k.peek_effect(0), rest.first().copied());
    assert_eq!(drain(&mut k), rest);
}

#[test]
fn a_snapshot_differs_from_a_state_that_moved_on() {
    let mut k = kernel();
    let before = k.snapshot().unwrap();
    assert!(k == before);
    let _ = process(&mut k);
    assert!(k != before, "変わった状態が写しと等しい");
    assert!(k == k.snapshot().unwrap());
}

#[test]
fn changed_fields_name_every_field_once_and_flag_only_the_moved_ones() {
    let mut k = kernel();
    let before = k.snapshot().unwrap();
    let names: Vec<&str> = k.changed_fields(&before).iter().map(|(name, _)| *name).collect();
    let unique: alloc::collections::BTreeSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len(), "欄の名前が重なる: {names:?}");
    assert!(k.changed_fields(&before).iter().all(|(_, moved)| !moved), "何もしていないのに変わった欄がある");
    let _ = process(&mut k);
    let moved: Vec<&str> = k.changed_fields(&before).iter().filter(|(_, moved)| *moved).map(|(name, _)| *name).collect();
    assert_eq!(moved, ["processes", "objects", "effects"]);
}

#[test]
fn a_second_suspension_of_a_waiting_to_run_thread_only_counts() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    assert_eq!(ok!(k, k.suspend_thread(t)), 0);
    assert_eq!(k.ready_count(), 0);
    assert_eq!(ok!(k, k.suspend_thread(t)), 1);
    assert_eq!(k.suspend_count(t), Ok(2));
    assert_eq!(ok!(k, k.unsuspend_thread(t)), 2);
    assert_eq!(k.ready_count(), 0);
    assert_eq!(ok!(k, k.unsuspend_thread(t)), 1);
    assert_eq!(k.ready_count(), 1);
}

#[test]
fn distinct_io_links_are_pinned_once_each() {
    // 対象と通知先が別の資源なら、それぞれ一つずつ固定する。同じ資源のときだけ二つ固定する。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let target = event(&mut k, p);
    let notify = event(&mut k, p);
    k.objects.get_mut(target).unwrap().pins = u32::MAX - 1;
    let links = IoLinks::NONE.with_target(target).with_notify(notify);
    assert_eq!((links.target(), links.notify()), (Some(target), Some(notify)));
    assert_eq!((IoLinks::NONE.target(), IoLinks::NONE.notify()), (None, None));
    assert!(k.prepare_io(p, links).is_ok());
    assert_eq!(k.objects.get(target).unwrap().pins, u32::MAX);
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let both = event(&mut k, p);
    k.objects.get_mut(both).unwrap().pins = u32::MAX - 1;
    let links = IoLinks::NONE.with_target(both).with_notify(both);
    let before = k.snapshot().unwrap();
    assert!(k.prepare_io(p, links).is_err());
    assert!(k == before);
}

// ---- 終了処理の表 (tla/ExitTable.tla) ----

const EXIT_RUNS: [&str; 4] = ["Ready", "Running", "Servicing", "Blocked"];
const EXIT_IOS: [&str; 6] = ["None", "Prepared", "Issued", "CancelRequested", "Settled", "Published"];

fn phase_name(k: &Kernel, thread: ThreadId) -> &'static str {
    match k.thread_phase(thread) {
        Ok(ThreadPhase::Ready) => "Ready",
        Ok(ThreadPhase::Running) => "Running",
        Ok(ThreadPhase::Servicing) => "Servicing",
        Ok(ThreadPhase::Blocked) => "Blocked",
        Err(Error::Stale(_)) => "Gone",
        Err(other) => panic!("スレッドの状態を読めない: {other:?}"),
    }
}

fn life_name(k: &Kernel, process: ProcessId) -> &'static str {
    match k.process_phase(process) {
        Ok(ProcessPhase::Alive) => "Alive",
        Ok(ProcessPhase::Exiting) => "Exiting",
        Ok(ProcessPhase::Draining) => "Draining",
        Err(Error::Stale(_)) => "Reclaimed",
        Err(other) => panic!("プロセスの状態を読めない: {other:?}"),
    }
}

fn io_name(k: &Kernel, io: Option<IoId>) -> &'static str {
    match io.map(|io| k.io_phase(io)) {
        None => "None",
        Some(Ok(IoPhase::Prepared)) => "Prepared",
        Some(Ok(IoPhase::Issued)) => "Issued",
        Some(Ok(IoPhase::CancelRequested)) => "CancelRequested",
        Some(Ok(IoPhase::Settled)) => "Settled",
        Some(Ok(IoPhase::Published)) => "Published",
        Some(Err(Error::Stale(_))) => "Gone",
        Some(Err(other)) => panic!("I/O の状態を読めない: {other:?}"),
    }
}

/// プロセス `p` に、指定した進行状態の I/O を一つ作る。
fn io_in(k: &mut Kernel, p: ProcessId, state: &str) -> Option<IoId> {
    if state == "None" {
        return None;
    }
    let io = ok!(k, k.prepare_io(p, IoLinks::NONE));
    let done = Completion::new(k.instance(), CompletionKind::Io { io, outcome: DONE });
    if state != "Prepared" {
        ok!(k, k.issue_io(io));
    }
    if state == "CancelRequested" {
        assert_eq!(ok!(k, k.cancel_io(io)), CancelReply::Requested);
    }
    if state == "Settled" || state == "Published" {
        ok!(k, k.complete(done));
    }
    if state == "Published" {
        ok!(k, k.publish_io(io));
    }
    assert_eq!(io_name(k, Some(io)), state);
    Some(io)
}

/// スレッド二つのプロセス。一つ目は指定した状態、二つ目は worker 1 で実行中のまま残す。
struct Pair {
    k: Kernel,
    p: ProcessId,
    first: ThreadId,
    /// 一つ目が実行中なら、その実行権。
    permit: Option<RunPermit>,
    /// 二つ目の実行権。
    anchor: RunPermit,
}

fn pair(run: &str) -> Pair {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (first, _) = thread(&mut k, p);
    let _ = thread(&mut k, p);
    let permit = ok!(k, k.grant(W0)).unwrap();
    let anchor = ok!(k, k.grant(W1)).unwrap();
    assert_eq!(permit.thread(), first);
    let permit = match run {
        "Running" => Some(permit),
        "Ready" => {
            assert_eq!(ok!(k, k.relinquish(permit, Stop::Yielded, Budget::new(1))), ThreadFate::Ready);
            None
        }
        "Servicing" | "Blocked" => {
            assert_eq!(ok!(k, k.relinquish(permit, Stop::Trap, Budget::new(1))), ThreadFate::Servicing);
            if run == "Blocked" {
                let gate = event(&mut k, p);
                let started = k.wait(first, &[gate], WaitMode::Any, Deadline::Never, Interruptible::No);
                assert_eq!(ok!(k, started), WaitStart::Blocked);
            }
            None
        }
        other => panic!("知らない状態: {other}"),
    };
    assert_eq!(phase_name(&k, first), run);
    drain(&mut k);
    Pair { k, p, first, permit, anchor }
}

fn tla_exit_table() -> String {
    let code = ExitCode::new(5);
    let interrupts = |effects: &[Effect], thread: ThreadId| {
        effects.iter().any(|effect| matches!(effect, Effect::Interrupt { thread: of, .. } if *of == thread))
    };
    // 終了の要求が、状態ごとのスレッドに何をするか。もう一つのスレッドが実行中なので、
    // プロセスは終了の途中に留まる。
    let mut threads = Vec::new();
    for request in ["ExitProcess", "Terminate"] {
        for run in EXIT_RUNS {
            let mut w = pair(run);
            match request {
                "ExitProcess" => ok!(w.k, w.k.exit_process(w.p, code)),
                _ => ok!(w.k, w.k.terminate_thread(w.first, code)),
            }
            let effects = drain(&mut w.k);
            let after = phase_name(&w.k, w.first);
            let asked = interrupts(&effects, w.first);
            let life = life_name(&w.k, w.p);
            assert_eq!(life, if request == "ExitProcess" { "Exiting" } else { "Alive" });
            threads.push(format!("    (<<\"{request}\", \"{run}\">> :> <<\"{after}\", {}>>)", if asked { "TRUE" } else { "FALSE" }));
            // 終了を求められた実行中のスレッドは、どの理由で実行権を返しても終了する。
            if let Some(permit) = w.permit.take() {
                for stop in [Stop::Yielded, Stop::Trap] {
                    let mut again = pair(run);
                    match request {
                        "ExitProcess" => ok!(again.k, again.k.exit_process(again.p, code)),
                        _ => ok!(again.k, again.k.terminate_thread(again.first, code)),
                    }
                    let held = again.permit.take().unwrap();
                    assert_eq!(ok!(again.k, again.k.relinquish(held, stop, Budget::new(1))), ThreadFate::Exited(code));
                    assert_eq!(phase_name(&again.k, again.first), "Gone");
                    let _ = again.k.relinquish(again.anchor, Stop::Trap, Budget::new(1));
                }
                assert_eq!(ok!(w.k, w.k.relinquish(permit, Stop::Trap, Budget::new(1))), ThreadFate::Exited(code));
            }
            let _ = w.k.relinquish(w.anchor, Stop::Trap, Budget::new(1));
        }
    }
    // 最後のスレッドが止まったときに、I/O の状態ごとにプロセスと I/O がどうなるか。
    // 終了の要求の時点で止まっていた場合と、実行中のスレッドが後から戻った場合で同じになる。
    let mut finishes = Vec::new();
    let mut completes = Vec::new();
    for state in EXIT_IOS {
        let finish = |running: bool| {
            let mut k = kernel();
            let (p, _) = process(&mut k);
            let (t, _) = thread(&mut k, p);
            let held = event(&mut k, p);
            let permit = ok!(k, k.grant(W0)).unwrap();
            assert_eq!(permit.thread(), t);
            let io = io_in(&mut k, p, state);
            drain(&mut k);
            let permit = if running {
                Some(permit)
            } else {
                assert_eq!(ok!(k, k.relinquish(permit, Stop::Trap, Budget::new(1))), ThreadFate::Servicing);
                None
            };
            ok!(k, k.exit_process(p, code));
            if let Some(permit) = permit {
                // 実行中のスレッドが残る間は、何も手放さない。
                assert_eq!((life_name(&k, p), io_name(&k, io)), ("Exiting", state));
                assert!(k.observe().signal_count(held).is_ok());
                assert_eq!(k.exit_process(p, code), Err(Error::Refused(Refusal::ProcessExiting)));
                assert_eq!(ok!(k, k.relinquish(permit, Stop::Yielded, Budget::new(1))), ThreadFate::Exited(code));
            }
            let effects = drain(&mut k);
            let cancels = effects.iter().any(|effect| matches!(effect, Effect::IoCancel { .. }));
            let exited = effects.iter().filter(|effect| matches!(effect, Effect::ProcessExited { .. })).count();
            // 終了の通知は一度だけで、プロセスが持っていた参照はその時点で全て手放している。
            assert_eq!(exited, 1);
            assert_eq!(k.observe().signal_count(held), Err(Error::Stale(Tag::Object)));
            (k, p, io, cancels)
        };
        let (mut k, p, io, cancels) = finish(false);
        let (later, later_p, later_io, later_cancels) = finish(true);
        let row = (life_name(&k, p), io_name(&k, io), cancels);
        assert_eq!(row, (life_name(&later, later_p), io_name(&later, later_io), later_cancels), "{state}");
        let cancels = if row.2 { "TRUE" } else { "FALSE" };
        finishes.push(format!("    (\"{state}\" :> <<\"{}\", \"{}\", {cancels}>>)", row.0, row.1));
        // 終了の通知の後に届いた完了通知。
        if let (Some(io), "Draining") = (io, row.0) {
            let waiting = row.1;
            let done = Completion::new(k.instance(), CompletionKind::Io { io, outcome: DONE });
            assert_eq!(k.exit_process(p, code), Err(Error::Refused(Refusal::ProcessExiting)));
            ok!(k, k.complete(done));
            let effects = drain(&mut k);
            assert_eq!(effects, vec![Effect::ProcessReclaimed { process: p }]);
            completes.push(format!("    (\"{waiting}\" :> <<\"{}\", \"{}\">>)", life_name(&k, p), io_name(&k, Some(io))));
        }
    }
    completes.sort();
    completes.dedup();
    format!(
        "----------------------------- MODULE ExitTable -----------------------------\n\
         (* crates/kome の Kernel を実際に動かして生成した。手で書き換えない。\n\
         \x20  書き直す: KOME_UPDATE_GOLDEN=1 cargo test -p kome the_tla_exit_table_is_the_kernel *)\n\
         EXTENDS TLC\n\n\
         \\* (終了の要求, スレッドの状態) から (要求の直後の状態, 中断を要求したか) への表。\n\
         \\* 実行中のスレッドは、実行権を返したときに終了する。\n\
         ExitThread ==\n{}\n\n\
         \\* 最後のスレッドが止まったとき: I/O の状態から (プロセスの段階, I/O の状態, 取消を要求したか) への表。\n\
         \\* プロセスが持っていた参照は、このとき全て手放す。終了の通知はこのとき一度だけ出す。\n\
         ExitFinish ==\n{}\n\n\
         \\* 終了の通知の後に完了通知が届いたとき: I/O の状態から (プロセスの段階, I/O の状態) への表。\n\
         ExitComplete ==\n{}\n\
         =============================================================================\n",
        threads.join(" @@\n"),
        finishes.join(" @@\n"),
        completes.join(" @@\n")
    )
}

/// TLA+ のモデル (tla/ProcessExit.tla) が使う表は、このカーネルの動きそのものである。
#[test]
fn the_tla_exit_table_is_the_kernel() {
    golden("tla/ExitTable.tla", &tla_exit_table());
}

// ---- 検査の文言ごとの壊し方 ----

fn thread_mut(k: &mut Kernel, thread: ThreadId) -> &mut crate::thread::Thread {
    k.threads.get_mut(thread).unwrap()
}

fn process_mut(k: &mut Kernel, process: ProcessId) -> &mut crate::process::Process {
    k.processes.get_mut(process).unwrap()
}

fn wait_mut(k: &mut Kernel, thread: ThreadId) -> &mut crate::wait::Wait {
    match &mut thread_mut(k, thread).run {
        Run::Blocked(wait) => wait,
        other @ (Run::Ready | Run::Running { .. } | Run::Servicing) => panic!("待機中ではない: {other:?}"),
    }
}

fn mapping_mut(k: &mut Kernel, process: ProcessId, at: usize) -> &mut crate::mem::Mapping {
    process_mut(k, process).space.maps.get_mut(at).unwrap()
}

/// `world` を一か所だけ壊した状態。
fn bent(change: impl FnOnce(&mut World)) -> Kernel {
    let mut w = world();
    change(&mut w);
    w.k
}

/// I/O の応答待ちだけが残った終了済みのプロセス `p` と、生きているプロセス `q`。
struct Drained {
    k: Kernel,
    p: ProcessId,
    io: IoId,
    q: ProcessId,
    thread: ThreadId,
    object: ObjectId,
    backing: BackingId,
    timer: TimerId,
}

fn drained(change: impl FnOnce(&mut Drained)) -> Kernel {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let io = ok!(k, k.prepare_io(p, IoLinks::NONE));
    ok!(k, k.issue_io(io));
    ok!(k, k.exit_process(p, ExitCode::new(3)));
    assert_eq!(k.process_phase(p), Ok(ProcessPhase::Draining));
    let (q, _) = process(&mut k);
    let (thread, _) = thread(&mut k, q);
    let object = event(&mut k, q);
    let backing = ok!(k, k.create_backing(q, PAGE));
    let timer = ok!(k, k.create_timer(q, object));
    let mut d = Drained { k, p, io, q, thread, object, backing, timer };
    d.k.audit().unwrap();
    change(&mut d);
    d.k
}

const CODE: ExitCode = ExitCode::new(1);

/// 検査の文言ごとに、その違反だけを起こした状態を作り、検査がその文言で報告することを確かめる。
/// 同じ文言に、条件の一部分ずつを破る状態を並べる。
#[test]
fn audit_names_every_violation_it_can_report() {
    let cases: Vec<(&'static str, Kernel)> = {
    let exiting_with_a_runner_nobody_asked_to_stop = {
            let mut k = kernel();
            let (p, _) = process(&mut k);
            thread(&mut k, p);
            let _lent = ok!(k, k.grant(W0)).unwrap();
            process_mut(&mut k, p).life = crate::process::Life::Exiting(CODE);
            k
        };
        let exiting_without_threads = {
            let mut k = kernel();
            let (p, _) = process(&mut k);
            process_mut(&mut k, p).life = crate::process::Life::Exiting(CODE);
            k
        };
        vec![
            ("表の空きスロットと生存数が一致しない", bent(|w| w.k.objects.corrupt_live(w.k.objects.len() + 1))),
            (
                "貸し出しが worker の上限を超えている",
                bent(|w| {
                    w.k.running.push(crate::kernel::Lent { worker: W1, thread: w.ready }).unwrap();
                    w.k.running.push(crate::kernel::Lent { worker: WorkerId::new(2), thread: w.blocked }).unwrap();
                }),
            ),
            (
                "一つの worker が二つの実行権を持っている",
                bent(|w| w.k.running.push(crate::kernel::Lent { worker: W0, thread: w.ready }).unwrap()),
            ),
            (
                "一つのスレッドに二つの実行権がある",
                bent(|w| w.k.running.push(crate::kernel::Lent { worker: W1, thread: w.permit.thread() }).unwrap()),
            ),
            (
                "貸し出しの記録とスレッドの状態が一致しない",
                bent(|w| w.k.running.push(crate::kernel::Lent { worker: W1, thread: w.ready }).unwrap()),
            ),
            ("実行中のスレッドに貸し出しの記録が無い", bent(|w| assert!(w.k.running.pop().is_some()))),
            (
                "実行中のスレッドが実行待ちの列にある",
                bent(|w| {
                    w.k.running.push(crate::kernel::Lent { worker: W1, thread: w.ready }).unwrap();
                    thread_mut(&mut w.k, w.ready).run = Run::Running { worker: W1, stale: false, interrupted: false };
                }),
            ),
            ("貸せるスレッドと実行待ちの列が一致しない", bent(|w| thread_mut(&mut w.k, w.ready).queued = None)),
            ("スレッドが持つ列の中の位置が、列の外にある", bent(|w| thread_mut(&mut w.k, w.ready).queued = Some(9))),
            (
                "スレッドが持つ列の中の位置に、別の席がある",
                bent(|w| w.k.ready.get_mut(0).unwrap().priority = Priority::new(1)),
            ),
            (
                "実行待ちになった順番が、まだ配っていない番号である",
                bent(|w| {
                    thread_mut(&mut w.k, w.ready).turn = u64::MAX;
                    w.k.ready.get_mut(0).unwrap().turn = u64::MAX;
                }),
            ),
            (
                "実行待ちになった順番が、まだ配っていない番号である",
                bent(|w| {
                    let seq = w.k.seq;
                    thread_mut(&mut w.k, w.ready).turn = seq;
                    w.k.ready.get_mut(0).unwrap().turn = seq;
                }),
            ),
            (
                "実行待ちの列で、親の席より先に貸す席が下にある",
                bent(|w| {
                    let (below, _) = w.k.create_thread(w.p, Start::Ready).unwrap();
                    let at = thread_mut(&mut w.k, below).queued.unwrap();
                    assert_ne!(at, 0);
                    thread_mut(&mut w.k, below).priority = Priority::new(255);
                    w.k.ready.get_mut(at).unwrap().priority = Priority::new(255);
                }),
            ),
            ("終了要求が実行待ちのスレッドに残っている", bent(|w| thread_mut(&mut w.k, w.ready).kill = Some(CODE))),
            ("実行できないスレッドが実行待ちの列にある", bent(|w| thread_mut(&mut w.k, w.ready).run = Run::Servicing)),
            ("終了要求が止まっているスレッドに残っている", bent(|w| thread_mut(&mut w.k, w.blocked).kill = Some(CODE))),
            (
                "実行待ちの列の席を、そのスレッドが自分の位置として持っていない",
                bent(|w| {
                    let twice = *w.k.ready.get(0).unwrap();
                    w.k.ready.push(twice).unwrap();
                }),
            ),
            (
                "スレッドが所属プロセスの一覧にちょうど一度現れない",
                bent(|w| assert!(process_mut(&mut w.k, w.p).threads.pop().is_some())),
            ),
            (
                "プロセスの一覧に、所属していないスレッドがある",
                bent(|w| {
                    let (q, _) = process(&mut w.k);
                    let (other, _) = thread(&mut w.k, q);
                    process_mut(&mut w.k, w.p).threads.push(other).unwrap();
                }),
            ),
            ("プロセスの参照の記録が整列していない", bent(|w| process_mut(&mut w.k, w.p).objects.corrupt_first_count(0))),
            (
                "終了の通知の資源の数を外から変えられる",
                bent(|w| {
                    let exit = thread_mut(&mut w.k, w.ready).exit_signal;
                    w.k.objects.get_mut(exit).unwrap().driven = false;
                }),
            ),
            (
                "終了の通知の資源の数を外から変えられる",
                bent(|w| {
                    let exit = process_mut(&mut w.k, w.p).exit_signal;
                    w.k.objects.get_mut(exit).unwrap().driven = false;
                }),
            ),
            ("プロセスの参照の記録が整列していない", bent(|w| process_mut(&mut w.k, w.p).backings.corrupt_first_count(0))),
            ("プロセスの I/O 数が一致しない", bent(|w| process_mut(&mut w.k, w.p).ios = 0)),
            ("古い世代の実行の数が一致しない", bent(|w| process_mut(&mut w.k, w.p).stale_runners = 1)),
            (
                "古い世代の実行が無いのに保留が残っている",
                bent(|w| process_mut(&mut w.k, w.p).space.limbo.push(w.backing).unwrap()),
            ),
            (
                "終了中のプロセスに、終了要求の無いスレッドがある",
                bent(|w| process_mut(&mut w.k, w.p).life = crate::process::Life::Exiting(CODE)),
            ),
            ("終了中のプロセスに、終了要求の無いスレッドがある", exiting_with_a_runner_nobody_asked_to_stop),
            ("終了中のプロセスに、終了要求の無いスレッドがある", exiting_without_threads),
            (
                "終了済みのプロセスが資源を持っている",
                drained(|d| {
                    process_mut(&mut d.k, d.q).threads.pop();
                    process_mut(&mut d.k, d.p).threads.push(d.thread).unwrap();
                    thread_mut(&mut d.k, d.thread).process = d.p;
                }),
            ),
            (
                "終了済みのプロセスが資源を持っている",
                drained(|d| process_mut(&mut d.k, d.p).objects.add(d.object, crate::process::Ceiling::UNBOUNDED).unwrap()),
            ),
            (
                "終了済みのプロセスが資源を持っている",
                drained(|d| process_mut(&mut d.k, d.p).backings.add(d.backing, crate::process::Ceiling::UNBOUNDED).unwrap()),
            ),
            (
                "終了済みのプロセスが資源を持っている",
                drained(|d| {
                    let reserved =
                        crate::mem::Mapping { start: PAGE, last: 2 * PAGE - 1, prot: Prot::NONE, source: MapSource::Reserved };
                    process_mut(&mut d.k, d.p).space.maps.push(reserved).unwrap();
                }),
            ),
            (
                "終了済みのプロセスに、取消を要求していない I/O がある",
                drained(|d| d.k.ios.get_mut(d.io).unwrap().state = crate::io::IoState::Issued),
            ),
            (
                "終了済みのプロセスに、取消を要求していない I/O がある",
                drained(|d| {
                    assert!(d.k.ios.remove(d.io).is_some());
                    process_mut(&mut d.k, d.p).ios = 0;
                }),
            ),
            ("終了済みのプロセスがタイマを持っている", drained(|d| d.k.timers.get_mut(d.timer).unwrap().process = d.p)),
            ("プロセスが作った資源の量の記録が、表から数え直した値と合わない", bent(|w| w.k.processes.get_mut(w.p).unwrap().charged.timers += 1)),
            (
                "I/O が、存在しないプロセスまたは資源を指している",
                bent(|w| {
                    let gone = ok!(w.k, w.k.create_object(w.p, SignalSpec::new(SignalMode::Keep, 1)));
                    ok!(w.k, w.k.release_object(w.p, gone));
                    w.k.ios.get_mut(w.io).unwrap().notify = Some(gone);
                    w.k.objects.get_mut(w.event).unwrap().pins -= 1;
                }),
            ),
            (
                "I/O が、存在しないプロセスまたは資源を指している",
                bent(|w| {
                    let (gone, _) = process(&mut w.k);
                    ok!(w.k, w.k.exit_process(gone, CODE));
                    w.k.ios.get_mut(w.io).unwrap().process = gone;
                    process_mut(&mut w.k, w.p).ios = 0;
                }),
            ),
            ("資源の保持数が一致しない", bent(|w| w.k.objects.get_mut(w.event).unwrap().handles = 0)),
            ("資源の固定数が一致しない", bent(|w| w.k.objects.get_mut(w.event).unwrap().pins += 1)),
            (
                "参照の無い資源が残っている",
                bent(|w| {
                    let lone = event(&mut w.k, w.p);
                    process_mut(&mut w.k, w.p).objects.sub(lone).unwrap();
                    w.k.objects.get_mut(lone).unwrap().handles = 0;
                }),
            ),
            ("資源の数が上限を超えている", bent(|w| w.k.objects.get_mut(w.event).unwrap().corrupt_count(2))),
            (
                "待機が対象の待機列にちょうど一度現れない",
                bent(|w| assert!(w.k.objects.get_mut(w.event).unwrap().waiters.pop_front().is_some())),
            ),
            ("待機の対象が重複している", bent(|w| wait_mut(&mut w.k, w.blocked).targets.push(w.event).unwrap())),
            ("「すべて」の待機が持つ、数が 0 の対象の数が、対象の今の数と合わない", {
                let (mut k, t, _) = waiting_for_all();
                wait_mut(&mut k, t).unset = 2;
                k
            }),
            ("資源が数える「すべて」の待機の数が、登録中の待機と合わない", {
                let (mut k, _, [first, _]) = waiting_for_all();
                k.objects.get_mut(first).unwrap().all_waiters = 2;
                k
            }),
            ("成立している待機が登録されたまま残っている", bent(|w| w.k.objects.get_mut(w.event).unwrap().corrupt_count(1))),
            ("待機の期限が期限の列にちょうど一度現れない", bent(|w| w.k.due.get_mut(0).unwrap().seq = 999)),
            ("期限を過ぎた待機が登録されたまま残っている", bent(|w| w.k.now = at(100))),
            (
                "待機列に、この資源を待っていないスレッドがある",
                bent(|w| {
                    let waiters = &mut w.k.objects.get_mut(w.event).unwrap().waiters;
                    waiters.reserve(1).unwrap();
                    waiters.push_reserved(w.ready, Invariant::WaitOnce).unwrap();
                }),
            ),
            (
                "待機列に詰め残した跡の印が、操作の後に残っている",
                bent(|w| w.k.objects.get_mut(w.event).unwrap().sweep = Some(crate::object::Sweep { stale: 0, next: None })),
            ),
            (
                "期限の列が (時刻, 登録順) のヒープの順序でない",
                bent(|w| {
                    let first = w.k.due.remove(0).unwrap();
                    w.k.due.push(first).unwrap();
                }),
            ),
            ("期限の列に、対応する待機もタイマも無い項目がある", bent(|w| w.k.due.get_mut(1).unwrap().seq += 1)),
            (
                "期限を持つものが覚えている列の位置が、実際の位置と違う",
                bent(|w| w.k.timers.get_mut(w.timer).unwrap().armed.as_mut().unwrap().booking.place += 1),
            ),
            (
                "期限の列の長さが、設定済みのタイマと期限付きの待機の数に一致しない",
                bent(|w| assert!(w.k.due.pop().is_some())),
            ),
            (
                "タイマが、存在しないプロセスまたは資源を指している",
                bent(|w| {
                    let gone = event(&mut w.k, w.p);
                    ok!(w.k, w.k.release_object(w.p, gone));
                    w.k.timers.get_mut(w.timer).unwrap().object = gone;
                    w.k.objects.get_mut(w.event).unwrap().pins -= 1;
                }),
            ),
            (
                "タイマが、存在しないプロセスまたは資源を指している",
                bent(|w| {
                    let (gone, _) = process(&mut w.k);
                    ok!(w.k, w.k.exit_process(gone, CODE));
                    w.k.timers.get_mut(w.timer).unwrap().process = gone;
                }),
            ),
            ("マッピングが昇順でない、または重なっている", bent(|w| mapping_mut(&mut w.k, w.p, 1).start = 2 * PAGE - 1)),
            (
                "実体つきで対応づけているバイト数が、表と合わない",
                bent(|w| {
                    let space = &mut process_mut(&mut w.k, w.p).space;
                    space.backed = space.backed.checked_add(PAGE).unwrap();
                }),
            ),
            ("マッピングが粒度に揃っていない", bent(|w| mapping_mut(&mut w.k, w.p, 1).last = 3 * PAGE - 2)),
            ("マッピングが粒度に揃っていない", bent(|w| mapping_mut(&mut w.k, w.p, 0).start = PAGE + 1)),
            ("マッピングが幅を超えている", bent(|w| mapping_mut(&mut w.k, w.p, 1).last = 0x1_0000_0fff)),
            (
                "予約だけのマッピングが権限を持っている",
                bent(|w| mapping_mut(&mut w.k, w.p, 0).source = MapSource::Reserved),
            ),
            (
                "マッピングが、解放済みの実体または実体の外を指している",
                bent(|w| w.k.backings.get_mut(w.backing).unwrap().len = 2 * PAGE - 1),
            ),
            (
                "マッピングが、解放済みの実体または実体の外を指している",
                bent(|w| assert!(w.k.backings.remove(w.backing).is_some())),
            ),
            ("実体の中の位置が揃っていない", bent(|w| mapping_mut(&mut w.k, w.p, 0).source = backed(w.backing, 1))),
            ("マッピングの数が上限を超えている", bent(|w| w.k.limits = w.k.limits.with_mappings(1))),
            (
                "保留が、解放済みの実体を指している",
                bent(|w| {
                    let gone = ok!(w.k, w.k.create_backing(w.p, PAGE));
                    ok!(w.k, w.k.release_backing(w.p, gone));
                    let running = w.permit.thread();
                    thread_mut(&mut w.k, running).run = Run::Running { worker: W0, stale: true, interrupted: false };
                    process_mut(&mut w.k, w.p).stale_runners = 1;
                    w.k.hold_back(w.p).unwrap();
                    process_mut(&mut w.k, w.p).space.limbo.push(gone).unwrap();
                }),
            ),
            (
                "保留に、同じ実体が二度入っている",
                bent(|w| {
                    let running = w.permit.thread();
                    thread_mut(&mut w.k, running).run = Run::Running { worker: W0, stale: true, interrupted: false };
                    process_mut(&mut w.k, w.p).stale_runners = 1;
                    w.k.hold_back(w.p).unwrap();
                    process_mut(&mut w.k, w.p).space.limbo.push(w.backing).unwrap();
                    process_mut(&mut w.k, w.p).space.limbo.push(w.backing).unwrap();
                }),
            ),
            ("実体の参照の数が一致しない", bent(|w| w.k.backings.get_mut(w.backing).unwrap().maps = 1)),
            ("実体を実行できる権限で見せているマッピングの数が一致しない", bent(|w| w.k.backings.get_mut(w.backing).unwrap().executable += 1)),
            ("実体の参照の数が一致しない", bent(|w| w.k.backings.get_mut(w.backing).unwrap().holds = 2)),
            ("実体の参照の数が一致しない", bent(|w| w.k.backings.get_mut(w.backing).unwrap().limbo = 1)),
            (
                "参照の無い実体が残っている",
                bent(|w| {
                    let lone = ok!(w.k, w.k.create_backing(w.p, PAGE));
                    process_mut(&mut w.k, w.p).backings.sub(lone).unwrap();
                    w.k.backings.get_mut(lone).unwrap().holds = 0;
                }),
            ),
            ("実体の合計バイト数が一致しない", bent(|w| w.k.backing_bytes += 1)),
            ("実体の合計バイト数が一致しない", bent(|w| w.k.limits = w.k.limits.with_backing_bytes(PAGE))),
            (
                "Effect の予約数が、状態から数えた数と一致しない",
                bent(|w| w.k.effects.corrupt_promised(w.k.effects.promised() - 1)),
            ),
            ("Effect のキューと予約が上限を超えている", bent(|w| w.k.effects.corrupt_limit(0))),
            ("Effect のキューと予約が上限を超えている", bent(|w| w.k.effects.corrupt_interrupts(u32::MAX))),
            ("キューの中の中断の要求の数が、数えている値と一致しない", bent(|w| w.k.effects.corrupt_interrupts(1))),
            (
                "キューの中の中断の要求が、中断を求めた実行中の実行を指していない",
                bent(|w| {
                    let thread = w.permit.thread();
                    ok!(w.k, w.k.preempt_thread(thread));
                    let entry = w.k.threads.get_mut(thread).unwrap();
                    entry.run = Run::Running { worker: w.permit.worker(), stale: false, interrupted: false };
                }),
            ),
            (
                "キューの中の中断の要求が、中断を求めた実行中の実行を指していない",
                bent(|w| {
                    let thread = w.permit.thread();
                    ok!(w.k, w.k.preempt_thread(thread));
                    w.k.threads.get_mut(thread).unwrap().run_gen += 1;
                }),
            ),
            ("表が、取り除いた番号を戻すための容量を持っていない", bent(|w| w.k.timers.corrupt_capacity())),
            ("表が、取り除いた番号を戻すための容量を持っていない", bent(|w| w.k.processes.corrupt_capacity())),
            ("実行権の表が、worker の上限ぶんの容量を持っていない", bent(|w| w.k.running.corrupt_capacity())),
            ("実行待ちの列が、スレッドの数ぶんの容量を持っていない", bent(|w| w.k.ready.corrupt_capacity())),
            ("Effect のキューが、上限ぶんの容量を持っていない", bent(|w| w.k.effects.corrupt_capacity())),
            ("通信路の端の保持数が一致しない", piped(|k, _, c| k.channels.get_mut(c).unwrap().corrupt_senders(2))),
            (
                "端の保持が無い通信路が残っている",
                piped(|k, p, c| {
                    process_mut(k, p).senders.sub(c).unwrap();
                    process_mut(k, p).receivers.sub(c).unwrap();
                    let channel = k.channels.get_mut(c).unwrap();
                    channel.corrupt_senders(0);
                    channel.receivers = 0;
                }),
            ),
            (
                "通信路の中身が容量を超えている",
                piped(|k, _, c| {
                    let channel = k.channels.get_mut(c).unwrap();
                    channel.capacity = 1;
                    k.channel_bytes = 1;
                }),
            ),
            (
                "通信路のメッセージの長さの合計が中身と一致しない",
                piped(|k, _, c| assert_eq!(k.channels.get_mut(c).unwrap().bytes.drain_into(&mut [0u8; 1]), 1)),
            ),
            (
                "受ける端の無い通信路に中身が残っている",
                piped(|k, p, c| {
                    process_mut(k, p).receivers.sub(c).unwrap();
                    k.channels.get_mut(c).unwrap().receivers = 0;
                }),
            ),
            (
                "通信路の通知の数が中身と一致しない",
                piped(|k, _, c| {
                    let readable = k.channels.get(c).unwrap().readable;
                    k.objects.get_mut(readable).unwrap().corrupt_count(0);
                }),
            ),
            (
                "通信路の通知の数が中身と一致しない",
                piped(|k, _, c| {
                    let writable = k.channels.get(c).unwrap().writable;
                    k.objects.get_mut(writable).unwrap().driven = false;
                }),
            ),
            ("通信路の記憶域のバイト数が、中身とメッセージの記録の合計と一致しない", piped(|k, _, c| k.channels.get_mut(c).unwrap().footprint -= 1)),
            ("プロセスが送って運ばれている資源の数が、通信路の中身から数え直した値と合わない", piped(|k, p, _| { let held = process_mut(k, p); let carried = held.objects.carried(); held.objects.corrupt_carried(carried + 1) })),
            ("通信路が持てるバイト数の合計が一致しない", piped(|k, _, _| k.channel_bytes += 1)),
            ("通信路が持てるバイト数の合計が一致しない", piped(|k, _, _| k.limits = k.limits.with_channel_bytes(1))),
            ("通信路が、容量ぶんの記憶域を持っていない", piped(|k, _, c| k.channels.get_mut(c).unwrap().frames.corrupt_capacity())),
            ("資源の固定数が一致しない", piped(|k, _, c| k.channels.get_mut(c).unwrap().frames.clear())),
            ("この状態も祖先も発行していない ID の項目がある", bent(|w| w.k.lineage = crate::id::Lineage::new(InstanceId::new(44)))),
            ("期限の登録順が、まだ配っていない番号である", bent(|w| {
                let first = w.k.due.get(0).unwrap().seq;
                w.k.seq = first;
            })),
            ("無い資源を指す記録がある", bent(|w| {
                let lone = event(&mut w.k, w.p);
                w.k.objects.remove(lone).unwrap();
            })),
            (
                "実体の参照の数が一致しない",
                piped(|k, p, _| {
                    let backing = ok!(k, k.create_backing(p, PAGE));
                    k.backings.get_mut(backing).unwrap().transit = 1;
                }),
            ),
        ]
    };
    for (at, (detail, k)) in cases.iter().enumerate() {
        assert_eq!(k.audit().map_err(|v| v.detail()), Err(*detail), "壊し方 {at}");
    }
    // audit.rs が報告しうる文言は、どれも上の壊し方を持つ。文言を足したら壊し方も足す。
    let stated: alloc::collections::BTreeSet<&str> =
        include_str!("audit.rs").split('"').skip(1).step_by(2).filter(|text| !text.is_ascii()).collect();
    let covered: alloc::collections::BTreeSet<&str> = cases.iter().map(|(detail, _)| *detail).collect();
    assert_eq!(stated, covered);
}

// ---- 通信路 ----

/// 一つのプロセスが両端を持つ、メッセージ 2 個 (各 8 バイトまで) の通信路。
fn pipe(k: &mut Kernel, p: ProcessId) -> ChannelCreated {
    ok!(k, k.create_channel(p, ChannelSpec::messages(2).each_up_to(8)))
}

/// 資源を運ぶメッセージが一つ入った通信路を持つ状態を作り、`change` で壊す。
fn piped(change: impl FnOnce(&mut Kernel, ProcessId, ChannelId)) -> Kernel {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let made = pipe(&mut k, p);
    let carried = event(&mut k, p);
    assert_eq!(ok!(k, k.send(p, made.channel(), b"abc", Some(Parcel::Object(carried)))), Sent::Accepted(3));
    change(&mut k, p, made.channel());
    k
}

fn take(k: &mut Kernel, p: ProcessId, c: ChannelId, room: usize) -> Result<(Vec<u8>, Option<Parcel>), Received> {
    let mut buffer = vec![0xEEu8; room];
    match ok!(k, k.receive(p, c, &mut buffer)) {
        Received::Data { bytes, parcel } => {
            let bytes = usize::try_from(bytes).unwrap();
            assert!(buffer[bytes..].iter().all(|byte| *byte == 0xEE), "受け取った長さの外へ書いた");
            buffer.truncate(bytes);
            Ok((buffer, parcel))
        }
        other @ (Received::Empty | Received::Ended) => Err(other),
    }
}

#[test]
fn audit_detects_a_channel_out_of_step() {
    assert_eq!(broken(&piped(|k, _, c| k.channels.get_mut(c).unwrap().corrupt_senders(2))), Invariant::ChannelKept);
    assert_eq!(broken(&piped(|k, _, _| k.channel_bytes += 1)), Invariant::ChannelKept);
}

#[test]
fn messages_keep_their_boundaries_and_order() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let made = pipe(&mut k, p);
    let c = made.channel();
    assert_eq!((k.observe().signal_count(made.readable()), k.observe().signal_count(made.writable())), (Ok(0), Ok(1)));
    assert_eq!(take(&mut k, p, c, 8), Err(Received::Empty));
    assert_eq!(k.send(p, c, b"123456789", None), Err(Error::Refused(Refusal::MessageTooLong)));
    assert_eq!(ok!(k, k.send(p, c, b"ab", None)), Sent::Accepted(2));
    assert_eq!((k.observe().signal_count(made.readable()), k.observe().signal_count(made.writable())), (Ok(1), Ok(1)));
    // 長さ 0 のメッセージも一つのメッセージである。
    assert_eq!(ok!(k, k.send(p, c, b"", None)), Sent::Accepted(0));
    assert_eq!(k.observe().signal_count(made.writable()), Ok(0));
    let before = k.snapshot().unwrap();
    assert_eq!(ok!(k, k.send(p, c, b"cd", None)), Sent::Full);
    assert_eq!(k.receive(p, c, &mut [0u8; 1]), Err(Error::Refused(Refusal::BufferTooSmall)));
    assert_eq!(k, before, "受け付けなかった送信と受信が状態を変えた");
    assert_eq!((k.observe().channel_queued(c), k.observe().next_message_len(c)), (Ok(2), Ok(Some(2))));
    assert_eq!(take(&mut k, p, c, 8), Ok((b"ab".to_vec(), None)));
    assert_eq!(k.observe().next_message_len(c), Ok(Some(0)));
    assert_eq!(k.observe().signal_count(made.writable()), Ok(1));
    assert_eq!(take(&mut k, p, c, 0), Ok((Vec::new(), None)));
    assert_eq!((k.observe().signal_count(made.readable()), k.observe().next_message_len(c)), (Ok(0), Ok(None)));
    // 満杯まで入れて取り出すことを繰り返しても、順序と内容は保たれる (入れ物は輪になっている)。
    for round in 0u8..20 {
        assert_eq!(ok!(k, k.send(p, c, &[round; 8], None)), Sent::Accepted(8));
        assert_eq!(ok!(k, k.send(p, c, &[round, 1, 2], None)), Sent::Accepted(3));
        assert_eq!(take(&mut k, p, c, 8), Ok((vec![round; 8], None)));
        assert_eq!(take(&mut k, p, c, 8), Ok((vec![round, 1, 2], None)));
    }
}

/// 長さの上限が 0 のメッセージの列は受け付ける (レビュー 40582d5 §7)。容量は 0 バイトで、数だけを持つ。
/// 数が 0 の列と、0 バイトの流れは拒む。
#[test]
fn a_channel_of_empty_messages_holds_only_their_count() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    assert_eq!(k.create_channel(p, ChannelSpec::messages(0).each_up_to(8)).map(|made| made.channel()), Err(Error::Refused(Refusal::BadChannelSpec)));
    assert_eq!(k.create_channel(p, ChannelSpec::stream(0)).map(|made| made.channel()), Err(Error::Refused(Refusal::BadChannelSpec)));
    let made = ok!(k, k.create_channel(p, ChannelSpec::messages(8).each_up_to(0)));
    let c = made.channel();
    assert_eq!(k.send(p, c, b"a", None), Err(Error::Refused(Refusal::MessageTooLong)));
    for _ in 0..8 {
        assert_eq!(ok!(k, k.send(p, c, b"", None)), Sent::Accepted(0));
    }
    assert_eq!(ok!(k, k.send(p, c, b"", None)), Sent::Full);
    assert_eq!((k.observe().signal_count(made.readable()), k.observe().signal_count(made.writable())), (Ok(1), Ok(0)));
    for _ in 0..8 {
        assert_eq!(take(&mut k, p, c, 0), Ok((Vec::new(), None)));
    }
    assert_eq!(take(&mut k, p, c, 0), Err(Received::Empty));
    assert_eq!((k.observe().signal_count(made.readable()), k.observe().signal_count(made.writable())), (Ok(0), Ok(1)));
    k.audit().unwrap();
}

#[test]
fn a_stream_takes_what_fits_and_has_no_boundaries() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let made = ok!(k, k.create_channel(p, ChannelSpec::stream(4)));
    let c = made.channel();
    assert_eq!(ok!(k, k.send(p, c, b"abcdef", None)), Sent::Accepted(4));
    assert_eq!(k.observe().signal_count(made.writable()), Ok(0));
    assert_eq!(ok!(k, k.send(p, c, b"ef", None)), Sent::Full);
    assert_eq!(take(&mut k, p, c, 3), Ok((b"abc".to_vec(), None)));
    assert_eq!(ok!(k, k.send(p, c, b"efgh", None)), Sent::Accepted(3));
    assert_eq!((k.observe().channel_queued(c), k.observe().next_message_len(c)), (Ok(4), Ok(Some(4))));
    assert_eq!(take(&mut k, p, c, 8), Ok((b"defg".to_vec(), None)));
    assert_eq!(take(&mut k, p, c, 8), Err(Received::Empty));
    assert_eq!(ok!(k, k.send(p, c, b"", None)), Sent::Accepted(0));
    let o = event(&mut k, p);
    assert_eq!(k.send(p, c, b"x", Some(Parcel::Object(o))), Err(Error::Refused(Refusal::ParcelOnStream)));
}

#[test]
fn readers_and_writers_wait_on_the_channel() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (reader, _) = thread(&mut k, p);
    let (writer, _) = thread(&mut k, p);
    let made = ok!(k, k.create_channel(p, ChannelSpec::stream(2)));
    watch_ends(&mut k, p, &made);
    let c = made.channel();
    assert_eq!(trap(&mut k, W0), reader);
    assert_eq!(wait_any(&mut k, reader, &[made.readable()]), WaitStart::Blocked);
    assert_eq!(ok!(k, k.send(p, c, b"hi", None)), Sent::Accepted(2));
    assert_eq!(drain(&mut k), vec![Effect::WaitDone { thread: reader, outcome: WaitOutcome::Signaled { index: 0 } }]);
    // 読める間は、何度待ってもすぐ成立する (数は中身が決める)。
    assert_eq!(wait_any(&mut k, reader, &[made.readable()]), WaitStart::Done(WaitOutcome::Signaled { index: 0 }));
    assert_eq!(trap(&mut k, W0), writer);
    assert_eq!(wait_any(&mut k, writer, &[made.writable()]), WaitStart::Blocked);
    assert_eq!(take(&mut k, p, c, 1), Ok((b"h".to_vec(), None)));
    assert_eq!(drain(&mut k), vec![Effect::WaitDone { thread: writer, outcome: WaitOutcome::Signaled { index: 0 } }]);
    // 通知の数は外からは変えられない。
    assert_eq!(k.signal(p, made.readable(), SignalOp::Set(0)), Err(Error::Refused(Refusal::DrivenObject)));
    assert_eq!(k.signal(p, made.writable(), SignalOp::Add(1)), Err(Error::Refused(Refusal::DrivenObject)));
    // タイマや I/O の通知先にもできない (kome の外の出来事で数が変わってしまう)。
    let driven = Err(Error::Refused(Refusal::DrivenObject));
    assert_eq!(k.create_timer(p, made.readable()).map(|_| ()), driven);
    assert_eq!(k.prepare_io(p, IoLinks::NONE.with_notify(made.writable())).map(|_| ()), driven);
    let both = IoLinks::NONE.with_target(made.readable()).with_notify(made.readable());
    assert_eq!(k.prepare_io(p, both).map(|_| ()), driven);
    // I/O の対象として生かしておくことはできる。
    let io = ok!(k, k.prepare_io(p, IoLinks::NONE.with_target(made.readable())));
    ok!(k, k.release_io(io));
}

/// 通信路を一つ作り、スレッドが「読める」と「書ける」の両方を待っている状態。
fn waiting_for_both_ends(spec: ChannelSpec) -> (Kernel, ProcessId, ThreadId, ChannelCreated) {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (both, _) = thread(&mut k, p);
    let made = ok!(k, k.create_channel(p, spec));
    watch_ends(&mut k, p, &made);
    assert_eq!(trap(&mut k, W0), both);
    assert_eq!(wait_for_both_ends(&mut k, both, &made), WaitStart::Blocked);
    (k, p, both, made)
}

/// 通信路の通知を待てるように、`process` に「読める」と「書ける」の保持を持たせる。
/// 通知を名指す待機は、保持しているプロセスのスレッドからだけ受け付ける。
fn watch_ends(k: &mut Kernel, process: ProcessId, made: &ChannelCreated) {
    ok!(k, k.retain_object(process, made.readable()));
    ok!(k, k.retain_object(process, made.writable()));
}

fn wait_for_both_ends(k: &mut Kernel, thread: ThreadId, made: &ChannelCreated) -> WaitStart {
    let started = k.wait(thread, &[made.readable(), made.writable()], WaitMode::All, Deadline::Never, Interruptible::No);
    ok!(k, started)
}

/// 読める通知と書ける通知の両方を待つ。二つの通知は、通信路の中身が変わった後の値を揃えてから判定する。
/// 片方だけ新しい値で判定すると、どの時点でも成り立っていない「両方」が成立してしまう。
#[test]
fn waiting_for_both_ends_never_mixes_old_and_new_levels() {
    let one = b"x".as_slice();
    for (tight, roomy) in [
        (ChannelSpec::stream(1), ChannelSpec::stream(2)),
        (ChannelSpec::messages(1).each_up_to(8), ChannelSpec::messages(2).each_up_to(8)),
    ] {
        // 容量 1: 空なら書けるだけ、満杯なら読めるだけ。両方が成り立つ時点は無い。
        let (mut k, p, _, made) = waiting_for_both_ends(tight);
        let c = made.channel();
        let levels = |k: &Kernel| (k.observe().signal_count(made.readable()), k.observe().signal_count(made.writable()));
        assert_eq!(ok!(k, k.send(p, c, one, None)), Sent::Accepted(1));
        assert_eq!((levels(&k), drain(&mut k)), ((Ok(1), Ok(0)), vec![]));
        assert_eq!(take(&mut k, p, c, 8), Ok((one.to_vec(), None)));
        assert_eq!((levels(&k), drain(&mut k)), ((Ok(0), Ok(1)), vec![]));

        // 容量 2 に一つ入れば、読めて書ける。このときは成立する。
        let (mut k, p, both, made) = waiting_for_both_ends(roomy);
        let c = made.channel();
        let done = vec![Effect::WaitDone { thread: both, outcome: WaitOutcome::AllSignaled }];
        assert_eq!(ok!(k, k.send(p, c, one, None)), Sent::Accepted(1));
        assert_eq!(drain(&mut k), done);
        // 満杯から一つ取り出して、読めて書ける状態へ戻るときも成立する。
        assert_eq!(ok!(k, k.send(p, c, one, None)), Sent::Accepted(1));
        assert_eq!(wait_for_both_ends(&mut k, both, &made), WaitStart::Blocked);
        assert_eq!(take(&mut k, p, c, 1), Ok((one.to_vec(), None)));
        assert_eq!(drain(&mut k), done);
    }
}

#[test]
fn a_closed_end_is_seen_by_the_other_side() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let made = pipe(&mut k, p);
    let c = made.channel();
    ok!(k, k.retain_channel(q, c, End::Receive));
    ok!(k, k.release_channel(p, c, End::Receive));
    assert_eq!(k.receive(p, c, &mut [0u8; 8]), Err(Error::Refused(Refusal::NotHeld)));
    assert_eq!(k.send(q, c, b"x", None), Err(Error::Refused(Refusal::NotHeld)));
    assert_eq!(ok!(k, k.send(p, c, b"last", None)), Sent::Accepted(4));
    // 送る端が無くなっても、残りは読める。読み切ると終わりが分かる。
    ok!(k, k.release_channel(p, c, End::Send));
    assert_eq!(k.release_channel(p, c, End::Send), Err(Error::Refused(Refusal::NotHeld)));
    assert_eq!(k.retain_channel(p, c, End::Send), Err(Error::Refused(Refusal::EndClosed)));
    assert_eq!(take(&mut k, q, c, 8), Ok((b"last".to_vec(), None)));
    assert_eq!(take(&mut k, q, c, 8), Err(Received::Ended));
    assert_eq!(k.observe().signal_count(made.readable()), Ok(1), "終わりは「読める」として通知する");
    // 最後の端が無くなると回収し、通知の資源も破棄する。
    assert_eq!(k.census().channels(), 1);
    ok!(k, k.release_channel(q, c, End::Receive));
    assert_eq!(k.census().channels(), 0);
    assert_eq!(k.observe().channel_queued(c), Err(Error::Stale(Tag::Channel)));
    assert_eq!(
        drain(&mut k),
        vec![Effect::ObjectReclaimed { object: made.readable() }, Effect::ObjectReclaimed { object: made.writable() }]
    );
}

#[test]
fn a_channel_without_receivers_drops_its_content() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let made = pipe(&mut k, p);
    let c = made.channel();
    let carried = event(&mut k, p);
    assert_eq!(ok!(k, k.send(p, c, b"abc", Some(Parcel::Object(carried)))), Sent::Accepted(3));
    assert_eq!(ok!(k, k.send(p, c, b"de", None)), Sent::Accepted(2));
    assert_eq!(k.observe().signal_count(made.writable()), Ok(0));
    ok!(k, k.release_channel(p, c, End::Receive));
    // 運んでいた保持は誰にも渡らずに手放され、資源は破棄される。
    assert_eq!(drain(&mut k), vec![Effect::ObjectReclaimed { object: carried }]);
    assert_eq!((k.observe().channel_queued(c), k.observe().signal_count(made.writable())), (Ok(0), Ok(1)));
    assert_eq!(ok!(k, k.send(p, c, b"x", None)), Sent::NoReceiver);
    assert_eq!(k.observe().channel_queued(c), Ok(0));
    assert_eq!(k.retain_channel(p, c, End::Receive), Err(Error::Refused(Refusal::EndClosed)));
}

#[test]
fn a_message_carries_a_hold_from_sender_to_receiver() {
    let mut k = kernel_with(Limits::DEFAULT.with_holdings(2));
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let c = pipe(&mut k, p).channel();
    ok!(k, k.retain_channel(q, c, End::Receive));
    let o = event(&mut k, p);
    let b = ok!(k, k.create_backing(p, PAGE));
    // 持っていない資源は送れない。
    assert_eq!(k.send(q, c, b"", Some(Parcel::Object(o))), Err(Error::Refused(Refusal::NotHeld)));
    ok!(k, k.retain_channel(q, c, End::Send));
    assert_eq!(k.send(q, c, b"", Some(Parcel::Object(o))), Err(Error::Refused(Refusal::NotHeld)));
    assert_eq!(k.send(q, c, b"", Some(Parcel::Backing(b))), Err(Error::Refused(Refusal::NotHeld)));
    assert_eq!(ok!(k, k.send(p, c, b"obj", Some(Parcel::Object(o)))), Sent::Accepted(3));
    assert_eq!(ok!(k, k.send(p, c, b"mem", Some(Parcel::Backing(b)))), Sent::Accepted(3));
    // 送り手の保持は移った。運ばれている間、資源は破棄されない。
    assert_eq!(k.release_object(p, o), Err(Error::Refused(Refusal::NotHeld)));
    assert_eq!(k.release_backing(p, b), Err(Error::Refused(Refusal::NotHeld)));
    assert!(drain(&mut k).is_empty());
    assert_eq!((k.observe().signal_count(o), k.observe().backing_len(b)), (Ok(0), Ok(PAGE)));
    // 受け手が保持を増やせなければ、メッセージは残る。
    let (first, second) = (event(&mut k, q), event(&mut k, q));
    let before = k.snapshot().unwrap();
    assert_eq!(k.receive(q, c, &mut [0u8; 8]), Err(Error::Exhausted(Resource::Holdings)));
    assert_eq!(k, before);
    ok!(k, k.release_object(q, first));
    ok!(k, k.release_object(q, second));
    let _ = drain(&mut k);
    assert_eq!(take(&mut k, q, c, 8), Ok((b"obj".to_vec(), Some(Parcel::Object(o)))));
    assert_eq!(take(&mut k, q, c, 8), Ok((b"mem".to_vec(), Some(Parcel::Backing(b)))));
    assert!(drain(&mut k).is_empty());
    // 受け手が最後の保持者になった。
    ok!(k, k.release_object(q, o));
    ok!(k, k.release_backing(q, b));
    assert_eq!(drain(&mut k), vec![Effect::ObjectReclaimed { object: o }, Effect::BackingReclaimed { backing: b }]);
}

#[test]
fn a_carried_backing_is_released_when_nobody_can_receive_it() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let c = pipe(&mut k, p).channel();
    let b = ok!(k, k.create_backing(p, PAGE));
    assert_eq!(ok!(k, k.send(p, c, b"", Some(Parcel::Backing(b)))), Sent::Accepted(0));
    assert!(drain(&mut k).is_empty());
    ok!(k, k.release_channel(p, c, End::Receive));
    assert_eq!(drain(&mut k), vec![Effect::BackingReclaimed { backing: b }]);
}

#[test]
fn a_carried_resource_counts_against_the_holdings_of_its_sender() {
    // 自前レビュー 538391c S2: 作っては自分の通信路へ送ると、保持は増えないまま資源だけが増えた。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    ok!(k, k.set_quota(p, Quota::UNLIMITED.with_holdings(4)));
    let c = ok!(k, k.create_channel(p, ChannelSpec::messages(64).each_up_to(0))).channel();
    let mut parked = Vec::new();
    let refused = loop {
        let o = match k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)) {
            Ok(o) => o,
            Err(error) => break error,
        };
        assert_eq!(ok!(k, k.send(p, c, &[], Some(Parcel::Object(o)))), Sent::Accepted(0));
        parked.push(o);
    };
    assert_eq!((refused, parked.len()), (Error::Exhausted(Resource::Holdings), 4));
    k.audit().unwrap();
    // 実体も同じ上限に数える (種類ごとの一覧に、運ばれている数を足す)。
    let b = ok!(k, k.create_backing(p, PAGE));
    ok!(k, k.retain_backing(p, b));
    assert_eq!(ok!(k, k.send(p, c, &[], Some(Parcel::Backing(b)))), Sent::Accepted(0));
    for _ in 0..2 {
        let more = ok!(k, k.create_backing(p, PAGE));
        assert_eq!(ok!(k, k.send(p, c, &[], Some(Parcel::Backing(more)))), Sent::Accepted(0));
    }
    // 実体は、保持している b の 1 種類と運ばれている 3 つで上限ちょうど。新しい種類は作れない。
    assert_eq!(k.create_backing(p, PAGE), Err(Error::Exhausted(Resource::Holdings)));
    // b の参照を二つにして一つだけ送ると、種類は残ったまま運ばれている数が増えて上限を超えるので、
    // 何も変えずに拒否する。最後の一つを送るなら和は変わらない。
    ok!(k, k.retain_backing(p, b));
    let before = k.snapshot().unwrap();
    assert_eq!(k.send(p, c, &[], Some(Parcel::Backing(b))), Err(Error::Exhausted(Resource::Holdings)));
    assert_eq!(k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)), Err(Error::Exhausted(Resource::Holdings)));
    assert_eq!(k, before);
    // 自分へ送った資源は、運ばれている一つ分の場所で受け取れる。
    assert_eq!(take(&mut k, p, c, 0), Ok((Vec::new(), Some(Parcel::Object(parked[0])))));
    k.audit().unwrap();
    ok!(k, k.release_object(p, parked[0]));
    let _ = drain(&mut k);
    // 届いて手放すと、新しい種類を一つ作れる。
    let fresh = event(&mut k, p);
    // 別のプロセスが受けるなら、届いた時点で送り手の数が減る。
    ok!(k, k.retain_channel(q, c, End::Receive));
    assert_eq!(take(&mut k, q, c, 0), Ok((Vec::new(), Some(Parcel::Object(parked[1])))));
    let second = event(&mut k, p);
    k.audit().unwrap();
    // 受け手の側が溢れて受け取れなければ、送り手の数も戻して何も変えない。
    ok!(k, k.set_quota(q, Quota::UNLIMITED.with_holdings(1)));
    let before = k.snapshot().unwrap();
    assert_eq!(k.receive(q, c, &mut []), Err(Error::Exhausted(Resource::Holdings)));
    assert_eq!(k, before);
    // 誰も受けられなくなって捨てられた中身も、送り手の数から外れる。
    ok!(k, k.release_channel(q, c, End::Receive));
    ok!(k, k.release_channel(p, c, End::Receive));
    let _ = drain(&mut k);
    k.audit().unwrap();
    for object in [fresh, second] {
        ok!(k, k.release_object(p, object));
    }
    ok!(k, k.release_backing(p, b));
    ok!(k, k.release_backing(p, b));
    let _ = drain(&mut k);
    let again: Vec<ObjectId> = (0..4).map(|_| event(&mut k, p)).collect();
    assert_eq!(again.len(), 4);
    assert_eq!(k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)), Err(Error::Exhausted(Resource::Holdings)));
    k.audit().unwrap();
}

/// 割り当てを今の使用量より下げても、操作の全体で使用量が増えなければ拒まない (レビュー 3d324ba §1)。
/// 最後の保持の送り出しと、自分が送った資源の受け取りは、種類数と運ばれている数の和を変えない。資源の種類
/// (待機可能な資源・実体)、元の状態と写しから復元した状態、割り当て 0 (使用量 1) と 1 (使用量 2) の 16 通りで
/// 受理し、使用量が変わらないことを確かめる。同じ割り当ての下で増やす操作は、何も変えずに拒む。
#[test]
fn a_lowered_quota_refuses_only_operations_that_grow_the_count() {
    #[derive(Clone, Copy, Debug)]
    enum What {
        Object,
        Backing,
    }
    let mut accepted = 0;
    for what in [What::Object, What::Backing] {
        for receiving in [false, true] {
            for restored in [false, true] {
                for used in [1u32, 2] {
                    let mut k = kernel();
                    let (p, _) = process(&mut k);
                    let c = ok!(k, k.create_channel(p, ChannelSpec::messages(64).each_up_to(0))).channel();
                    let parcels: Vec<Parcel> = (0..used)
                        .map(|_| match what {
                            What::Object => Parcel::Object(ok!(k, k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)))),
                            What::Backing => Parcel::Backing(ok!(k, k.create_backing(p, PAGE))),
                        })
                        .collect();
                    let first = parcels[0];
                    if receiving {
                        assert_eq!(ok!(k, k.send(p, c, &[], Some(first))), Sent::Accepted(0));
                    }
                    ok!(k, k.set_quota(p, Quota::UNLIMITED.with_holdings(used - 1)));
                    if restored {
                        k = k.snapshot().unwrap().restore(InstanceId::new(2)).unwrap().0;
                    }
                    let usage = |k: &Kernel| match what {
                        What::Object => k.processes.get(p).map(|entry| entry.objects.used()),
                        What::Backing => k.processes.get(p).map(|entry| entry.backings.used()),
                    };
                    assert_eq!(usage(&k), Some(u64::from(used)));
                    // 増やす操作は、何も変えずに拒む。
                    let before = k.snapshot().unwrap();
                    let grow = match what {
                        What::Object => k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)).map(|_| ()),
                        What::Backing => k.create_backing(p, PAGE).map(|_| ()),
                    };
                    assert_eq!(grow, Err(Error::Exhausted(Resource::Holdings)), "{what:?} {receiving} {restored} {used}");
                    assert_eq!(k, before);
                    // 増やさない操作は受理する。
                    if receiving {
                        let mut buffer = [0xeeu8; 4];
                        assert_eq!(k.receive(p, c, &mut buffer), Ok(Received::Data { bytes: 0, parcel: Some(first) }), "{what:?} {restored} {used}");
                        assert_eq!(buffer, [0xee; 4]);
                    } else {
                        assert_eq!(k.send(p, c, &[], Some(first)), Ok(Sent::Accepted(0)), "{what:?} {restored} {used}");
                    }
                    assert_eq!(usage(&k), Some(u64::from(used)));
                    k.audit().unwrap();
                    accepted += 1;
                    // 二つ持つ資源の一つを送ると和が増えるので、何も変えずに拒む。
                    if !receiving {
                        continue;
                    }
                    ok!(k, k.set_quota(p, Quota::UNLIMITED));
                    match first {
                        Parcel::Object(object) => ok!(k, k.retain_object(p, object)),
                        Parcel::Backing(backing) => ok!(k, k.retain_backing(p, backing)),
                    }
                    ok!(k, k.set_quota(p, Quota::UNLIMITED.with_holdings(used - 1)));
                    let before = k.snapshot().unwrap();
                    assert_eq!(k.send(p, c, &[], Some(first)), Err(Error::Exhausted(Resource::Holdings)));
                    assert_eq!(k, before);
                }
            }
        }
    }
    assert_eq!(accepted, 16);
}

#[test]
fn a_carried_resource_outlives_its_sender() {
    // 送ったプロセスが先に回収されても、運ばれている資源は受け手へ届き、数は誰からも引かない。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let c = pipe(&mut k, q).channel();
    ok!(k, k.retain_channel(p, c, End::Send));
    let o = event(&mut k, p);
    assert_eq!(ok!(k, k.send(p, c, b"x", Some(Parcel::Object(o)))), Sent::Accepted(1));
    ok!(k, k.exit_process(p, ExitCode::new(0)));
    let _ = drain(&mut k);
    assert!(k.process_phase(p).is_err());
    k.audit().unwrap();
    assert_eq!(take(&mut k, q, c, 1), Ok((b"x".to_vec(), Some(Parcel::Object(o)))));
    k.audit().unwrap();
}

#[test]
fn process_exit_closes_its_ends() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let made = pipe(&mut k, p);
    let c = made.channel();
    ok!(k, k.retain_channel(q, c, End::Send));
    ok!(k, k.release_channel(p, c, End::Send));
    assert_eq!(ok!(k, k.send(q, c, b"bye", None)), Sent::Accepted(3));
    ok!(k, k.exit_process(q, ExitCode::new(0)));
    let _ = drain(&mut k);
    // 終了したプロセスの送る端は閉じ、受け手は残りを読んでから終わりを知る。
    assert_eq!(take(&mut k, p, c, 8), Ok((b"bye".to_vec(), None)));
    assert_eq!(take(&mut k, p, c, 8), Err(Received::Ended));
    ok!(k, k.exit_process(p, ExitCode::new(0)));
    assert_eq!(k.census().channels(), 0);
    let _ = drain(&mut k);
    assert!(is_empty(&k));
}

/// 通信路の通知を保持して待つスレッド一つと、通信路を持つ別のプロセス。中身は `fill` バイト。
fn retained_notifications(fill: &[u8]) -> (Kernel, ProcessId, ThreadId, ChannelCreated) {
    let mut k = kernel();
    let (owner, _) = process(&mut k);
    let (watcher, _) = process(&mut k);
    let (t, _) = thread(&mut k, watcher);
    let made = ok!(k, k.create_channel(owner, ChannelSpec::stream(2)));
    ok!(k, k.retain_object(watcher, made.readable()));
    ok!(k, k.retain_object(watcher, made.writable()));
    if !fill.is_empty() {
        assert_eq!(ok!(k, k.send(owner, made.channel(), fill, None)), Sent::Accepted(2));
    }
    assert_eq!(trap(&mut k, W0), t);
    (k, owner, t, made)
}

/// 両端が無くなった後も、保持された通知は終端の状態 (読める・書ける) を表し、待機は成立する。
/// 閉じる順、中身の有無、待つ通知のどの組でも同じである (e7323e7 レビュー §1)。
#[test]
fn the_last_close_leaves_retained_notifications_at_their_final_levels() {
    for fill in [&b""[..], &b"xy"[..]] {
        for order in [[End::Send, End::Receive], [End::Receive, End::Send]] {
            for (targets, mode) in [(0b01, WaitMode::Any), (0b10, WaitMode::Any), (0b11, WaitMode::All)] {
                let case = (fill, order, targets, mode);
                let (mut k, owner, t, made) = retained_notifications(fill);
                let ends = [made.readable(), made.writable()];
                let picked: Vec<ObjectId> = (0..2).filter(|i| targets & (1 << i) != 0).map(|i| ends[i]).collect();
                let started = ok!(k, k.wait(t, &picked, mode, Deadline::Never, Interruptible::No));
                for end in order {
                    ok!(k, k.release_channel(owner, made.channel(), end));
                }
                assert_eq!(k.census().channels(), 0, "{case:?}");
                assert_eq!(ends.map(|end| k.observe().signal_count(end)), [Ok(1), Ok(1)], "{case:?}");
                let woken = drain(&mut k).into_iter().filter(|e| matches!(e, Effect::WaitDone { thread, .. } if *thread == t)).count();
                let blocked = matches!(started, WaitStart::Blocked);
                assert_eq!(woken, usize::from(blocked), "{case:?}: 待機者が起きない");
                assert!(!matches!(k.threads.get(t).map(|thread| &thread.run), Some(crate::thread::Run::Blocked(_))), "{case:?}");
            }
        }
    }
}

/// 満杯の通信路を持つプロセスが終わると、通知を保持して書けるのを待つスレッドと、両方を待つ
/// スレッドがどちらも起きる。終了は送る端、受ける端の順に外す (e7323e7 レビュー §1)。
#[test]
fn process_exit_wakes_those_waiting_on_retained_notifications() {
    let (mut k, owner, writer, made) = retained_notifications(b"xy");
    let watcher = k.threads.get(writer).unwrap().process;
    let (both, _) = thread(&mut k, watcher);
    assert_eq!(trap(&mut k, W0), both);
    assert_eq!(wait_any(&mut k, writer, &[made.writable()]), WaitStart::Blocked);
    assert_eq!(wait_for_both_ends(&mut k, both, &made), WaitStart::Blocked);
    ok!(k, k.exit_process(owner, ExitCode::new(0)));
    assert_eq!([made.readable(), made.writable()].map(|end| k.observe().signal_count(end)), [Ok(1), Ok(1)]);
    let woken: Vec<Effect> = drain(&mut k).into_iter().filter(|e| matches!(e, Effect::WaitDone { .. })).collect();
    assert_eq!(
        woken,
        vec![
            Effect::WaitDone { thread: writer, outcome: WaitOutcome::Signaled { index: 0 } },
            Effect::WaitDone { thread: both, outcome: WaitOutcome::AllSignaled },
        ]
    );
}

#[test]
fn channels_are_bounded_by_the_limits() {
    // メッセージの列 2 通 × 8 バイトは、中身 16 バイトと記録 2 × 48 バイトで 112 バイト。流れの 8 バイトと合わせて上限ちょうど。
    let mut k = kernel_with(Limits::DEFAULT.with_channels(2).with_channel_bytes(120));
    let (p, _) = process(&mut k);
    for bad in [ChannelSpec::messages(0).each_up_to(8), ChannelSpec::stream(0)] {
        assert_eq!(k.create_channel(p, bad), Err(Error::Refused(Refusal::BadChannelSpec)));
    }
    let before = k.snapshot().unwrap();
    assert_eq!(k.create_channel(p, ChannelSpec::stream(121)), Err(Error::Exhausted(Resource::ChannelBytes)));
    assert_eq!(k.create_channel(p, ChannelSpec::messages(3).each_up_to(0)), Err(Error::Exhausted(Resource::ChannelBytes)));
    assert_eq!(k, before);
    let first = ok!(k, k.create_channel(p, ChannelSpec::messages(2).each_up_to(8))).channel();
    ok!(k, k.create_channel(p, ChannelSpec::stream(8)));
    assert_eq!(k.create_channel(p, ChannelSpec::stream(1)), Err(Error::Exhausted(Resource::ChannelBytes)));
    // 回収すると、数もバイト数も戻る。
    ok!(k, k.release_channel(p, first, End::Send));
    ok!(k, k.release_channel(p, first, End::Receive));
    ok!(k, k.create_channel(p, ChannelSpec::stream(40)));
    assert_eq!(k.create_channel(p, ChannelSpec::messages(1).each_up_to(0)), Err(Error::Exhausted(Resource::Channels)));
}

/// レビュー 538391c §S1: 長さ 0 のメッセージの列も、一通ごとの記録を上限と割り当てに数える。
#[test]
fn the_frame_records_of_a_channel_count_against_its_limits() {
    let frame = ChannelSpec::FRAME_BYTES;
    let mut k = kernel_with(Limits::DEFAULT.with_channel_bytes(8 * frame + 4));
    let (p, _) = process(&mut k);
    ok!(k, k.set_quota(p, Quota::UNLIMITED.with_channel_bytes(0)));
    let before = k.snapshot().unwrap();
    assert_eq!(k.create_channel(p, ChannelSpec::messages(1).each_up_to(0)).map(|made| made.channel()), Err(Error::Exhausted(Resource::ChannelBytes)));
    assert_eq!(k.create_channel(p, ChannelSpec::messages(u32::MAX).each_up_to(0)).map(|made| made.channel()), Err(Error::Exhausted(Resource::ChannelBytes)));
    assert_eq!(k, before);
    ok!(k, k.set_quota(p, Quota::UNLIMITED.with_channel_bytes(4 * frame + 4)));
    assert_eq!(k.create_channel(p, ChannelSpec::messages(5).each_up_to(0)).map(|made| made.channel()), Err(Error::Exhausted(Resource::ChannelBytes)));
    let made = ok!(k, k.create_channel(p, ChannelSpec::messages(4).each_up_to(1)));
    k.audit().unwrap();
    // 割り当ては使い切った。全体の上限の残り (4 通ぶん) も、別のプロセスが記録だけで使い切れる。
    let (q, _) = process(&mut k);
    assert_eq!(k.create_channel(q, ChannelSpec::messages(4).each_up_to(1)).map(|made| made.channel()), Err(Error::Exhausted(Resource::ChannelBytes)));
    let other = ok!(k, k.create_channel(q, ChannelSpec::messages(4).each_up_to(0)));
    k.audit().unwrap();
    // 回収すると記録の分も戻る。
    ok!(k, k.release_channel(p, made.channel(), End::Send));
    ok!(k, k.release_channel(p, made.channel(), End::Receive));
    ok!(k, k.release_channel(q, other.channel(), End::Send));
    ok!(k, k.release_channel(q, other.channel(), End::Receive));
    assert_eq!(k.channel_bytes, 0);
    k.audit().unwrap();
}

#[test]
fn a_restored_state_carries_the_channel_content() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let c = pipe(&mut k, p).channel();
    let o = event(&mut k, p);
    assert_eq!(ok!(k, k.send(p, c, b"keep", Some(Parcel::Object(o)))), Sent::Accepted(4));
    let mut copy = k.snapshot().unwrap().restore(InstanceId::new(2)).unwrap().0;
    copy.audit().unwrap();
    assert_eq!(take(&mut copy, p, c, 8), Ok((b"keep".to_vec(), Some(Parcel::Object(o)))));
    // 復元した状態でも、送信は確保済みの容量の中で進む。
    assert_eq!(ok!(copy, copy.send(p, c, &[7; 8], None)), Sent::Accepted(8));
    assert_eq!(ok!(copy, copy.send(p, c, &[8; 8], None)), Sent::Accepted(8));
    assert_eq!(take(&mut k, p, c, 8), Ok((b"keep".to_vec(), Some(Parcel::Object(o)))));
}

// ---- 値の読み出し ----

#[test]
fn accessors_return_what_was_stored() {
    assert_eq!(kernel_with(Limits::DEFAULT).instance(), InstanceId::new(1));
    assert_eq!(InstanceId::new(7).get(), 7);
    assert_eq!(WorkerId::new(5).get(), 5);
    assert_eq!(ExitCode::new(9).get(), 9);
    assert_eq!(HostError::new(7).get(), 7);
    let spec = SignalSpec::new(SignalMode::Consume, 5).starting_at(3);
    assert_eq!((spec.mode(), spec.initial(), spec.max()), (SignalMode::Consume, 3, 5));
}

#[test]
fn the_census_counts_every_kind_of_resource() {
    let mut w = world();
    let (q, _) = process(&mut w.k);
    ok!(w.k, w.k.create_backing(q, PAGE));
    ok!(w.k, w.k.retain_object(q, w.event));
    let second = ok!(w.k, w.k.create_timer(q, w.event));
    ok!(w.k, w.k.prepare_io(q, IoLinks::NONE));
    let census = w.k.census();
    assert_eq!(census.processes(), 2);
    assert_eq!(census.threads(), 3);
    // 待機用の資源 1、プロセスの終了通知 2、スレッドの終了通知 3。
    assert_eq!(census.objects(), 6);
    assert_eq!(census.backings(), 2);
    assert_eq!(census.timers(), 2);
    assert_eq!(census.ios(), 2);
    assert_eq!(w.k.thread_count(w.p), Ok(3));
    assert_eq!(w.k.thread_count(q), Ok(0));
    ok!(w.k, w.k.drop_timer(second));
    assert_eq!(w.k.census().timers(), 1);
}

#[test]
fn run_counts_follow_grants() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (first, _) = thread(&mut k, p);
    thread(&mut k, p);
    thread(&mut k, p);
    assert_eq!((k.ready_count(), k.running_count()), (3, 0));
    let _lent = [ok!(k, k.grant(W0)).unwrap(), ok!(k, k.grant(W1)).unwrap()];
    assert_eq!((k.ready_count(), k.running_count()), (1, 2));
    assert_eq!(ok!(k, k.suspend_thread(first)), 0);
    assert_eq!(ok!(k, k.suspend_thread(first)), 1);
    assert_eq!(k.suspend_count(first), Ok(2));
}

#[test]
fn the_map_generation_counts_changes() {
    let mut w = world();
    let before = w.k.map_generation(w.p).unwrap();
    assert_eq!(before.get(), 2);
    ok!(w.k, w.k.unmap(w.p, range(0x2000, PAGE)));
    assert_eq!(w.k.map_generation(w.p).unwrap().get(), 3);
}

// ---- 境界 ----

#[test]
fn registration_numbers_are_distinct_and_increase() {
    let mut w = world();
    let second = ok!(w.k, w.k.create_timer(w.p, w.event));
    ok!(w.k, w.k.arm_timer(second, at(200), None));
    let mut due: Vec<(Instant, u64)> = w.k.due.iter().map(|entry| (entry.at, entry.seq)).collect();
    due.sort_unstable();
    let seqs: Vec<u64> = due.iter().map(|(_, seq)| *seq).collect();
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "{seqs:?}");
}

#[test]
fn the_deadline_heap_keeps_every_booking_at_its_place() {
    // 自前レビュー 538391c P1: 期限の列はヒープで、待機とタイマは列の中の自分の位置を覚えている。
    // 入れる・外す・先頭を取り出すを混ぜても、audit (ヒープの順序と位置の記録) が通り、期限は
    // (時刻, 登録順) の順に来る。
    let mut k = kernel_with(Limits::DEFAULT.with_min_period(Period::MIN));
    let (p, _) = process(&mut k);
    let e = event(&mut k, p);
    let timers: Vec<TimerId> = (0..64).map(|_| ok!(k, k.create_timer(p, e))).collect();
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut armed: Vec<Option<u64>> = vec![None; timers.len()];
    for round in 0..rounds_or(2_000, 200) {
        let pick = usize::try_from(next() % 64).unwrap();
        if next() % 3 == 0 {
            assert_eq!(ok!(k, k.disarm_timer(timers[pick])), armed[pick].is_some());
            armed[pick] = None;
        } else {
            let when = k.now().nanos() + 1 + next() % 500;
            ok!(k, k.arm_timer(timers[pick], at(when), None));
            armed[pick] = Some(when);
        }
        if round % 50 == 49 {
            // 来るはずの期限を、(時刻, 登録順) の順に一つずつ確かめる。
            let soonest = armed.iter().flatten().min().copied();
            assert_eq!(k.next_deadline(), soonest.map(at));
            if let Some(soonest) = soonest {
                assert!(!ok!(k, k.advance(at(soonest))).more());
                for slot in &mut armed {
                    if slot.is_some_and(|when| when <= soonest) {
                        *slot = None;
                    }
                }
            }
        }
        k.audit().unwrap();
    }
    // 残りを全部取り出すと列は空になる。
    while ok!(k, k.advance(at(u64::MAX))).more() {}
    assert_eq!(k.next_deadline(), None);
    assert!(k.due.is_empty());
    let before = DueEntry { at: at(5), seq: 2, what: Due::Timer(timers[0]) };
    assert!(before.before(&DueEntry { at: at(5), seq: 3, ..before }) && before.before(&DueEntry { at: at(6), seq: 1, ..before }));
    assert!(!before.before(&before));
}

#[test]
fn the_deadline_heap_refuses_an_owner_that_disagrees_while_it_moves_entries() {
    // 列を並べ直すとき、動かした項目の持ち主の記録に位置を書く。持ち主が待機していない (記録が無い) か、
    // 記録の時刻と登録順が項目と違えば、内部の障害として拒む。world の列は [待機 (100), タイマ (200)] で、
    // 50 に仕掛けたタイマは先頭まで上り、待機の項目と入れ替わる。
    let mut w = world();
    let early = ok!(w.k, w.k.create_timer(w.p, w.event));
    thread_mut(&mut w.k, w.blocked).run = Run::Servicing;
    assert_eq!(w.k.arm_timer(early, at(50), None), Err(Error::Broken(Invariant::TimeOrder)));
    let mut w = world();
    let early = ok!(w.k, w.k.create_timer(w.p, w.event));
    let wait = wait_mut(&mut w.k, w.blocked);
    wait.due = wait.due.map(|booking| crate::due::Booking { at: at(101), ..booking });
    assert_eq!(w.k.arm_timer(early, at(50), None), Err(Error::Broken(Invariant::TimeOrder)));
    // 空の列から先頭を外しても何も返らない。
    let mut k = kernel();
    assert_eq!(k.due_pop(), Ok(None));
    assert_eq!(k.due_first(), None);
}

#[test]
fn audit_detects_a_deadline_of_a_thread_that_does_not_wait() {
    // 実行待ちのスレッドの期限が列にある (待機していないので、持ち主の記録が無い)。
    let mut w = world();
    let stray = crate::kernel::DueEntry { at: at(1000), seq: 999, what: crate::kernel::Due::Wait(w.ready) };
    w.k.due.push(stray).unwrap();
    assert_eq!(broken(&w.k), Invariant::TimeOrder);
}

#[test]
fn a_parcel_that_cannot_land_stays_carried_by_its_sender() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let c = ok!(k, k.create_channel(p, ChannelSpec::messages(4).each_up_to(0))).channel();
    ok!(k, k.retain_channel(q, c, End::Receive));
    // 受け手の実体の一覧が上限なら、届いた実体を受け取れず、送り手の運ばれている数も戻して何も変えない。
    let b = ok!(k, k.create_backing(p, PAGE));
    assert_eq!(ok!(k, k.send(p, c, &[], Some(Parcel::Backing(b)))), Sent::Accepted(0));
    let _own = ok!(k, k.create_backing(q, PAGE));
    ok!(k, k.set_quota(q, Quota::UNLIMITED.with_holdings(1)));
    let before = k.snapshot().unwrap();
    assert_eq!(k.receive(q, c, &mut []), Err(Error::Exhausted(Resource::Holdings)));
    assert_eq!(k, before);
    k.audit().unwrap();
    ok!(k, k.set_quota(q, Quota::UNLIMITED));
    // 受け手で保持の数が溢れるなら HoldOverflow で拒み、何も変えない (実体と待機可能な資源のそれぞれ)。
    let holds = k.backings.get(b).unwrap().holds;
    k.backings.get_mut(b).unwrap().holds = u32::MAX;
    let before = k.snapshot().unwrap();
    assert_eq!(k.receive(q, c, &mut []), Err(Error::Refused(Refusal::HoldOverflow)));
    assert_eq!(k, before);
    k.backings.get_mut(b).unwrap().holds = holds;
    assert_eq!(take(&mut k, q, c, 0), Ok((Vec::new(), Some(Parcel::Backing(b)))));
    let o = event(&mut k, p);
    assert_eq!(ok!(k, k.send(p, c, &[], Some(Parcel::Object(o)))), Sent::Accepted(0));
    let handles = k.objects.get(o).unwrap().handles;
    k.objects.get_mut(o).unwrap().handles = u32::MAX;
    let before = k.snapshot().unwrap();
    assert_eq!(k.receive(q, c, &mut []), Err(Error::Refused(Refusal::HoldOverflow)));
    assert_eq!(k, before);
    k.objects.get_mut(o).unwrap().handles = handles;
    assert_eq!(take(&mut k, q, c, 0), Ok((Vec::new(), Some(Parcel::Object(o)))));
    k.audit().unwrap();
}

#[test]
fn a_deadline_record_that_disagrees_is_an_internal_fault() {
    // 待機の側の期限の記録が、期限の列と食い違っている。
    let mut w = world();
    let wait = wait_mut(&mut w.k, w.blocked);
    wait.due = wait.due.map(|booking| crate::due::Booking { seq: 999, ..booking });
    assert_eq!(w.k.advance(at(150)), Err(Error::Broken(Invariant::TimeOrder)));
    let mut w = world();
    let wait = wait_mut(&mut w.k, w.blocked);
    wait.due = wait.due.map(|booking| crate::due::Booking { seq: 999, ..booking });
    assert_eq!(w.k.terminate_thread(w.blocked, CODE), Err(Error::Broken(Invariant::TimeOrder)));
    // タイマの側の記録が食い違っている。
    let mut w = world();
    w.k.timers.get_mut(w.timer).unwrap().armed.as_mut().unwrap().booking.seq = 999;
    assert_eq!(w.k.advance(at(250)), Err(Error::Broken(Invariant::TimeOrder)));
}

#[test]
fn an_initial_count_may_equal_the_maximum() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let full = ok!(k, k.create_object(p, SignalSpec::new(SignalMode::Consume, 2).starting_at(2)));
    assert_eq!(k.observe().signal_count(full), Ok(2));
    assert_eq!(k.create_object(p, SignalSpec::new(SignalMode::Consume, 2).starting_at(3)), Err(Error::Refused(Refusal::BadSignalSpec)));
}

#[test]
fn one_object_as_both_target_and_notify_needs_two_pins() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let object = event(&mut k, p);
    k.objects.get_mut(object).unwrap().pins = u32::MAX - 1;
    let before = k.snapshot().unwrap();
    let links = IoLinks::NONE.with_target(object).with_notify(object);
    assert_eq!(k.prepare_io(p, links), Err(Error::Exhausted(Resource::Pins)));
    assert!(k == before, "断った操作が状態を変えた");
}

#[test]
fn a_mapping_must_end_inside_its_backing() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    // 実体が 2 ページに 1 バイト足りない。
    let short = ok!(k, k.create_backing(p, 2 * PAGE - 1));
    assert_eq!(
        k.map(p, range(0x1000, 2 * PAGE), backed(short, 0), Prot::READ),
        Err(Error::Refused(Refusal::BeyondBacking))
    );
    ok!(k, k.map(p, range(0x1000, PAGE), backed(short, 0), Prot::READ));
}

#[test]
fn trimming_a_mapping_needs_no_extra_slot() {
    let limits = Limits::DEFAULT.with_workers(2).with_mappings(2);
    for (start, pages) in [(0x1000, 1), (0x2000, 1), (0x1000, 2)] {
        let mut k = kernel_with(limits);
        let (p, _) = process(&mut k);
        let backing = ok!(k, k.create_backing(p, 4 * PAGE));
        ok!(k, k.map(p, range(0x1000, 2 * PAGE), backed(backing, 0), Prot::READ));
        ok!(k, k.map(p, range(0x4000, 2 * PAGE), backed(backing, 2 * PAGE), Prot::READ));
        // 端を削る・全体を外すのは、マッピングの数を増やさない。
        assert_eq!(ok!(k, k.unmap(p, range(start, pages * PAGE))), pages * PAGE);
        assert!(k.mapping_count(p).unwrap() <= 2);
    }
    // 中をくり抜くと一つ増えるので、上限に当たる。
    let mut k = kernel_with(limits);
    let (p, _) = process(&mut k);
    let backing = ok!(k, k.create_backing(p, 4 * PAGE));
    ok!(k, k.map(p, range(0x1000, 3 * PAGE), backed(backing, 0), Prot::READ));
    ok!(k, k.map(p, range(0x5000, PAGE), backed(backing, 3 * PAGE), Prot::READ));
    assert_eq!(k.unmap(p, range(0x2000, PAGE)), Err(Error::Exhausted(Resource::Mappings)));
}

/// マッピング数の割り当てを今の数より下げても、数を増やさない操作 (全体の属性の変更、端の削り、
/// 結合する変更) は拒まず、増やす操作だけを拒む。減るがまだ割り当てより多い場合も受理する
/// (レビュー cfdfa0a §1.3)。
#[test]
fn a_lowered_mapping_quota_refuses_only_growth() {
    // 離れた 2 つのマッピング (3 ページずつ) を作り、割り当てを 1 に下げる。
    let setup = || {
        let mut k = kernel_with(Limits::DEFAULT.with_workers(2));
        let (p, _) = process(&mut k);
        let backing = ok!(k, k.create_backing(p, 6 * PAGE));
        ok!(k, k.map(p, range(0x1000, 3 * PAGE), backed(backing, 0), Prot::READ));
        ok!(k, k.map(p, range(0x8000, 3 * PAGE), backed(backing, 3 * PAGE), Prot::READ));
        ok!(k, k.set_quota(p, Quota::UNLIMITED.with_mappings(1)));
        assert_eq!(k.mapping_count(p), Ok(2));
        (k, p)
    };
    // 片方全体の属性の変更: 2 → 2。
    let (mut k, p) = setup();
    ok!(k, k.protect(p, range(0x8000, 3 * PAGE), Prot::READ_WRITE));
    assert_eq!(k.mapping_count(p), Ok(2));
    // 端を削る: 2 → 2。片方を外す: 2 → 1。
    let (mut k, p) = setup();
    ok!(k, k.unmap(p, range(0x1000, PAGE)));
    ok!(k, k.unmap(p, range(0x8000, 3 * PAGE)));
    assert_eq!(k.mapping_count(p), Ok(1));
    // 分ける変更は増やすので拒み、何も変えない。
    let (mut k, p) = setup();
    assert_eq!(k.protect(p, range(0x2000, PAGE), Prot::NONE), Err(Error::Exhausted(Resource::Mappings)));
    assert_eq!(k.unmap(p, range(0x2000, PAGE)), Err(Error::Exhausted(Resource::Mappings)));
    assert_eq!(k.map(p, range(0x5000, PAGE), MapSource::Reserved, Prot::NONE), Err(Error::Exhausted(Resource::Mappings)));
    assert_eq!(k.mapping_count(p), Ok(2));
    // 減るがまだ割り当てより多い: 3 つを割り当て 1 の下で 2 つに結合する。
    let (mut k, p) = three_backed_pages(Limits::DEFAULT.with_workers(2));
    ok!(k, k.protect(p, range(0x2000, PAGE), Prot::NONE));
    ok!(k, k.map(p, range(0x8000, PAGE), MapSource::Reserved, Prot::NONE));
    assert_eq!(k.mapping_count(p), Ok(4));
    ok!(k, k.set_quota(p, Quota::UNLIMITED.with_mappings(1)));
    ok!(k, k.protect(p, range(0x2000, PAGE), Prot::READ));
    assert_eq!(k.mapping_count(p), Ok(2));
    k.audit().unwrap();
}

/// 0x1000 から 3 ページを、3 ページの実体へ読み取りだけで対応づけたプロセス。
fn three_backed_pages(limits: Limits) -> (Kernel, ProcessId) {
    let mut k = kernel_with(limits);
    let (p, _) = process(&mut k);
    let backing = ok!(k, k.create_backing(p, 3 * PAGE));
    ok!(k, k.map(p, range(0x1000, 3 * PAGE), backed(backing, 0), Prot::READ));
    (k, p)
}

#[test]
fn a_split_may_fill_the_mapping_limit_exactly() {
    let (mut k, p) = three_backed_pages(Limits::DEFAULT.with_workers(2).with_mappings(3));
    ok!(k, k.protect(p, range(0x2000, PAGE), Prot::NONE));
    assert_eq!(k.mapping_count(p), Ok(3));
    // もう一度分けると上限を超える。
    let (mut k, p) = three_backed_pages(Limits::DEFAULT.with_workers(2).with_mappings(2));
    assert_eq!(k.protect(p, range(0x2000, PAGE), Prot::NONE), Err(Error::Exhausted(Resource::Mappings)));
}

#[test]
fn splits_count_every_new_reference_to_the_backing() {
    // 中の一ページの権限を変えると、同じ実体を指すマッピングが二つ増える。
    let mut w = world();
    ok!(w.k, w.k.unmap(w.p, range(0x1000, 2 * PAGE)));
    let wide = ok!(w.k, w.k.create_backing(w.p, 3 * PAGE));
    ok!(w.k, w.k.map(w.p, range(0x1000, 3 * PAGE), backed(wide, 0), Prot::READ));
    w.k.backings.get_mut(wide).unwrap().maps = u32::MAX - 1;
    assert_eq!(w.k.protect(w.p, range(0x2000, PAGE), Prot::NONE), Err(Error::Exhausted(Resource::Pins)));
    // 解除でくり抜く場合も、増える前に確かめる。
    w.k.backings.get_mut(wide).unwrap().maps = u32::MAX;
    assert_eq!(w.k.unmap(w.p, range(0x2000, PAGE)), Err(Error::Exhausted(Resource::Pins)));
}

#[test]
fn finishing_a_process_with_threads_is_an_internal_fault() {
    let mut w = world();
    process_mut(&mut w.k, w.p).life = crate::process::Life::Exiting(CODE);
    assert_eq!(w.k.finish_process(w.p), Err(Error::Broken(Invariant::ProcessTree)));
    let mut k = kernel();
    let (p, _) = process(&mut k);
    process_mut(&mut k, p).life = crate::process::Life::Exiting(CODE);
    process_mut(&mut k, p).stale_runners = 1;
    assert_eq!(k.finish_process(p), Err(Error::Broken(Invariant::ProcessTree)));
}

// ---- 復元した状態の予約容量 (レビュー 1.1 の再現例) ----

/// 状態を写し、別の実行インスタンスとして復元する。復元した状態は検査を通る。
fn restored(k: &Kernel) -> Kernel {
    let copy = k.snapshot().unwrap().restore(InstanceId::new(2)).unwrap().0;
    copy.audit().unwrap();
    copy
}

#[test]
fn a_restored_empty_state_creates_and_exits_a_process() {
    // 再現例: 空の状態を複製し、プロセスを作って終了させると、Effect を出す容量が無かった。
    let mut k = restored(&kernel());
    let (p, p_exit) = process(&mut k);
    ok!(k, k.exit_process(p, CODE));
    assert_eq!(
        drain(&mut k),
        vec![
            Effect::ObjectReclaimed { object: p_exit },
            Effect::ProcessExited { process: p, code: CODE },
            Effect::ProcessReclaimed { process: p },
        ]
    );
    assert!(is_empty(&k));
}

#[test]
fn a_restored_state_lends_the_thread_that_was_ready() {
    // 再現例: 実行待ちのスレッドを持つ状態を複製して実行権を貸すと、貸し出しの表の容量が無く、
    // 実行待ちの列からだけ外れた状態が残った。
    let mut original = kernel();
    let (p, _) = process(&mut original);
    let (t, _) = thread(&mut original, p);
    let mut k = restored(&original);
    let permit = ok!(k, k.grant(W0)).unwrap();
    assert_eq!(permit.thread(), t);
    assert_eq!(permit.instance(), InstanceId::new(2));
    assert_eq!((k.ready_count(), k.running_count()), (0, 1));
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Yielded, Budget::new(1))), ThreadFate::Ready);
    assert_eq!((k.ready_count(), k.running_count()), (1, 0));
    ok!(k, k.exit_process(p, CODE));
    assert!(drain(&mut k).contains(&Effect::ProcessReclaimed { process: p }));
    assert!(is_empty(&k));
}

#[test]
fn a_restored_state_wakes_a_wait_and_reports_it() {
    let (mut original, p, t, event) = serviced_with_event();
    assert_eq!(wait_any(&mut original, t, &[event]), WaitStart::Blocked);
    let mut k = restored(&original);
    assert_eq!(ok!(k, k.signal(p, event, SignalOp::Set(1))), 0);
    assert_eq!(drain(&mut k), vec![Effect::WaitDone { thread: t, outcome: WaitOutcome::Signaled { index: 0 } }]);
    // 起きたスレッドは、続行させると実行待ちの列へ入り、実行権を借りられる。
    assert_eq!(k.thread_phase(t), Ok(ThreadPhase::Servicing));
    ok!(k, k.continue_thread(t));
    assert_eq!(ok!(k, k.grant(W1)).map(|permit| permit.thread()), Some(t));
}

#[test]
fn a_restored_state_refuses_a_permit_lent_by_the_original() {
    // 再現例: 元の状態が貸した実行権を、複製が受け取ってしまった。
    let mut original = kernel();
    let (p, _) = process(&mut original);
    let (t, _) = thread(&mut original, p);
    let mut k = restored(&original);
    let lent_by_original = ok!(original, original.grant(W0)).unwrap();
    // 復元した側も同じスレッドを同じ worker へ貸している (番号も実行の世代も同じ)。
    let own = ok!(k, k.grant(W0)).unwrap();
    assert_eq!((own.thread(), own.run()), (t, lent_by_original.run()));
    let before = k.snapshot().unwrap();
    rejected(&mut k, lent_by_original, &before, Error::Foreign);
    assert_eq!(ok!(k, k.relinquish(own, Stop::Trap, Budget::new(1))), ThreadFate::Servicing);
}

#[test]
fn lending_without_room_in_the_table_changes_nothing() {
    // 貸し出しの表の容量が無い (内部の障害) とき、実行待ちの列からだけ外すことはしない。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let _ = thread(&mut k, p);
    k.running.corrupt_capacity();
    let before = k.snapshot().unwrap();
    assert_eq!(k.grant(W0), Err(Error::Broken(Invariant::RunOnePermit)));
    assert_eq!(k, before);
    assert_eq!((k.ready_count(), k.running_count()), (1, 0));
}

// ---- 周期タイマは必ず時刻を進める (レビュー 1.2 の再現例) ----

#[test]
fn the_shortest_period_still_lets_time_advance() {
    // 再現例: 周期の下限を 0 にして周期 0 のタイマを設定すると、時刻を進める操作が終わらなかった。
    // 周期も下限も 0 を表せない (time.rs の compile_fail)。表せる最短の周期でも、期限は毎回後へ進む。
    let mut k = kernel_with(Limits::DEFAULT.with_min_period(Period::MIN));
    let (p, _) = process(&mut k);
    let sem = semaphore(&mut k, p, 0, 1000);
    let timer = ok!(k, k.create_timer(p, sem));
    ok!(k, k.arm_timer(timer, at(0), Some(Period::MIN)));
    assert_eq!(ok!(k, k.advance(at(0))).fired(), 1);
    assert_eq!(k.next_deadline(), Some(at(1)));
    assert_eq!(ok!(k, k.advance(at(9))).fired(), 9);
    assert_eq!((k.now(), k.observe().signal_count(sem), k.next_deadline()), (at(9), Ok(10), Some(at(10))));
}

// ---- 一度の advance の仕事は進めた長さに比例しない (レビュー 3.2 の再現例) ----

fn batch_of(count: u32) -> Limits {
    Limits::DEFAULT.with_min_period(Period::MIN).with_advance_batch(core::num::NonZeroU32::new(count).unwrap())
}

/// `to` に届くまで advance を呼び直し、呼んだ回数と、処理した期限の合計を返す。
fn advance_fully(k: &mut Kernel, to: Instant, batch: u32, crowd: u32) -> (u32, u64) {
    let (mut calls, mut total) = (0u32, 0u64);
    loop {
        let before = k.now();
        let advanced = ok!(k, k.advance(to));
        calls = calls.saturating_add(1);
        total = total.saturating_add(u64::from(advanced.fired()));
        assert!(advanced.taken() <= batch.saturating_add(crowd), "一度の呼び出しが目安を超えて取り出した: {advanced:?}");
        assert_eq!(advanced.reached(), k.now());
        assert!(before <= advanced.reached() && advanced.reached() <= to);
        if !advanced.more() {
            assert_eq!(advanced.reached(), to);
            return (calls, total);
        }
        assert!(advanced.taken() >= batch, "目安に届く前に区切った: {advanced:?}");
    }
}

#[test]
fn a_long_jump_returns_after_a_bounded_amount_of_work() {
    // 再現例: 最短の周期のタイマを設定して時刻を表せる端まで進めると、一度の呼び出しが、進めた
    // 長さに比例する回数だけ通知を処理した (終わらないのと変わらない)。待つ者がいなければ、過ぎた周期は
    // 数を足すだけなので、一度の取り出しでまとめて処理する (自前レビュー 538391c S4)。
    let mut k = kernel_with(Limits::DEFAULT.with_min_period(Period::MIN));
    let (p, _) = process(&mut k);
    let sem = semaphore(&mut k, p, 0, u64::MAX);
    let timer = ok!(k, k.create_timer(p, sem));
    ok!(k, k.arm_timer(timer, at(0), Some(Period::MIN)));
    let advanced = ok!(k, k.advance(at(u64::MAX)));
    // 時刻 0 から u64::MAX まで、u64::MAX + 1 回。数は上限で止まり、次回は表せないのでタイマは止まる。
    assert_eq!((advanced.fired(), advanced.taken(), advanced.more(), advanced.reached()), (u32::MAX, 1, false, at(u64::MAX)));
    assert_eq!((k.now(), k.observe().signal_count(sem), k.next_deadline()), (at(u64::MAX), Ok(u64::MAX), None));
    assert!(!ok!(k, k.disarm_timer(timer)));
    k.audit().unwrap();
}

/// タイマ 3 つ (うち 1 つは過去の時刻に設定) と、期限つきの待機 4 つが混ざった状況を、時刻 20 まで
/// 進めたところから 100 まで進め、起きたことを返す。
fn crowded_run(batch: u32) -> (Vec<Effect>, [u64; 3], Option<Instant>, u64, u32) {
    let mut k = kernel_with(batch_of(batch));
    let (p, _) = process(&mut k);
    let threads = [thread(&mut k, p).0, thread(&mut k, p).0, thread(&mut k, p).0, thread(&mut k, p).0];
    let [a, b, c] = [semaphore(&mut k, p, 0, 1000), semaphore(&mut k, p, 0, 1000), semaphore(&mut k, p, 0, 1000)];
    let [on_a, on_b, on_c] = [ok!(k, k.create_timer(p, a)), ok!(k, k.create_timer(p, b)), ok!(k, k.create_timer(p, c))];
    assert!(!ok!(k, k.advance(at(20))).more());
    ok!(k, k.arm_timer(on_a, at(23), Period::new(Duration::from_nanos(2))));
    ok!(k, k.arm_timer(on_b, at(25), Period::new(Duration::from_nanos(5))));
    // 過去の時刻に設定した周期タイマ: 過ぎた 21 回分を、現在の時刻でまとめずに通知する。
    ok!(k, k.arm_timer(on_c, at(0), Some(Period::MIN)));
    let waits: [(&[ObjectId], WaitMode, u64); 4] =
        [(&[a], WaitMode::Any, 50), (&[a, b], WaitMode::All, 24), (&[], WaitMode::Any, 37), (&[b], WaitMode::Any, 37)];
    for (thread, (targets, mode, deadline)) in threads.into_iter().zip(waits) {
        assert_eq!(trap(&mut k, W0), thread);
        let started = k.wait(thread, targets, mode, Deadline::At(at(deadline)), Interruptible::No);
        assert_eq!(ok!(k, started), WaitStart::Blocked);
    }
    let _ = drain(&mut k);
    // 一つの時刻に並ぶ期限は、多くてもタイマ 3 つと待機 4 つ。
    let (calls, total) = advance_fully(&mut k, at(100), batch, 7);
    let counts = [k.observe().signal_count(a).unwrap(), k.observe().signal_count(b).unwrap(), k.observe().signal_count(c).unwrap()];
    (drain(&mut k), counts, k.next_deadline(), total, calls)
}

#[test]
fn splitting_an_advance_changes_no_outcome() {
    // 区切らずに処理した結果 (起床の順序と結果、通知の数、次の期限) と、どの区切り方の結果も同じである。
    let (effects, counts, next, total, calls) = crowded_run(u32::MAX);
    assert_eq!(calls, 1);
    assert!(effects.len() >= 4, "待機が四つとも確定していない: {effects:?}");
    // on_c は時刻 0 から 100 まで 101 回。資源を待つスレッドがいないので、数はそのまま残る。
    assert_eq!(counts[2], 101);
    for batch in [1, 64, 2, 3, 7, 5, 4, 6].into_iter().take(rounds(8).min(if cfg!(miri) { 2 } else { 8 })) {
        let (split_effects, split_counts, split_next, split_total, split_calls) = crowded_run(batch);
        assert_eq!((&split_effects, split_counts, split_next, split_total), (&effects, counts, next, total), "目安 {batch}");
        // 誰も待たない資源へのタイマ (on_c) はまとめて進むので、取り出す数は 8 ほどで済む。それより小さい目安なら区切る。
        assert_eq!(split_calls > 1, batch <= 7, "目安 {batch} で区切った回数が {split_calls}");
    }
}

#[test]
fn deadlines_of_one_instant_are_never_split() {
    // 目安が 1 でも、同じ時刻に期限が来る待機は一度の呼び出しで全部確定する。一部だけ起こして
    // 返ると、残りは期限を過ぎたまま待ち続けることになる。
    let mut k = kernel_with(batch_of(1));
    let (p, _) = process(&mut k);
    let threads = [thread(&mut k, p).0, thread(&mut k, p).0, thread(&mut k, p).0];
    let e = event(&mut k, p);
    let timer = ok!(k, k.create_timer(p, e));
    for thread in threads {
        assert_eq!(trap(&mut k, W0), thread);
        let started = k.wait(thread, &[], WaitMode::Any, Deadline::At(at(10)), Interruptible::No);
        assert_eq!(ok!(k, started), WaitStart::Blocked);
    }
    ok!(k, k.arm_timer(timer, at(15), None));
    let _ = drain(&mut k);
    let advanced = ok!(k, k.advance(at(20)));
    assert_eq!((advanced.fired(), advanced.reached(), advanced.more()), (3, at(10), true));
    assert_eq!(drain(&mut k), threads.map(|thread| Effect::WaitDone { thread, outcome: WaitOutcome::TimedOut }).to_vec());
    assert_eq!(k.next_deadline(), Some(at(15)));
    let advanced = ok!(k, k.advance(at(20)));
    assert_eq!((advanced.fired(), advanced.reached(), advanced.more()), (1, at(20), false));
    assert_eq!(k.observe().signal_count(e), Ok(1));
}

#[test]
fn catching_up_a_timer_set_in_the_past_takes_one_step() {
    // 過去の時刻に設定した周期タイマは、過ぎた回数だけ現在の時刻で通知する。待つ者がいなければ一度の
    // 取り出しでまとめて足し、時刻は動かさない (自前レビュー 538391c S4。以前は 1 周期ずつ回った)。
    let mut k = kernel_with(batch_of(4));
    let (p, _) = process(&mut k);
    let sem = semaphore(&mut k, p, 0, u64::MAX);
    let timer = ok!(k, k.create_timer(p, sem));
    assert!(!ok!(k, k.advance(at(1_000_000))).more());
    // 遠い期限が並んでいても、追いつくタイマが一つなら列を走査しない (取り出す数に走査の分が乗らない)。
    for _ in 0..16 {
        let far = ok!(k, k.create_timer(p, sem));
        ok!(k, k.arm_timer(far, at(2_000_000), None));
    }
    ok!(k, k.arm_timer(timer, at(0), Some(Period::MIN)));
    let advanced = ok!(k, k.advance(at(1_000_000)));
    assert_eq!((advanced.fired(), advanced.taken(), advanced.reached(), advanced.more()), (1_000_001, 1, at(1_000_000), false));
    assert_eq!((k.observe().signal_count(sem), k.next_deadline()), (Ok(1_000_001), Some(at(1_000_001))));
    k.audit().unwrap();
}

/// `threads` をそれぞれ `waits` の待機で止め、時刻 3000 (Miri の下では 1300) まで進めて、その時刻を返す。`stepwise` なら
/// 期限の時刻ごとに advance を呼んで一つずつ進め、そうでなければ一度に進める。
fn park_and_advance(k: &mut Kernel, threads: &[ThreadId], waits: &[(&[ObjectId], WaitMode, Deadline)], stepwise: bool) -> Instant {
    for (thread, (targets, mode, deadline)) in threads.iter().copied().zip(waits.iter().copied()) {
        assert_eq!(trap(k, W0), thread);
        let started = k.wait(thread, targets, mode, deadline, Interruptible::No);
        assert_eq!(ok!(k, started), WaitStart::Blocked);
    }
    let _ = drain(k);
    // Miri の下では、追いつく一歩と待機の確定が全て起きる 1300 までで比べる (rounds_or と同じ理由)。
    let to = at(if cfg!(miri) { 1_300 } else { 3_000 });
    if stepwise {
        while let Some(next) = k.next_deadline().filter(|next| *next <= to) {
            let next = next.max(k.now());
            while ok!(k, k.advance(next)).more() {}
            k.audit().unwrap();
        }
    }
    while ok!(k, k.advance(to)).more() {}
    k.audit().unwrap();
    to
}

/// 時刻 `to` まで一周期ずつ進めたとき (advance を各周期の時刻で呼ぶ) と、一度に進めたときの、起きたことを返す。
fn periodic_run(stepwise: bool) -> (Vec<Effect>, [u64; 2], Option<Instant>, Instant) {
    let mut k = kernel_with(Limits::DEFAULT.with_min_period(Period::MIN));
    let (p, _) = process(&mut k);
    let threads = [thread(&mut k, p).0, thread(&mut k, p).0, thread(&mut k, p).0, thread(&mut k, p).0];
    // a は消費する資源 (待つ者を一つずつ起こす)、b は起こしても消費しない資源。
    let [a, b] = [semaphore(&mut k, p, 0, 3), event(&mut k, p)];
    let [on_a, on_b] = [ok!(k, k.create_timer(p, a)), ok!(k, k.create_timer(p, b))];
    assert!(!ok!(k, k.advance(at(1_000))).more());
    ok!(k, k.arm_timer(on_a, at(3), Period::new(Duration::from_nanos(7))));
    ok!(k, k.arm_timer(on_b, at(500), Period::new(Duration::from_nanos(11))));
    let waits: [(&[ObjectId], WaitMode, Deadline); 4] = [
        (&[a], WaitMode::Any, Deadline::Never),
        (&[a, b], WaitMode::All, Deadline::At(at(1_200))),
        (&[a], WaitMode::Any, Deadline::At(at(1_100))),
        (&[b], WaitMode::Any, Deadline::At(at(2_000))),
    ];
    let to = park_and_advance(&mut k, &threads, &waits, stepwise);
    assert_eq!(k.now(), to);
    (drain(&mut k), [k.observe().signal_count(a).unwrap(), k.observe().signal_count(b).unwrap()], k.next_deadline(), k.now())
}

#[test]
fn catching_up_many_periods_matches_one_period_at_a_time() {
    // まとめて処理した結果 (起床の順序と結果、数、次の期限) は、一周期ずつ進めた結果と同じである。
    let stepwise = periodic_run(true);
    let at_once = periodic_run(false);
    assert_eq!(at_once, stepwise);
    assert!(stepwise.0.len() >= 4, "待機が四つとも確定していない: {:?}", stepwise.0);
}

/// [`shared_period_run`] が返すもの: 起きたこと、五つの資源の数、次の期限の (時刻, タイマ) の並び、最後の時刻。
type SharedRun = (Vec<Effect>, [u64; 5], Vec<(Instant, TimerId)>, Instant);

/// 同じ時刻・同じ周期のタイマ 4 つ (二つは同じ消費する資源へ、一つは起こしても消費しない資源へ、最後の一つは
/// 誰も待たない資源へ通知)、同じ周期で位相のずれたタイマ 1 つ、同じ時刻で周期の違うタイマ 1 つ、期限つきの
/// 待機を、一周期ずつ進めたとき (advance を各期限の時刻で呼ぶ) と一度に進めたときの、起きたことを返す。
/// 起床の順序と結果、数、次の期限の (時刻, タイマ) の並びを比べる (レビュー 3d324ba §4)。
fn shared_period_run(stepwise: bool) -> SharedRun {
    let mut k = kernel_with(Limits::DEFAULT.with_min_period(Period::MIN));
    let (p, _) = process(&mut k);
    let threads: Vec<ThreadId> = (0..6).map(|_| thread(&mut k, p).0).collect();
    let [a, b, c, d, e] =
        [semaphore(&mut k, p, 0, 4), event(&mut k, p), semaphore(&mut k, p, 0, 1_000_000), semaphore(&mut k, p, 0, 2), semaphore(&mut k, p, 0, 1_000_000)];
    let timers = [a, a, b, c, d, e].map(|object| ok!(k, k.create_timer(p, object)));
    assert!(!ok!(k, k.advance(at(1_000))).more());
    let seven = Period::new(Duration::from_nanos(7));
    // 4 つは一緒に追いつく。c (同じ周期で位相がずれる) と d (周期が違う) は 2003 から加わる。一周期ずつ進める側は、各時刻で
    // 一周期だけを処理する (追いつきもまとめもしない) ので、まとめる処理と独立した基準になる。
    ok!(k, k.arm_timer(timers[4], at(2_003), Period::new(Duration::from_nanos(5))));
    ok!(k, k.arm_timer(timers[0], at(1_003), seven));
    ok!(k, k.arm_timer(timers[2], at(1_003), seven));
    ok!(k, k.arm_timer(timers[1], at(1_003), seven));
    ok!(k, k.arm_timer(timers[5], at(1_003), seven));
    ok!(k, k.arm_timer(timers[3], at(2_004), seven));
    let waits: [(&[ObjectId], WaitMode, Deadline); 6] = [
        (&[a], WaitMode::Any, Deadline::Never),
        (&[a, b], WaitMode::All, Deadline::At(at(1_200))),
        (&[a], WaitMode::Any, Deadline::At(at(1_100))),
        (&[b, d], WaitMode::All, Deadline::At(at(2_000))),
        (&[d], WaitMode::Any, Deadline::Never),
        (&[a, c], WaitMode::All, Deadline::At(at(1_500))),
    ];
    let to = park_and_advance(&mut k, &threads, &waits, stepwise);
    let mut due: Vec<(u64, Instant, TimerId)> = k.due.iter().filter_map(|entry| match entry.what {
        Due::Timer(timer) => Some((entry.seq, entry.at, timer)),
        Due::Wait(_) => None,
    }).collect();
    due.sort_by_key(|(seq, at, _)| (*at, *seq));
    let counts = [a, b, c, d, e].map(|object| k.observe().signal_count(object).unwrap());
    // 次回の時刻は各タイマ自身の周期で決まる (まとめて進めても、周期の違うタイマを巻き込まない)。
    let next = |start: u64, period: u64| match to.nanos().checked_sub(start) {
        Some(gone) => at(gone.checked_div(period).and_then(|whole| whole.checked_add(1)).and_then(|count| count.checked_mul(period)).and_then(|span| start.checked_add(span)).unwrap()),
        None => at(start),
    };
    let mut expected: Vec<(Instant, TimerId)> = vec![(next(2_003, 5), timers[4])];
    expected.extend([0, 1, 2, 5].map(|i| (next(1_003, 7), timers[i])));
    expected.push((next(2_004, 7), timers[3]));
    let mut seen: Vec<(Instant, TimerId)> = due.iter().map(|(_, at, timer)| (*at, *timer)).collect();
    seen.sort();
    expected.sort();
    assert_eq!(seen, expected, "次回の時刻が周期と合わない");
    (drain(&mut k), counts, due.into_iter().map(|(_, at, timer)| (at, timer)).collect(), k.now())
}

#[test]
fn timers_sharing_an_instant_and_a_period_catch_up_as_one_period_at_a_time() {
    let stepwise = shared_period_run(true);
    let at_once = shared_period_run(false);
    assert_eq!(at_once, stepwise);
    // Miri の下では 1300 までしか進めないので、期限 1500・2000 の待機と、2003 から来る d を待つ待機は確定しない。
    let settled = if cfg!(miri) { 3 } else { 6 };
    assert!(stepwise.0.len() >= settled, "待機が {settled} 本とも確定していない: {:?}", stepwise.0);
}

#[test]
fn timers_sharing_a_period_catch_up_in_one_step() {
    // 再現例 (レビュー 3d324ba §4): 同じ時刻・同じ周期のタイマが二つあると、一つずつ取り出すたびに
    // 他方が次の境界になり、過ぎた周期の数に比例する回数だけ列から取り出した。まとめて進めれば一度で済む。
    let mut k = kernel_with(Limits::DEFAULT.with_min_period(Period::MIN));
    let (p, _) = process(&mut k);
    let sems = [semaphore(&mut k, p, 0, u64::MAX), semaphore(&mut k, p, 0, u64::MAX), semaphore(&mut k, p, 0, u64::MAX)];
    let timers = sems.map(|sem| ok!(k, k.create_timer(p, sem)));
    for timer in timers {
        ok!(k, k.arm_timer(timer, at(0), Some(Period::MIN)));
    }
    let advanced = ok!(k, k.advance(at(1_000_000)));
    assert_eq!((advanced.fired(), advanced.taken(), advanced.reached(), advanced.more()), (3_000_003, 3, at(1_000_000), false));
    assert_eq!(sems.map(|sem| k.observe().signal_count(sem)), [Ok(1_000_001); 3]);
    // 次回は設定した順で並ぶ。
    let mut due: Vec<(u64, TimerId)> = k.due.iter().map(|entry| match entry.what {
        Due::Timer(timer) => (entry.seq, timer),
        Due::Wait(_) => panic!("待機の期限は無い"),
    }).collect();
    due.sort_by_key(|(seq, _)| *seq);
    assert_eq!(due.into_iter().map(|(_, timer)| timer).collect::<Vec<TimerId>>(), timers.to_vec());
    assert_eq!(k.next_deadline(), Some(at(1_000_001)));
    k.audit().unwrap();
}

#[test]
fn out_of_phase_timers_catch_up_in_one_step() {
    // 再現例 (自前レビュー e1d5472 §P1): 同じ周期で位相のずれたタイマが二つあると、互いの次の期限が境界になり、
    // 過ぎた周期の数だけ列から取り出した (256 個・周期 100 µs・60 秒の遅れで 1 億 5 千万回)。誰も起こさない
    // タイマは、位相や周期が違っても、まとめて進める。
    let mut k = kernel_with(Limits::DEFAULT.with_min_period(Period::MIN));
    let (p, _) = process(&mut k);
    let sems = [semaphore(&mut k, p, 0, u64::MAX), semaphore(&mut k, p, 0, u64::MAX)];
    let [first, second] = sems.map(|sem| ok!(k, k.create_timer(p, sem)));
    let two = Period::new(Duration::from_nanos(2));
    ok!(k, k.arm_timer(first, at(0), two));
    ok!(k, k.arm_timer(second, at(1), two));
    let advanced = ok!(k, k.advance(at(99)));
    assert_eq!((advanced.fired(), advanced.taken(), advanced.more()), (100, 2, false));
    assert_eq!(sems.map(|sem| k.observe().signal_count(sem)), [Ok(50); 2]);
    assert_eq!(k.next_deadline(), Some(at(100)));
    // 区切って返るときも、時刻は最後に処理した周期まで進んでいる。先頭だけを進める経路 (次が待機の期限) と、
    // 列の全体を見る経路 (次も静かなタイマ) の両方で確かめる。遠い期限が並んでいても、先頭だけを進める経路は列を走査しない。
    for both in [false, true] {
        let mut k = kernel_with(batch_of(1));
        let (p, _) = process(&mut k);
        let (waiter, _) = thread(&mut k, p);
        let sems = [semaphore(&mut k, p, 0, u64::MAX), semaphore(&mut k, p, 0, u64::MAX)];
        let [first, second] = sems.map(|sem| ok!(k, k.create_timer(p, sem)));
        let far: Vec<TimerId> = (0..16).map(|_| ok!(k, k.create_timer(p, sems[0]))).collect();
        for timer in far {
            ok!(k, k.arm_timer(timer, at(1_000), None));
        }
        assert_eq!(trap(&mut k, W0), waiter);
        assert_eq!(ok!(k, k.wait(waiter, &[], WaitMode::Any, Deadline::At(at(60)), Interruptible::No)), WaitStart::Blocked);
        ok!(k, k.arm_timer(first, at(0), two));
        if both {
            ok!(k, k.arm_timer(second, at(1), two));
        }
        let advanced = ok!(k, k.advance(at(99)));
        // 待機の期限 60 の手前まで: first は 0, 2, …, 58 の 30 回、second は 1, 3, …, 59 の 30 回。
        let (fired, taken, reached) = if both { (60, 4, at(59)) } else { (30, 1, at(58)) };
        assert_eq!((advanced.fired(), advanced.taken(), advanced.reached(), advanced.more()), (fired, taken, reached, true));
        assert_eq!(k.now(), reached);
        k.audit().unwrap();
    }
    // 位相も周期もばらばらのタイマ 64 個を、周期の十万倍ほど遅らせる。取り出す数はタイマの数で決まる。
    let mut k = kernel_with(Limits::DEFAULT.with_min_period(Period::MIN));
    let (p, _) = process(&mut k);
    let count = u64::try_from(rounds_or(64, 8)).unwrap();
    let plans: Vec<(ObjectId, u64, u64)> = (0..count).map(|i| (semaphore(&mut k, p, 0, u64::MAX), i.saturating_mul(3), 100u64.saturating_add(i % 5))).collect();
    for (sem, start, period) in plans.iter().copied() {
        let timer = ok!(k, k.create_timer(p, sem));
        ok!(k, k.arm_timer(timer, at(start), Period::new(Duration::from_nanos(period))));
    }
    let to = 10_000_000u64;
    let advanced = ok!(k, k.advance(at(to)));
    let expected: Vec<u64> = plans.iter().map(|(_, start, period)| (to.saturating_sub(*start) / *period).saturating_add(1)).collect();
    assert_eq!(u64::from(advanced.fired()), expected.iter().sum::<u64>());
    assert!(u64::from(advanced.taken()) <= count.saturating_mul(2), "過ぎた周期の数だけ取り出した: {advanced:?}");
    assert!(!advanced.more());
    assert_eq!(plans.iter().map(|(sem, _, _)| k.observe().signal_count(*sem).unwrap()).collect::<Vec<u64>>(), expected);
    let mut next: Vec<Instant> = k.due.iter().map(|entry| entry.at).collect();
    let mut wanted: Vec<Instant> = plans.iter().zip(&expected).map(|((_, start, period), fired)| at(start.saturating_add(fired.saturating_mul(*period)))).collect();
    next.sort();
    wanted.sort();
    assert_eq!(next, wanted);
    k.audit().unwrap();
}

/// 期限の列を (時刻, 登録順) の順に並べた、(時刻, 持ち主) の列。
fn due_order(k: &Kernel) -> Vec<(Instant, Due)> {
    let mut due: Vec<DueEntry> = k.due.iter().copied().collect();
    due.sort_by_key(|entry| (entry.at, entry.seq));
    due.into_iter().map(|entry| (entry.at, entry.what)).collect()
}

#[test]
fn coasted_timers_meet_at_an_instant_in_the_order_of_their_last_periods() {
    // まとめて進めたタイマの次回の登録順は、一周期ずつ処理したときに最後の周期を処理する順になる。
    // 時刻 12 で四つのタイマの期限が重なる: v は初めからある期限、x と y は周期 6 (y の初めの期限が遅い)、z は周期 4。
    // 一周期ずつなら: 0 で x, z。4 で z。6 で y (初めからある期限), x。8 で z。12 で v, y, x, z。
    let run = |stepwise: bool| {
        let mut k = kernel_with(Limits::DEFAULT.with_min_period(Period::MIN));
        let (p, _) = process(&mut k);
        let sems = [0; 4].map(|_| semaphore(&mut k, p, 0, u64::MAX));
        let [x, y, z, v] = sems.map(|sem| ok!(k, k.create_timer(p, sem)));
        let six = Period::new(Duration::from_nanos(6));
        ok!(k, k.arm_timer(x, at(0), six));
        ok!(k, k.arm_timer(y, at(6), six));
        ok!(k, k.arm_timer(z, at(0), Period::new(Duration::from_nanos(4))));
        ok!(k, k.arm_timer(v, at(12), None));
        if stepwise {
            for now in 0..12 {
                assert!(!ok!(k, k.advance(at(now))).more());
            }
        }
        assert!(!ok!(k, k.advance(at(12))).more());
        assert_eq!(due_order(&k), vec![(at(16), Due::Timer(z)), (at(18), Due::Timer(y)), (at(18), Due::Timer(x))]);
        assert_eq!(sems.map(|sem| k.observe().signal_count(sem).unwrap()), [3, 2, 4, 1]);
        // 登録順そのもの (時刻をまたいだ順) も、最後の周期を処理した順である。
        let mut by_seq: Vec<DueEntry> = k.due.iter().copied().collect();
        by_seq.sort_by_key(|entry| entry.seq);
        assert_eq!(by_seq.into_iter().map(|entry| entry.what).collect::<Vec<Due>>(), vec![Due::Timer(y), Due::Timer(x), Due::Timer(z)]);
    };
    run(true);
    run(false);
}

#[test]
fn a_periodic_timer_still_on_its_first_deadline_keeps_its_place_among_coasted_timers() {
    // 自前レビュー 282563c §R3-2 (TLA+ Timers の突き合わせが見つけた形): x は時刻 2 から周期 1、y は時刻 0 から周期 2。
    // 一周期ずつなら: 0 で y (登録し直して 2)。2 で x (初めからある期限、登録順が先), y。次回の登録順は x, y。
    // まとめて 2 まで進めても同じ順でなければならない。x は追加の周期が無く、登録し直した期限ではないので、
    // 周期の長さで y の後ろへ回さない。
    let run = |stepwise: bool| {
        let mut k = kernel_with(Limits::DEFAULT.with_min_period(Period::MIN));
        let (p, _) = process(&mut k);
        let sems = [0; 2].map(|_| semaphore(&mut k, p, 0, u64::MAX));
        let [x, y] = sems.map(|sem| ok!(k, k.create_timer(p, sem)));
        ok!(k, k.arm_timer(x, at(2), Period::new(Duration::from_nanos(1))));
        ok!(k, k.arm_timer(y, at(0), Period::new(Duration::from_nanos(2))));
        if stepwise {
            assert!(!ok!(k, k.advance(at(0))).more());
        }
        assert!(!ok!(k, k.advance(at(2))).more());
        assert_eq!(due_order(&k), vec![(at(3), Due::Timer(x)), (at(4), Due::Timer(y))]);
        assert_eq!(sems.map(|sem| k.observe().signal_count(sem).unwrap()), [1, 2]);
        let mut by_seq: Vec<DueEntry> = k.due.iter().copied().collect();
        by_seq.sort_by_key(|entry| entry.seq);
        assert_eq!(by_seq.into_iter().map(|entry| entry.what).collect::<Vec<Due>>(), vec![Due::Timer(x), Due::Timer(y)]);
    };
    run(true);
    run(false);
}

#[test]
fn a_timer_coasts_only_while_its_notice_wakes_no_one() {
    // 待つスレッドのいる、数が 0 の資源への通知は、一つずつ処理する (待機を登録順に一つずつ起こす)。
    // 待つスレッドがいなくなれば、残りの周期はまとめて足す。
    let mut k = kernel_with(Limits::DEFAULT.with_min_period(Period::MIN));
    let (p, _) = process(&mut k);
    let threads = [thread(&mut k, p).0, thread(&mut k, p).0, thread(&mut k, p).0];
    let [busy, never, idle] = [semaphore(&mut k, p, 0, u64::MAX), semaphore(&mut k, p, 0, u64::MAX), semaphore(&mut k, p, 0, 5)];
    let [on_busy, on_idle] = [busy, idle].map(|sem| ok!(k, k.create_timer(p, sem)));
    // 二つは busy を待ち、一つは busy と、通知の来ない never の両方を待つ (成立しない)。
    let waits: [&[ObjectId]; 3] = [&[busy], &[busy, never], &[busy]];
    for (thread, targets) in threads.into_iter().zip(waits) {
        assert_eq!(trap(&mut k, W0), thread);
        assert_eq!(ok!(k, k.wait(thread, targets, WaitMode::All, Deadline::Never, Interruptible::No)), WaitStart::Blocked);
    }
    ok!(k, k.arm_timer(on_busy, at(0), Some(Period::MIN)));
    ok!(k, k.arm_timer(on_idle, at(0), Period::new(Duration::from_nanos(3))));
    let _ = drain(&mut k);
    let advanced = ok!(k, k.advance(at(1_000_000)));
    // busy の通知は、一つ目と二つ目が待機を起こし (数は 0 のまま)、三つ目が数を 1 にする。そこから先はまとめて足す。
    assert_eq!(u64::from(advanced.fired()), 1_000_001u64.saturating_add(333_334));
    assert!(advanced.taken() <= 8, "誰も起こさない周期を一つずつ取り出した: {advanced:?}");
    let woke = [threads[0], threads[2]].map(|thread| Effect::WaitDone { thread, outcome: WaitOutcome::AllSignaled });
    assert_eq!(drain(&mut k), woke.to_vec());
    assert_eq!([busy, never, idle].map(|sem| k.observe().signal_count(sem)), [Ok(999_999), Ok(0), Ok(5)]);
    assert_eq!(due_order(&k), vec![(at(1_000_001), Due::Timer(on_busy)), (at(1_000_002), Due::Timer(on_idle))]);
    k.audit().unwrap();
}

/// 追いつきの差分試験 ([`coasting_run`]) が世界を作るときの選び方。全数のときは `state` を桁に分けて読み、
/// 乱数のときは線形合同法で作る。
#[derive(Clone, Copy)]
struct Picks {
    state: u64,
    random: bool,
}

impl Picks {
    /// 全数なら `small` 通り、乱数なら `large` 通りから一つ選ぶ。
    fn pick(&mut self, small: u64, large: u64) -> u64 {
        if self.random {
            self.state = self.state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.state >> 33).checked_rem(large).unwrap()
        } else {
            let digit = self.state.checked_rem(small).unwrap();
            self.state = self.state.checked_div(small).unwrap();
            digit
        }
    }
}

/// [`coasting_run`] が返すもの: 待機を始めた結果、起きたこと、資源の数、期限の列の (時刻, 持ち主) の並び、最後の時刻。
type CoastRun = (Vec<WaitStart>, Vec<Effect>, Vec<u64>, Vec<(Instant, Due)>, Instant);

/// `picks` が決める世界 (資源 3 つ、タイマ、待機) を作り、時刻を進めて、起きたことを返す。
///
/// `at_once` なら、(選びによっては時刻を先に進めてタイマを過去の時刻に設定し、) 一度に進める。目安で区切る
/// こともある。そうでなければ基準で、時刻 0 から、期限の時刻ごとに advance を呼んで一つずつ進める。基準では
/// どの呼び出しでも、先頭の期限は進める先の時刻そのものなので、周期の残りが無く、まとめて進める経路を通らない。
fn coasting_run(mut picks: Picks, at_once: bool) -> CoastRun {
    let start = if picks.pick(2, 2) == 1 { 9 } else { 0 };
    let batch = [u32::MAX, 1, 2, 5][usize::try_from(picks.pick(1, 4)).unwrap()];
    let limits = Limits::DEFAULT.with_min_period(Period::MIN);
    let mut k = kernel_with(if at_once { limits.with_advance_batch(core::num::NonZeroU32::new(batch).unwrap()) } else { limits });
    let (p, _) = process(&mut k);
    if at_once {
        assert!(!ok!(k, k.advance(at(start))).more());
    }
    let objects: Vec<ObjectId> = (0..3u64).map(|index| {
        let mode = if picks.pick(1, 2) == 0 && index != 1 { SignalMode::Consume } else { SignalMode::Keep };
        let max = 1u64.saturating_add(picks.pick(1, 4)).saturating_add(index);
        let spec = SignalSpec::new(mode, max).starting_at(picks.pick(1, 3).min(max));
        ok!(k, k.create_object(p, spec))
    }).collect();
    let timers = 3u64.saturating_add(picks.pick(1, 3));
    let waits = picks.pick(2, 5);
    let threads: Vec<ThreadId> = (0..waits).map(|_| thread(&mut k, p).0).collect();
    let mut started = Vec::new();
    for index in 0..timers.max(waits) {
        if index < timers {
            let object = objects[usize::try_from(picks.pick(2, 3)).unwrap()];
            let when = picks.pick(3, 24);
            let period = picks.pick(3, 8);
            let timer = ok!(k, k.create_timer(p, object));
            ok!(k, k.arm_timer(timer, at(when), Period::new(Duration::from_nanos(period))));
        }
        if index < waits {
            let thread = trap(&mut k, W0);
            assert!(threads.contains(&thread));
            let shape = picks.pick(1, 8);
            let targets: Vec<ObjectId> = objects.iter().enumerate().filter(|(bit, _)| (index.saturating_add(shape) >> bit) & 1 == 1).map(|(_, object)| *object).collect();
            let mode = if picks.pick(2, 2) == 0 { WaitMode::Any } else { WaitMode::All };
            let deadline = match picks.pick(2, 30) {
                0 => Deadline::Never,
                later => Deadline::At(at(start.saturating_add(later).saturating_add(2))),
            };
            started.push(ok!(k, k.wait(thread, &targets, mode, deadline, Interruptible::No)));
        }
    }
    let to = at(start.saturating_add(picks.pick(3, 60).saturating_mul(if picks.random { 1 } else { 5 })));
    if !at_once {
        while let Some(next) = k.next_deadline().filter(|next| *next <= to) {
            assert!(!ok!(k, k.advance(next)).more());
        }
    }
    while ok!(k, k.advance(to)).more() {}
    let counts = objects.iter().map(|object| k.observe().signal_count(*object).unwrap()).collect();
    (started, drain(&mut k), counts, due_order(&k), k.now())
}

#[test]
fn coasting_matches_one_deadline_at_a_time_in_any_small_world() {
    // まとめて進めた結果 (起床の順序と結果、資源の数、次の期限の並び) は、期限を一つずつ処理した結果と同じである。
    // 小さな世界は全部、大きな世界は乱数で比べる。基準は、まとめて進める経路を通らない (coasting_run)。
    // 桁: 過去に設定するか 2、待機の数 2、タイマ二つの (通知先 2、時刻 3、周期 3)、待機の (成立の条件 2、期限 2)、進める先 3。
    // 三つ目のタイマは、待機が無い世界では残りの桁から決まり、ある世界では時刻 0 の一度きりになる。
    let small: u64 = 2 * 2 * (2 * 3 * 3) * (2 * 3 * 3) * (2 * 2) * 3;
    let (mut coasted, mut woke) = (0u64, 0u64);
    for state in (0..small).step_by(if cfg!(miri) { 2_591 } else { 1 }) {
        let picks = Picks { state, random: false };
        let reference = coasting_run(picks, false);
        assert_eq!(coasting_run(picks, true), reference, "全数 {state}");
        woke = woke.saturating_add(u64::try_from(reference.1.len()).unwrap());
        coasted = coasted.saturating_add(1);
    }
    for seed in 0..u64::try_from(rounds_or(12_000, 6)).unwrap() {
        let picks = Picks { state: seed, random: true };
        let reference = coasting_run(picks, false);
        assert_eq!(coasting_run(picks, true), reference, "乱数 {seed}");
        woke = woke.saturating_add(u64::try_from(reference.1.len()).unwrap());
    }
    assert!(coasted > 0 && woke > 0, "比べた世界で待機が一つも起きていない");
}

#[test]
fn periods_within_a_bound_are_counted_exactly() {
    use crate::timer::Bound;
    let seven = Period::new(Duration::from_nanos(7)).unwrap();
    for start in [0u64, 1, 6, 100, u64::MAX - 20, u64::MAX] {
        for limit in [0u64, 1, 7, 13, 14, 15, 1_000, u64::MAX - 7, u64::MAX] {
            let count = |within: &dyn Fn(u64) -> bool| (1u64..).map_while(|i| i.checked_mul(7).and_then(|span| start.checked_add(span))).take_while(|t| within(*t)).take(10_001).count();
            let before = u64::try_from(count(&|t| t < limit)).unwrap();
            let up_to = u64::try_from(count(&|t| t <= limit)).unwrap();
            if before > 10_000 || up_to > 10_000 {
                // 数え上げが長すぎる組は、式で確かめる。
                assert_eq!(Bound::UpTo(at(limit)).periods_after(at(start), seven), limit.saturating_sub(start) / 7);
                continue;
            }
            assert_eq!(Bound::Before(at(limit)).periods_after(at(start), seven), before, "{start} {limit}");
            assert_eq!(Bound::UpTo(at(limit)).periods_after(at(start), seven), up_to, "{start} {limit}");
        }
    }
}

// ---- 保留の記録は増え続けない (レビュー 1.3 の再現例) ----

#[test]
fn unmapping_the_same_backing_again_and_again_holds_it_once() {
    // 再現例: マッピング数 1・実体数 1・実体 1 ページの上限のもとで、実行権を返さないスレッドが
    // いる間に同じページの対応づけと解除を 4096 回繰り返すと、保留の記録が 4096 個になった。
    let limits = Limits::DEFAULT.with_workers(2).with_mappings(1).with_backings(1).with_backing_bytes(PAGE);
    let mut k = kernel_with(limits);
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let b = ok!(k, k.create_backing(p, PAGE));
    ok!(k, k.map(p, range(0x1000, PAGE), backed(b, 0), Prot::READ_WRITE));
    let lent = ok!(k, k.grant(W0)).unwrap();
    for _ in 0..rounds(4096) {
        assert_eq!(ok!(k, k.unmap(p, range(0x1000, PAGE))), PAGE);
        ok!(k, k.map(p, range(0x1000, PAGE), backed(b, 0), Prot::READ_WRITE));
        let space = &k.processes.get(p).unwrap().space;
        assert_eq!(space.limbo.as_slice(), &[b]);
        assert!(space.limbo.capacity() <= 4, "保留の容量が増え続けている: {}", space.limbo.capacity());
        assert_eq!(k.backings.get(b).unwrap().limbo, 1);
    }
    // マッピングも保持も無くしても、古い世代の実行が残る間は解放しない。
    ok!(k, k.unmap(p, range(0x1000, PAGE)));
    held_until_the_old_run_returns(&mut k, p, t, lent, b);
}

/// `backing` を外して保持も手放した後: 中断の要求が出ていて、古い世代の実行 `lent` が残る間は解放せず、
/// 返ると保留が外れて解放される。
fn held_until_the_old_run_returns(k: &mut Kernel, p: ProcessId, t: ThreadId, lent: RunPermit, backing: BackingId) {
    ok!(k, k.release_backing(p, backing));
    assert_eq!(drain(k), vec![Effect::Interrupt { worker: W0, thread: t, run: lent.run() }]);
    assert_eq!(k.observe().backing_len(backing), Ok(PAGE));
    assert_eq!(ok!(k, k.relinquish(lent, Stop::Yielded, Budget::new(1))), ThreadFate::Ready);
    assert_eq!(drain(k), vec![Effect::BackingReclaimed { backing }]);
    assert_eq!(k.observe().backing_len(backing), Err(Error::Stale(Tag::Backing)));
    assert!(k.processes.get(p).unwrap().space.limbo.is_empty());
}

#[test]
fn two_backings_unmapped_together_are_each_held_once() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let _ = thread(&mut k, p);
    let a = ok!(k, k.create_backing(p, 2 * PAGE));
    let b = ok!(k, k.create_backing(p, PAGE));
    ok!(k, k.map(p, range(0x1000, PAGE), backed(a, 0), Prot::READ));
    ok!(k, k.map(p, range(0x2000, PAGE), backed(b, 0), Prot::READ));
    ok!(k, k.map(p, range(0x3000, PAGE), backed(a, PAGE), Prot::READ));
    let lent = ok!(k, k.grant(W0)).unwrap();
    assert_eq!(ok!(k, k.unmap(p, range(0x1000, 3 * PAGE))), 3 * PAGE);
    assert_eq!(k.processes.get(p).unwrap().space.limbo.as_slice(), &[a, b]);
    assert_eq!((k.backings.get(a).unwrap().limbo, k.backings.get(b).unwrap().limbo), (1, 1));
    ok!(k, k.release_backing(p, a));
    ok!(k, k.release_backing(p, b));
    assert_eq!(ok!(k, k.relinquish(lent, Stop::Yielded, Budget::new(1))), ThreadFate::Ready);
    let effects = drain(&mut k);
    assert!(effects.contains(&Effect::BackingReclaimed { backing: a }));
    assert!(effects.contains(&Effect::BackingReclaimed { backing: b }));
}

// ---- 権限の変更は項目を増やし続けない (レビュー 3.1 の再現例) ----

#[test]
fn protecting_to_the_same_protection_changes_nothing() {
    // 再現例: マッピング数の上限が 1 のとき、3 ページの読み書きマッピングの中央のページへ
    // 同じ権限を設定すると、分割しようとして上限で拒否された。
    let mut k = kernel_with(Limits::DEFAULT.with_workers(2).with_mappings(1));
    let (p, _) = process(&mut k);
    let _ = thread(&mut k, p);
    let b = ok!(k, k.create_backing(p, 3 * PAGE));
    let mapped = ok!(k, k.map(p, range(0x1000, 3 * PAGE), backed(b, 0), Prot::READ_WRITE));
    let lent = ok!(k, k.grant(W0)).unwrap();
    let before = k.snapshot().unwrap();
    assert_eq!(k.protect(p, range(0x2000, PAGE), Prot::READ_WRITE), Ok(mapped));
    // 世代も進まず、実行中のスレッドへの中断も出ない。
    assert_eq!(k, before);
    assert_eq!(k.pending_effects(), 0);
    // 本当に分割が要る変更は、上限で拒否する。
    assert_eq!(k.protect(p, range(0x2000, PAGE), Prot::READ), Err(Error::Exhausted(Resource::Mappings)));
    assert_eq!(k, before);
    assert_eq!(ok!(k, k.relinquish(lent, Stop::Yielded, Budget::new(1))), ThreadFate::Ready);
}

#[test]
fn protect_round_trips_do_not_fragment_a_mapping() {
    // 再現例: 32 MiB の読み書きマッピングで、ページ単位に 読み書き → 読み出しだけ → 読み書き と
    // 戻す操作を繰り返すと、同じ権限の項目が 4095 個に分かれ、次の変更が上限で拒否された。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let pages = 8192u64;
    let b = ok!(k, k.create_backing(p, pages * PAGE));
    ok!(k, k.map(p, range(0x10_0000, pages * PAGE), backed(b, 0), Prot::READ_WRITE));
    for page in (1..pages - 1).step_by(2).take(rounds(4095)) {
        let one = range(0x10_0000 + page * PAGE, PAGE);
        ok!(k, k.protect(p, one, Prot::READ));
        assert_eq!(k.mapping_count(p), Ok(3));
        ok!(k, k.protect(p, one, Prot::READ_WRITE));
        assert_eq!(k.mapping_count(p), Ok(1));
    }
    assert_eq!(k.backings.get(b).unwrap().maps, 1);
    // ばらばらの権限にしてから全体を同じ権限へ戻すと、一つの項目へ戻る。
    for page in (1..64).step_by(2) {
        ok!(k, k.protect(p, range(0x10_0000 + page * PAGE, PAGE), Prot::READ));
    }
    assert_eq!(k.mapping_count(p), Ok(65));
    ok!(k, k.protect(p, range(0x10_0000, pages * PAGE), Prot::READ_WRITE));
    assert_eq!(k.mapping_count(p), Ok(1));
    assert_eq!(k.backings.get(b).unwrap().maps, 1);
    assert_eq!(read(&k, p, 0x10_0000, pages * PAGE).unwrap().bytes(), pages * PAGE);
}

#[test]
fn protect_counts_the_mappings_left_after_merging() {
    // 上限ちょうどの数で、分割と結合が同時に起きる変更は、結果の数で判定する。
    let mut k = kernel_with(Limits::DEFAULT.with_workers(2).with_mappings(2));
    let (p, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, 3 * PAGE));
    ok!(k, k.map(p, range(0x1000, 2 * PAGE), backed(b, 0), Prot::READ_WRITE));
    ok!(k, k.map(p, range(0x3000, PAGE), backed(b, 2 * PAGE), Prot::READ));
    // 2 ページ目を読み出しだけにする: 前の項目が分かれ、後ろの項目とまとまる。数は 2 のまま。
    ok!(k, k.protect(p, range(0x2000, PAGE), Prot::READ));
    assert_eq!(k.mapping_count(p), Ok(2));
    assert_eq!(k.mapping_at(p, GuestAddr::new(0x2000)).unwrap().map(|m| m.range()), Some(range(0x2000, 2 * PAGE)));
    // 別名 (実体の中の位置が続かない) や、別の実体とはまとめない。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, 2 * PAGE));
    let c = ok!(k, k.create_backing(p, PAGE));
    ok!(k, k.map(p, range(0x1000, PAGE), backed(b, 0), Prot::READ));
    ok!(k, k.map(p, range(0x2000, PAGE), backed(b, 0), Prot::READ_WRITE));
    ok!(k, k.map(p, range(0x3000, PAGE), backed(c, 0), Prot::READ));
    ok!(k, k.protect(p, range(0x2000, PAGE), Prot::READ));
    assert_eq!(k.mapping_count(p), Ok(3));
}

#[test]
fn only_a_change_that_takes_a_permission_away_stops_running_threads() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let b = ok!(k, k.create_backing(p, PAGE));
    let mapped = ok!(k, k.map(p, range(0x1000, PAGE), backed(b, 0), Prot::READ));
    let lent = ok!(k, k.grant(W0)).unwrap();
    // 増やすだけ: 世代は進むが、中断は要求しない。
    let widened = ok!(k, k.protect(p, range(0x1000, PAGE), Prot::READ_WRITE));
    assert!(widened > mapped);
    assert!(drain(&mut k).is_empty());
    // 書き込みを足し、読み出しを外す: 減る権限があるので中断を要求する。
    ok!(k, k.protect(p, range(0x1000, PAGE), Prot::NONE.with(Access::Write).with(Access::Execute)));
    assert_eq!(drain(&mut k), vec![Effect::Interrupt { worker: W0, thread: t, run: lent.run() }]);
    assert_eq!(ok!(k, k.relinquish(lent, Stop::Yielded, Budget::new(1))), ThreadFate::Ready);
}

// ---- 見張りの頁と書き込み時の複製 ----

#[test]
fn guarded_and_copy_on_write_pages_fault_with_their_own_kinds() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, 2 * PAGE));
    ok!(k, k.map(p, range(0x1000, PAGE), backed(b, 0), Prot::READ_WRITE.guarded()));
    ok!(k, k.map(p, range(0x2000, PAGE), backed(b, PAGE), Prot::READ_EXECUTE.copy_on_write()));
    let kind = |k: &Kernel, addr, access| k.translate(p, range(addr, 1), access).unwrap().map(|span| span.offset().get()).map_err(|fault| fault.kind());
    // 見張りは、見張りの下の権限が許すアクセスを止める。許さないアクセスは権限なしで、見張りは残る
    // (Windows の PAGE_GUARD。sake の guest/guard.golden の write.page2)。
    assert_eq!(kind(&k, 0x1000, Access::Read), Err(MemFaultKind::Guarded));
    assert_eq!(kind(&k, 0x1000, Access::Write), Err(MemFaultKind::Guarded));
    assert_eq!(kind(&k, 0x1000, Access::Execute), Err(MemFaultKind::Denied));
    // 書き込み時の複製の見張りは、書き込みも見張りで止める。
    ok!(k, k.map(p, range(0x3000, PAGE), backed(b, 0), Prot::READ.copy_on_write().guarded()));
    assert_eq!(kind(&k, 0x3000, Access::Write), Err(MemFaultKind::Guarded));
    assert_eq!(kind(&k, 0x3000, Access::Execute), Err(MemFaultKind::Denied));
    ok!(k, k.unmap(p, range(0x3000, PAGE)));
    // 書き込み時の複製は、読み出しと実行を通し、書き込みだけを複製の失敗にする。
    assert_eq!(kind(&k, 0x2000, Access::Read), Ok(PAGE));
    assert_eq!(kind(&k, 0x2000, Access::Execute), Ok(PAGE));
    assert_eq!(kind(&k, 0x2000, Access::Write), Err(MemFaultKind::CopyOnWrite));
    // 見張りを外すのは権限を足す変更なので、実行中のスレッドを止めない。
    let (_, _) = thread(&mut k, p);
    let lent = ok!(k, k.grant(W0)).unwrap();
    ok!(k, k.protect(p, range(0x1000, PAGE), Prot::READ_WRITE.guarded().unguarded()));
    assert!(drain(&mut k).is_empty());
    assert_eq!(kind(&k, 0x1000, Access::Write), Ok(0));
    // 見張りを付けるのは全ての権限を外す変更なので、止める。
    ok!(k, k.protect(p, range(0x1000, PAGE), Prot::READ.guarded()));
    assert_eq!(drain(&mut k).len(), 1);
    assert_eq!(ok!(k, k.relinquish(lent, Stop::Yielded, Budget::new(1))), ThreadFate::Ready);
}

#[test]
fn privatizing_replaces_exactly_the_range_and_keeps_the_rest() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let a = ok!(k, k.create_backing(p, 4 * PAGE));
    let n = ok!(k, k.create_backing(p, 3 * PAGE));
    let copy = Prot::READ_EXECUTE.copy_on_write();
    ok!(k, k.map(p, range(0x10000, 4 * PAGE), backed(a, 0), copy));
    let mapped = k.mapped_bytes(p).unwrap();
    let before = k.map_generation(p).unwrap();
    // 一つのマッピングの内側: 左右は元の実体の位置のまま残り、真ん中は新しい実体を書ける権限で見せる。
    let generation = ok!(k, k.privatize(p, range(0x11000, 2 * PAGE), n, BackingOffset::new(PAGE)));
    assert_eq!(generation, k.map_generation(p).unwrap());
    assert!(generation > before);
    assert_eq!(k.mapping_count(p), Ok(3));
    assert_eq!(k.mapped_bytes(p), Ok(mapped));
    let middle = k.mapping_at(p, GuestAddr::new(0x12fff)).unwrap().unwrap();
    assert_eq!((middle.range(), middle.prot(), middle.source()), (range(0x11000, 2 * PAGE), copy.copied(), backed(n, PAGE)));
    assert_eq!(copy.copied(), Prot::READ_WRITE.with(Access::Execute));
    assert_eq!(read(&k, p, 0x10fff, 1).unwrap().offset().get(), PAGE - 1);
    assert_eq!(read(&k, p, 0x13000, 1).unwrap().offset().get(), 3 * PAGE);
    let write = |k: &Kernel, addr| k.translate(p, range(addr, 1), Access::Write).unwrap().map(|span| (span.backing(), span.offset().get())).map_err(|fault| fault.kind());
    assert_eq!(write(&k, 0x11000), Ok((n, PAGE)));
    assert_eq!(write(&k, 0x10000), Err(MemFaultKind::CopyOnWrite));
    assert_eq!(write(&k, 0x13000), Err(MemFaultKind::CopyOnWrite));
    assert_eq!((k.backings.get(a).unwrap().maps, k.backings.get(n).unwrap().maps), (2, 1));
    assert_eq!(k.backings.get(n).unwrap().executable, 1);
    // 二つのマッピングにまたがる範囲は、一つのマッピングになる (左の端を分割し、右は全て覆う)。
    ok!(k, k.privatize(p, range(0x10000, PAGE), n, BackingOffset::new(0)));
    assert_eq!(k.mapping_count(p), Ok(3));
    ok!(k, k.map(p, range(0x20000, PAGE), backed(a, 0), copy));
    ok!(k, k.map(p, range(0x21000, PAGE), backed(n, 0), copy));
    let fresh = ok!(k, k.create_backing(p, 2 * PAGE));
    ok!(k, k.privatize(p, range(0x20000, 2 * PAGE), fresh, BackingOffset::new(0)));
    let joined = k.mapping_at(p, GuestAddr::new(0x20000)).unwrap().unwrap();
    assert_eq!((joined.range(), joined.source()), (range(0x20000, 2 * PAGE), backed(fresh, 0)));
    assert_eq!(k.mapped_bytes(p), Ok(mapped + 2 * PAGE));
}

#[test]
fn privatizing_refuses_what_is_not_copy_on_write_without_changing_state() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let a = ok!(k, k.create_backing(p, 4 * PAGE));
    let n = ok!(k, k.create_backing(p, PAGE));
    let theirs = ok!(k, k.create_backing(q, PAGE));
    let copy = Prot::READ.copy_on_write();
    ok!(k, k.map(p, range(0x1000, PAGE), backed(a, 0), copy));
    ok!(k, k.map(p, range(0x3000, PAGE), MapSource::Reserved, Prot::NONE));
    ok!(k, k.map(p, range(0x4000, PAGE), backed(a, PAGE), Prot::READ));
    ok!(k, k.map(p, range(0x5000, PAGE), backed(a, 2 * PAGE), copy));
    ok!(k, k.map(p, range(0x6000, PAGE), backed(a, 3 * PAGE), Prot::READ_EXECUTE.copy_on_write()));
    let before = k.snapshot().unwrap();
    let mut bytes = Bytes::default();
    bytes.0.insert(a, vec![7; 4 * SIZE]);
    bytes.0.insert(n, vec![0; SIZE]);
    let mut seen = Seen::default();
    for (start, len, backing, offset, refusal) in [
        (0x1000, 2 * PAGE, n, 0, Error::Refused(Refusal::NotMapped)),
        (0x3000, PAGE, n, 0, Error::Refused(Refusal::NotBacked)),
        (0x4000, PAGE, n, 0, Error::Refused(Refusal::NotCopyOnWrite)),
        (0x5000, 2 * PAGE, n, 0, Error::Refused(Refusal::NotCopyOnWrite)),
        (0x1000, PAGE, a, 0, Error::Refused(Refusal::SameBacking)),
        (0x1000, PAGE, n, 1, Error::Refused(Refusal::Misaligned)),
        (0x1000, PAGE, n, PAGE, Error::Refused(Refusal::BeyondBacking)),
        (0x1000, PAGE, theirs, 0, Error::Refused(Refusal::NotHeld)),
        (0x1001, PAGE, n, 0, Error::Refused(Refusal::Misaligned)),
    ] {
        let offset = BackingOffset::new(offset);
        assert_eq!(k.prepare_privatize(p, range(start, len), backing, offset), Err(refusal), "{start:#x}");
        assert_eq!(k.privatize(p, range(start, len), backing, offset), Err(refusal), "{start:#x}");
        let observed = privatize_observed(&mut k, &mut bytes, &mut seen, p, range(start, len), backing, offset);
        assert_eq!(observed, Err(PrivatizeError::Kernel(refusal)), "{start:#x}");
        assert_eq!(k, before);
    }
    // 拒まれる差し替えでは、新しい実体へ何も書かず、何も知らせない。
    assert_eq!(bytes.0[&n], vec![0; SIZE]);
    assert!(seen.changes.is_empty());
    // マッピングの数の割り当てが、端の分割を拒む (今は 5 個。内側を差し替えると 7 個になる)。
    let big = ok!(k, k.create_backing(p, 3 * PAGE));
    ok!(k, k.unmap(p, range(0x1000, PAGE)));
    ok!(k, k.map(p, range(0x10000, 3 * PAGE), backed(big, 0), copy));
    ok!(k, k.set_quota(p, Quota::UNLIMITED.with_mappings(6)));
    let full = k.snapshot().unwrap();
    assert_eq!(k.privatize(p, range(0x11000, PAGE), n, BackingOffset::new(0)), Err(Error::Exhausted(Resource::Mappings)));
    assert_eq!(k.prepare_privatize(p, range(0x11000, PAGE), n, BackingOffset::new(0)), Err(Error::Exhausted(Resource::Mappings)));
    // 割り当てで拒まれる差し替えでも、内容を写す前に拒むので、新しい実体へ何も書かない。
    bytes.0.insert(big, vec![9; 3 * SIZE]);
    let observed = privatize_observed(&mut k, &mut bytes, &mut seen, p, range(0x11000, PAGE), n, BackingOffset::new(0));
    assert_eq!(observed, Err(PrivatizeError::Kernel(Error::Exhausted(Resource::Mappings))));
    assert_eq!(bytes.0[&n], vec![0; SIZE]);
    assert!(seen.changes.is_empty());
    assert_eq!(k, full);
    // 端を分割しない差し替えは、数を増やさないので通る。
    let whole = ok!(k, k.create_backing(p, 3 * PAGE));
    ok!(k, k.privatize(p, range(0x10000, 3 * PAGE), whole, BackingOffset::new(0)));
    assert_eq!(k.mapping_count(p), Ok(5));
}

#[test]
fn privatizing_stops_running_threads_and_holds_the_old_backing() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let a = ok!(k, k.create_backing(p, PAGE));
    let n = ok!(k, k.create_backing(p, PAGE));
    ok!(k, k.map(p, range(0x1000, PAGE), backed(a, 0), Prot::READ.copy_on_write()));
    let lent = ok!(k, k.grant(W0)).unwrap();
    // 実行中のスレッドは差し替えた範囲を古い実体で見ているかもしれないので、中断を求める。
    ok!(k, k.privatize(p, range(0x1000, PAGE), n, BackingOffset::new(0)));
    assert_eq!(k.processes.get(p).unwrap().space.limbo.as_slice(), &[a]);
    assert_eq!(read(&k, p, 0x1000, 1).unwrap().backing(), n);
    // 保持を手放しても、古い世代の実行が残る間は古い実体を解放しない。
    held_until_the_old_run_returns(&mut k, p, t, lent, a);
}

// ---- 権限とアクセスの全ての組 (レビュー 4.1) ----

#[test]
fn every_protection_allows_exactly_its_own_accesses() {
    // 権限 8 通り × アクセス 3 通りの期待を、判定の式を使わずに一つずつ書く。
    // 列は (読み出し, 書き込み, 実行) の権限と、読み出し・書き込み・実行のアクセスが通るか。
    const TABLE: [((bool, bool, bool), [bool; 3]); 8] = [
        ((false, false, false), [false, false, false]),
        ((true, false, false), [true, false, false]),
        ((false, true, false), [false, true, false]),
        ((true, true, false), [true, true, false]),
        ((false, false, true), [false, false, true]),
        ((true, false, true), [true, false, true]),
        ((false, true, true), [false, true, true]),
        ((true, true, true), [true, true, true]),
    ];
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, PAGE));
    for ((r, w, x), expected) in TABLE {
        let prot = Prot::NONE.with_if(Access::Read, r).with_if(Access::Write, w).with_if(Access::Execute, x);
        ok!(k, k.map(p, range(0x1000, PAGE), backed(b, 0), prot));
        for (access, allowed) in [Access::Read, Access::Write, Access::Execute].into_iter().zip(expected) {
            assert_eq!(prot.allows(access), allowed, "{prot:?} {access:?}");
            let reached = k.translate(p, range(0x1000, 1), access).unwrap();
            assert_eq!(reached.map_err(|fault| fault.kind()).map(|span| span.backing()), if allowed { Ok(b) } else { Err(MemFaultKind::Denied) }, "{prot:?} {access:?}");
        }
        ok!(k, k.unmap(p, range(0x1000, PAGE)));
    }
}

// ---- Effect の取り出しは入力である (レビュー 1.4 の再現例) ----

#[test]
fn the_input_sequence_alone_decides_the_replies() {
    // 再現例: Effect の上限が 4 のとき、資源を作って手放した後の 2 個目の資源の作成は、
    // 間で Effect を取り出したかどうかで結果が変わる。取り出しが入力に無いと、同じ入力の列が
    // 二通りの結果を持ってしまう。
    let run = |polls: bool| {
        let mut k = kernel_with(Limits::DEFAULT.with_effects(4));
        let page = PageSize::new(PAGE).unwrap();
        let spec = SignalSpec::new(SignalMode::Keep, 1);
        let Ok(Reply::Process(p, _)) = k.apply(Input::CreateProcess(AddrWidth::Bits32, page)) else { panic!() };
        let Ok(Reply::Object(object)) = k.apply(Input::CreateObject(p, spec)) else { panic!() };
        let mut replies = vec![k.apply(Input::ReleaseObject(p, object))];
        if polls {
            replies.push(k.apply(Input::PollEffect));
        }
        replies.push(k.apply(Input::CreateObject(p, spec)));
        k.audit().unwrap();
        (replies, k, object)
    };
    let (without, state, _) = run(false);
    assert_eq!(without.last(), Some(&Err(Error::Exhausted(Resource::Effects))));
    let (with, polled, object) = run(true);
    assert_eq!(with.get(1), Some(&Ok(Reply::Effect(Some(Effect::ObjectReclaimed { object })))));
    assert!(matches!(with.last(), Some(Ok(Reply::Object(_)))));
    assert_ne!(state, polled);
    // 同じ入力の列は、同じ返答と同じ状態になる。
    let (again, same, _) = run(true);
    assert_eq!((with, &polled), (again, &same));
    // 空のキューからの取り出しも入力で、何も変えない。
    let mut k = kernel();
    let before = k.snapshot().unwrap();
    assert_eq!(k.apply(Input::PollEffect), Ok(Reply::Effect(None)));
    assert_eq!(k, before);
}

// ---- 届け先を間違えた実行権は失われない (レビュー 2.2 の再現例) ----

#[test]
fn a_permit_given_to_the_wrong_kernel_comes_back() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let mut other = Kernel::new(InstanceId::new(2), Limits::DEFAULT).unwrap().0;
    let permit = ok!(k, k.grant(W0)).unwrap();
    let before = other.snapshot().unwrap();
    // 再現例: 別の実行インスタンスへ返すと、拒否はされるが実行権が消え、スレッドは実行中のまま残った。
    let refused = other.relinquish(permit, Stop::Trap, Budget::new(1)).unwrap_err();
    assert_eq!(refused.error(), Error::Foreign);
    assert_eq!(other, before);
    assert_eq!((k.thread_phase(t), k.running_count()), (Ok(ThreadPhase::Running), 1));
    // 取り戻した実行権を、貸した実行インスタンスへ返せる。
    let permit = refused.into_permit().unwrap();
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Trap, Budget::new(1))), ThreadFate::Servicing);
    assert_eq!((k.thread_phase(t), k.running_count()), (Ok(ThreadPhase::Servicing), 0));
    assert_eq!(k.grant(W0), Ok(None), "返した worker がまだ実行権を持っている扱いになった");
}

#[test]
fn a_failure_after_acceptance_consumes_the_permit() {
    // 受理した後の内部の障害 (ここでは、貸し出しの記録が消えている) は、拒否と区別して報告する。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let _ = thread(&mut k, p);
    let permit = ok!(k, k.grant(W0)).unwrap();
    assert!(k.running.pop().is_some());
    let failed = k.relinquish(permit, Stop::Trap, Budget::new(1)).unwrap_err();
    assert_eq!(failed, NotRelinquished::Failed(Error::Broken(Invariant::RunOnePermit)));
    assert_eq!(failed.error(), Error::Broken(Invariant::RunOnePermit));
    assert_eq!(failed.into_permit(), None);
}

// ---- 資源の ID は発行元を持つ (レビュー 2.1 の再現例) ----

/// 同じ手順で作った二つの状態。ID のスロットと世代は同じで、発行元だけが違う。
struct Issued {
    k: Kernel,
    p: ProcessId,
    t: ThreadId,
    o: ObjectId,
    b: BackingId,
    timer: TimerId,
    io: IoId,
    c: ChannelId,
}

fn pair_member(instance: u64) -> Issued {
    let mut k = Kernel::new(InstanceId::new(instance), Limits::DEFAULT.with_workers(2)).unwrap().0;
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    assert_eq!(trap(&mut k, W0), t);
    let o = event(&mut k, p);
    let b = ok!(k, k.create_backing(p, 2 * PAGE));
    ok!(k, k.map(p, range(0x1000, PAGE), backed(b, 0), Prot::READ));
    let timer = ok!(k, k.create_timer(p, o));
    let io = ok!(k, k.prepare_io(p, IoLinks::NONE));
    let c = ok!(k, k.create_channel(p, ChannelSpec::messages(2).each_up_to(8))).channel();
    Issued { k, p, t, o, b, timer, io, c }
}

#[test]
fn a_resource_id_from_another_kernel_is_foreign() {
    // 再現例: 二つの実行インスタンスで、片方が発行した実体の ID をもう片方の解放へ渡すと成功し、
    // 関係のない実体が解放された。別のインスタンスのプロセスの ID での対応づけも成功した。
    let mut first = pair_member(1);
    let mut second = pair_member(2);
    assert_eq!((first.b.slot(), first.b.generation()), (second.b.slot(), second.b.generation()));
    assert_ne!(first.b, second.b);
    assert_eq!((first.b.issuer(), second.b.issuer()), (InstanceId::new(1), InstanceId::new(2)));
    let before = second.k.snapshot().unwrap();
    assert_eq!(second.k.release_backing(second.p, first.b), Err(Error::Foreign));
    assert_eq!(second.k.map(first.p, range(0x8000, PAGE), MapSource::Reserved, Prot::NONE), Err(Error::Foreign));
    assert_eq!(second.k, before);
    assert_eq!(second.k.observe().backing_len(second.b), Ok(2 * PAGE));
    // 自分の ID は使える。
    ok!(first.k, first.k.release_backing(first.p, first.b));
}

#[test]
fn a_foreign_id_is_refused_in_every_position() {
    // どの操作のどの引数でも、別の実行インスタンスの ID は、状態を変えずに Foreign で拒否する。
    // lint foreign-ids-tested が、Input の ID の引数が全てここにあることを確かめる。
    let mut own = pair_member(1);
    let other = pair_member(2);
    let (p, t, o, b, timer, io, c) = (own.p, own.t, own.o, own.b, own.timer, own.io, own.c);
    let (fp, ft, fo, fb, ftimer, fio, fc) = (other.p, other.t, other.o, other.b, other.timer, other.io, other.c);
    let mut buffers = [[0u8; 8]; 2];
    let [first_buffer, second_buffer] = &mut buffers;
    let pipe = ChannelSpec::stream(8);
    let spec = SignalSpec::new(SignalMode::Keep, 1);
    let code = ExitCode::new(1);
    let page = range(0x8000, PAGE);
    let done = Completion::new(InstanceId::new(1), CompletionKind::Io { io: fio, outcome: IoOutcome::Done { transferred: 0 } });
    let foreign_target = [fo];
    let own_target = [o];
    let inputs: Vec<Input<'_>> = vec![
        Input::ExitProcess(fp, code),
        Input::CreateThread(fp, Start::Ready),
        Input::ContinueThread(ft),
        Input::SuspendThread(ft),
        Input::UnsuspendThread(ft),
        Input::TerminateThread(ft, code),
        Input::SetQuota(fp, Quota::UNLIMITED),
        Input::GrantThread(W0, ft),
        Input::PreemptThread(ft),
        Input::SetPriority(ft, Priority::DEFAULT),
        Input::CreateObject(fp, spec),
        Input::RetainObject(fp, o),
        Input::RetainObject(p, fo),
        Input::ReleaseObject(fp, o),
        Input::ReleaseObject(p, fo),
        Input::Signal(fp, o, SignalOp::Set(1)),
        Input::Signal(p, fo, SignalOp::Set(1)),
        Input::Wait(ft, &own_target, WaitMode::Any, Deadline::Never, Interruptible::No),
        Input::Wait(t, &foreign_target, WaitMode::Any, Deadline::Never, Interruptible::No),
        Input::InterruptWait(ft),
        Input::CreateTimer(fp, o),
        Input::CreateTimer(p, fo),
        Input::ArmTimer(ftimer, at(5), None),
        Input::DisarmTimer(ftimer),
        Input::DropTimer(ftimer),
        Input::PrepareIo(fp, IoLinks::NONE),
        Input::PrepareIo(p, IoLinks::NONE.with_target(fo)),
        Input::PrepareIo(p, IoLinks::NONE.with_notify(fo)),
        Input::IssueIo(fio),
        Input::CancelIo(fio),
        Input::Complete(done),
        Input::PublishIo(fio),
        Input::ReleaseIo(fio),
        Input::CreateBacking(fp, PAGE),
        Input::RetainBacking(fp, b),
        Input::RetainBacking(p, fb),
        Input::ReleaseBacking(fp, b),
        Input::ReleaseBacking(p, fb),
        Input::Map(fp, page, MapSource::Reserved, Prot::NONE),
        Input::Map(p, page, backed(fb, 0), Prot::READ),
        Input::Unmap(fp, range(0x1000, PAGE)),
        Input::Protect(fp, range(0x1000, PAGE), Prot::READ_WRITE),
        Input::Privatize(fp, range(0x1000, PAGE), b, BackingOffset::new(0)),
        Input::Privatize(p, range(0x1000, PAGE), fb, BackingOffset::new(0)),
        Input::PreparePrivatize(fp, range(0x1000, PAGE), b, BackingOffset::new(0)),
        Input::PreparePrivatize(p, range(0x1000, PAGE), fb, BackingOffset::new(0)),
        Input::CreateChannel(fp, pipe),
        Input::RetainChannel(fp, c, End::Send),
        Input::RetainChannel(p, fc, End::Send),
        Input::ReleaseChannel(fp, c, End::Receive),
        Input::ReleaseChannel(p, fc, End::Receive),
        Input::Send(fp, c, b"a", None),
        Input::Send(p, fc, b"a", None),
        Input::Send(p, c, b"a", Some(Parcel::Object(fo))),
        Input::Send(p, c, b"a", Some(Parcel::Backing(fb))),
        Input::Receive(fp, c, first_buffer),
        Input::Receive(p, fc, second_buffer),
    ];
    let before = own.k.snapshot().unwrap();
    for (at, input) in inputs.into_iter().enumerate() {
        let shown = format!("{input:?}");
        assert_eq!(own.k.apply(input), Err(Error::Foreign), "{at}: {shown}");
        assert_eq!(own.k, before, "{at}: {shown} が状態を変えた");
    }
    // 状態を変えない問い合わせも同じ。
    let k = &own.k;
    let addr = GuestAddr::new(0x1000);
    let unit = PageSize::new(PAGE).unwrap();
    assert_eq!(k.process_phase(fp), Err(Error::Foreign));
    assert_eq!(k.thread_count(fp), Err(Error::Foreign));
    assert_eq!(k.thread_phase(ft), Err(Error::Foreign));
    assert_eq!(k.priority(ft), Err(Error::Foreign));
    assert_eq!(k.quota(fp), Err(Error::Foreign));
    assert_eq!(k.mapped_bytes(fp), Err(Error::Foreign));
    assert_eq!(k.suspend_count(ft), Err(Error::Foreign));
    assert_eq!(k.process_of(ft), Err(Error::Foreign));
    assert_eq!(k.executed(ft), Err(Error::Foreign));
    assert_eq!(k.signal_count(p, fo), Err(Error::Foreign));
    assert_eq!(k.signal_count(fp, o), Err(Error::Foreign));
    assert_eq!(k.observe().signal_count(fo), Err(Error::Foreign));
    assert_eq!(k.object_holds(fp, o), Err(Error::Foreign));
    assert_eq!(k.object_holds(p, fo), Err(Error::Foreign));
    assert_eq!(k.backing_holds(fp, b), Err(Error::Foreign));
    assert_eq!(k.backing_holds(p, fb), Err(Error::Foreign));
    assert_eq!(k.backing_len(p, fb), Err(Error::Foreign));
    assert_eq!(k.backing_len(fp, b), Err(Error::Foreign));
    assert_eq!(k.observe().backing_len(fb), Err(Error::Foreign));
    assert_eq!(k.io_phase(fio), Err(Error::Foreign));
    assert_eq!(k.io_outcome(fio), Err(Error::Foreign));
    assert_eq!(k.channel_queued(p, fc), Err(Error::Foreign));
    assert_eq!(k.channel_queued(fp, c), Err(Error::Foreign));
    assert_eq!(k.next_message_len(p, fc), Err(Error::Foreign));
    assert_eq!(k.next_message_len(fp, c), Err(Error::Foreign));
    assert_eq!(k.observe().channel_queued(fc), Err(Error::Foreign));
    assert_eq!(k.observe().next_message_len(fc), Err(Error::Foreign));
    assert_eq!(k.translate(fp, range(0x1000, 1), Access::Read), Err(Error::Foreign));
    assert_eq!(k.mapping_at(fp, addr), Err(Error::Foreign));
    assert_eq!(k.next_mapping(fp, addr), Err(Error::Foreign));
    assert_eq!(k.find_free(fp, PAGE, unit, range(0, 0x10_0000)), Err(Error::Foreign));
    assert_eq!(k.map_generation(fp), Err(Error::Foreign));
    assert_eq!(k.mapping_count(fp), Err(Error::Foreign));
    assert_eq!(k.executable_views(fb, BackingOffset::new(0), 1, |_, _| panic!("別の実行インスタンスの実体を見せた")), Err(Error::Foreign));
    // 自分の ID は、同じ引数の位置で受理される (拒否の理由が ID であることの対照)。
    ok!(own.k, own.k.retain_backing(p, b));
    ok!(own.k, own.k.arm_timer(timer, at(5), None));
    ok!(own.k, own.k.issue_io(io));
    assert_eq!(wait_any(&mut own.k, t, &own_target), WaitStart::Blocked);
}

#[test]
fn a_restored_state_keeps_the_ids_issued_before_the_snapshot_only() {
    let mut original = pair_member(1);
    let snapshot = original.k.snapshot().unwrap();
    let mut copy = snapshot.restore(InstanceId::new(2)).unwrap().0;
    // 写しの時点までの ID は、復元した状態でもそのまま使える。
    assert_eq!(copy.observe().backing_len(original.b), Ok(2 * PAGE));
    assert_eq!(copy.thread_phase(original.t), Ok(ThreadPhase::Servicing));
    // 写しの後に、両方が同じスロット・同じ世代の資源を作る。発行元が違うので、取り違えない。
    let late = event(&mut original.k, original.p);
    let fresh = event(&mut copy, original.p);
    assert_eq!((late.slot(), late.generation()), (fresh.slot(), fresh.generation()));
    assert_eq!((late.issuer(), fresh.issuer()), (InstanceId::new(1), InstanceId::new(2)));
    // 復元元が後から発行した ID は、復元した状態には無い資源である (発行元は祖先なので Stale)。
    assert_eq!(copy.observe().signal_count(late), Err(Error::Stale(Tag::Object)));
    assert_eq!(copy.observe().signal_count(fresh), Ok(0));
    // 復元した状態が発行した ID は、復元元にとっては別の実行インスタンスのもの。
    assert_eq!(original.k.observe().signal_count(fresh), Err(Error::Foreign));
    // 解放して同じスロットを使い回しても、古い ID は古いままである。
    ok!(copy, copy.release_object(original.p, original.o));
    assert_eq!(copy.observe().signal_count(original.o), Ok(0), "タイマが固定している資源を破棄した");
    ok!(copy, copy.drop_timer(original.timer));
    assert_eq!(copy.observe().signal_count(original.o), Err(Error::Stale(Tag::Object)));
    let reused = event(&mut copy, original.p);
    assert_eq!(reused.slot(), original.o.slot());
    assert_eq!(copy.observe().signal_count(original.o), Err(Error::Stale(Tag::Object)));
    // 孫の世代でも、祖先が発行した ID を引き継ぐ。
    let grandchild = copy.snapshot().unwrap().restore(InstanceId::new(3)).unwrap().0;
    assert_eq!(grandchild.observe().backing_len(original.b), Ok(2 * PAGE));
    assert_eq!(grandchild.observe().signal_count(fresh), Ok(0));
    assert_eq!(grandchild.observe().signal_count(late), Err(Error::Stale(Tag::Object)));
    assert_eq!(copy.audit(), Ok(()));
    assert_eq!(grandchild.audit(), Ok(()));
}

#[test]
fn each_stop_reason_decides_where_the_thread_goes() {
    let fault = MemFault::new(GuestAddr::new(0x10), MemFaultKind::Unmapped);
    let quantum = Limits::DEFAULT.quantum();
    let cases = [
        (Stop::BudgetExhausted, ThreadFate::Ready),
        (Stop::Yielded, ThreadFate::Ready),
        (Stop::Trap, ThreadFate::Servicing),
        (Stop::Fault(fault), ThreadFate::Servicing),
        (Stop::Exited(ExitCode::new(5)), ThreadFate::Exited(ExitCode::new(5))),
    ];
    for (stop, fate) in cases {
        let (mut k, p, t, _other, permit) = first_of_two_lent();
        assert_eq!(ok!(k, k.relinquish(permit, stop, quantum)), fate, "{stop:?}");
        match fate {
            // 実行待ちへ戻ったスレッドは、列の末尾にいる。
            ThreadFate::Ready => assert_eq!((k.ready_thread(1), k.thread_phase(t)), (Some(t), Ok(ThreadPhase::Ready))),
            ThreadFate::Servicing => assert_eq!(k.thread_phase(t), Ok(ThreadPhase::Servicing)),
            ThreadFate::Exited(code) => {
                assert_eq!(k.thread_phase(t), Err(Error::Stale(Tag::Thread)));
                assert!(drain(&mut k).contains(&Effect::ThreadExited { thread: t, process: p, code }));
            }
        }
    }
    // 中断の要求に応じた返却は、実行待ちへ戻る。停止要求があれば、列には入らない。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let permit = ok!(k, k.grant(W0)).unwrap();
    ok!(k, k.suspend_thread(t));
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Interrupted, Budget::new(1))), ThreadFate::Ready);
    assert_eq!((k.ready_count(), ok!(k, k.grant(W0))), (0, None));
    // 実行中に受けた終了要求は、どの理由よりも先に効く。
    let (u, _) = thread(&mut k, p);
    let permit = ok!(k, k.grant(W0)).unwrap();
    ok!(k, k.terminate_thread(u, ExitCode::new(9)));
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Exited(ExitCode::new(1)), Budget::new(0))), ThreadFate::Exited(ExitCode::new(9)));
}

#[test]
fn a_stop_that_does_not_fit_the_run_is_refused_and_the_permit_comes_back() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let quantum = Limits::DEFAULT.quantum();
    let permit = ok!(k, k.grant(W0)).unwrap();
    let before = k.snapshot().unwrap();
    // 貸した量に届いていないのに、使い切ったとは言えない。
    let short = Budget::new(quantum.get() - 1);
    let refused = k.relinquish(permit, Stop::BudgetExhausted, short).unwrap_err();
    assert_eq!(refused.error(), Error::Refused(Refusal::BudgetRemains));
    assert_eq!(k, before);
    // 要求されていない中断に応じたとは言えない。
    let permit = refused.into_permit().unwrap();
    let refused = k.relinquish(permit, Stop::Interrupted, quantum).unwrap_err();
    assert_eq!(refused.error(), Error::Refused(Refusal::NotInterrupted));
    assert_eq!(k, before);
    // 拒否された実行権は失われていない。要求があれば、同じ理由が通る。
    let permit = refused.into_permit().unwrap();
    ok!(k, k.preempt_thread(t));
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Interrupted, Budget::new(0))), ThreadFate::Ready);
    // ちょうど貸した量と、区切りの都合でそれを超えた量は、使い切ったと言える。
    for consumed in [quantum, Budget::new(quantum.get() + 7)] {
        let permit = ok!(k, k.grant(W0)).unwrap();
        assert_eq!(ok!(k, k.relinquish(permit, Stop::BudgetExhausted, consumed)), ThreadFate::Ready);
    }
}

#[test]
fn the_highest_priority_runs_first_and_equals_run_in_order() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (a, _) = thread(&mut k, p);
    let (b, _) = thread(&mut k, p);
    let (c, _) = thread(&mut k, p);
    let (d, _) = thread(&mut k, p);
    assert_eq!(k.priority(a), Ok(Priority::DEFAULT));
    let high = Priority::new(Priority::DEFAULT.get() + 1);
    let low = Priority::new(Priority::DEFAULT.get() - 1);
    assert_eq!(ok!(k, k.set_priority(c, high)), Priority::DEFAULT);
    assert_eq!(ok!(k, k.set_priority(a, low)), Priority::DEFAULT);
    // 待ち順は a b c d。貸す順は、優先度の高い c、同じ優先度の中で先に待っていた b、d、最後に a。
    let mut order = Vec::new();
    for _ in 0..4 {
        let permit = ok!(k, k.grant(W0)).unwrap();
        order.push(permit.thread());
        assert_eq!(ok!(k, k.relinquish(permit, Stop::Trap, Budget::new(0))), ThreadFate::Servicing);
    }
    assert_eq!(order, vec![c, b, d, a]);
    // 優先度を変えても、列の中の待ち順は変わらない。同じ値に戻せば、先に待っていた方が先。
    for t in [a, b] {
        ok!(k, k.continue_thread(t));
    }
    ok!(k, k.set_priority(a, Priority::DEFAULT));
    assert_eq!((k.ready_thread(0), k.ready_thread(1), k.ready_thread(2)), (Some(a), Some(b), None));
    let permit = ok!(k, k.grant(W0)).unwrap();
    assert_eq!(permit.thread(), a);
    // 優先度の高いスレッドが実行待ちでも、実行中のスレッドを kome が自分で止めることは無い。
    ok!(k, k.continue_thread(c));
    assert_eq!(drain(&mut k), vec![]);
    // 譲らせるのは Personality の判断で、中断の要求は一度の実行に一度だけ出る。
    ok!(k, k.preempt_thread(a));
    ok!(k, k.preempt_thread(a));
    assert_eq!(drain(&mut k), vec![Effect::Interrupt { worker: W0, thread: a, run: permit.run() }]);
    assert_eq!(k.preempt_thread(b), Err(Error::Refused(Refusal::NotRunning)));
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Interrupted, Budget::new(3))), ThreadFate::Ready);
    assert_eq!(ok!(k, k.grant(W0)).map(|permit| permit.thread()), Some(c));
}

#[test]
fn a_named_grant_ignores_the_order_but_not_the_rules() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (a, _) = thread(&mut k, p);
    let (b, _) = thread(&mut k, p);
    let made = k.create_thread(p, Start::Suspended);
    let (held_back, _) = ok!(k, made);
    // 待ち順でも優先度でも a が先だが、名指しした b へ貸す。
    ok!(k, k.set_priority(a, Priority::new(255)));
    let named = ok!(k, k.grant_thread(W0, b));
    assert_eq!((named.thread(), k.thread_phase(b)), (b, Ok(ThreadPhase::Running)));
    let before = k.snapshot().unwrap();
    // 実行中、停止要求つき、同じ worker、存在しないスレッドへは貸さない。状態も変えない。
    assert_eq!(k.grant_thread(W1, b).map(|_| ()), Err(Error::Refused(Refusal::NotReady)));
    assert_eq!(k.grant_thread(W1, held_back).map(|_| ()), Err(Error::Refused(Refusal::NotReady)));
    assert_eq!(k.grant_thread(W0, a).map(|_| ()), Err(Error::Refused(Refusal::WorkerBusy)));
    assert_eq!(k, before);
    // 権限を減らす変更の後、古い世代の実行が残るプロセスのスレッドは、名指ししても貸さない。
    let backing = ok!(k, k.create_backing(p, PAGE));
    ok!(k, k.map(p, range(0x1000, PAGE), backed(backing, 0), Prot::READ_WRITE));
    ok!(k, k.unmap(p, range(0x1000, PAGE)));
    assert_eq!(k.grant_thread(W1, a).map(|_| ()), Err(Error::Refused(Refusal::Barrier)));
    assert_eq!(ok!(k, k.relinquish(named, Stop::Interrupted, Budget::new(0))), ThreadFate::Ready);
    let second = ok!(k, k.grant_thread(W1, a));
    assert_eq!(second.map(), k.map_generation(p).unwrap());
    let _ = k.relinquish(second, Stop::Trap, Budget::new(0));
}

/// 貸す順序の手本。列を持たず、毎回すべてのスレッドを見て選ぶ。
struct Plain {
    process: ProcessId,
    priority: u8,
    /// 実行待ちの末尾へ入った順番。
    arrived: u64,
    suspend: u32,
    phase: ThreadPhase,
    /// 古い世代で実行しているか。
    stale: bool,
}

/// 手本が選ぶ、次に貸すスレッド: 貸せるものの中で、優先度が最も高く、最も先に実行待ちになったもの。
fn plain_pick(model: &BTreeMap<ThreadId, Plain>) -> Option<ThreadId> {
    let barred = |process: ProcessId| model.values().any(|other| other.process == process && other.stale);
    model
        .iter()
        .filter(|(_, plain)| plain.phase == ThreadPhase::Ready && plain.suspend == 0 && !barred(plain.process))
        .max_by_key(|(_, plain)| (plain.priority, core::cmp::Reverse(plain.arrived)))
        .map(|(thread, _)| *thread)
}

#[test]
fn the_run_queue_lends_in_the_same_order_as_a_scan_of_every_thread() {
    // Miri では、同じ経路を少ない種で通す。
    let seeds = if cfg!(miri) { 1 } else { 40 };
    for seed in 0..seeds {
        let mut k = kernel();
        let processes = [process(&mut k).0, process(&mut k).0];
        let backings = processes.map(|p| ok!(k, k.create_backing(p, PAGE)));
        let mut model: BTreeMap<ThreadId, Plain> = BTreeMap::new();
        let mut held: Vec<RunPermit> = Vec::new();
        let mut arrivals = 0u64;
        let mut arrive = || {
            arrivals += 1;
            arrivals
        };
        let mut state = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(u64::try_from(seed).unwrap() + 1);
        let mut next = |bound: usize| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            usize::try_from(state >> 33).unwrap() % bound
        };
        for _ in 0..rounds(400) {
            let any = model.keys().copied().nth(next(model.len().max(1)));
            match next(10) {
                0 | 1 => {
                    let p = processes[next(2)];
                    let (t, _) = thread(&mut k, p);
                    let plain = Plain { process: p, priority: Priority::DEFAULT.get(), arrived: arrive(), suspend: 0, phase: ThreadPhase::Ready, stale: false };
                    model.insert(t, plain);
                }
                2 | 3 => {
                    let Some(worker) = [W0, W1].into_iter().find(|w| held.iter().all(|permit| permit.worker() != *w)) else { continue };
                    let expected = plain_pick(&model);
                    assert_eq!(k.ready_thread(0), expected, "seed {seed}");
                    let permit = ok!(k, k.grant(worker));
                    assert_eq!(permit.as_ref().map(RunPermit::thread), expected, "seed {seed}");
                    if let Some(permit) = permit {
                        model.get_mut(&permit.thread()).unwrap().phase = ThreadPhase::Running;
                        held.push(permit);
                    }
                }
                4 => {
                    if held.is_empty() { continue }
                    let permit = held.swap_remove(next(held.len()));
                    let thread = permit.thread();
                    let stop = if next(2) == 0 { Stop::Yielded } else { Stop::Trap };
                    let fate = ok!(k, k.relinquish(permit, stop, Budget::new(0)));
                    let plain = model.get_mut(&thread).unwrap();
                    plain.stale = false;
                    // 終了は要求していないので、理由のとおりに実行待ちかサービス中になる。
                    assert_eq!(fate, if stop == Stop::Yielded { ThreadFate::Ready } else { ThreadFate::Servicing });
                    if stop == Stop::Yielded {
                        plain.phase = ThreadPhase::Ready;
                        if plain.suspend == 0 {
                            plain.arrived = arrive();
                        }
                    } else {
                        plain.phase = ThreadPhase::Servicing;
                    }
                }
                5 => {
                    let Some(thread) = any else { continue };
                    let plain = model.get_mut(&thread).unwrap();
                    if plain.phase == ThreadPhase::Servicing {
                        ok!(k, k.continue_thread(thread));
                        plain.phase = ThreadPhase::Ready;
                        if plain.suspend == 0 {
                            plain.arrived = arrive();
                        }
                    }
                }
                6 => {
                    let Some(thread) = any else { continue };
                    let level = [1, Priority::DEFAULT.get(), 200][next(3)];
                    ok!(k, k.set_priority(thread, Priority::new(level)));
                    model.get_mut(&thread).unwrap().priority = level;
                }
                7 => {
                    let Some(thread) = any else { continue };
                    let plain = model.get_mut(&thread).unwrap();
                    if plain.suspend == 0 || next(3) == 0 {
                        ok!(k, k.suspend_thread(thread));
                        plain.suspend += 1;
                    } else {
                        ok!(k, k.unsuspend_thread(thread));
                        plain.suspend -= 1;
                        if plain.suspend == 0 && plain.phase == ThreadPhase::Ready {
                            plain.arrived = arrive();
                        }
                    }
                }
                8 => {
                    // 権限を減らす変更: 実行中のスレッドが古い世代になり、そのプロセスへは貸さなくなる。
                    let at = next(2);
                    let (p, backing) = (processes[at], backings[at]);
                    ok!(k, k.map(p, range(0x1000, PAGE), backed(backing, 0), Prot::READ_WRITE));
                    ok!(k, k.unmap(p, range(0x1000, PAGE)));
                    for plain in model.values_mut().filter(|plain| plain.process == p && plain.phase == ThreadPhase::Running) {
                        plain.stale = true;
                    }
                }
                _ => {
                    let Some(thread) = any else { continue };
                    if model.get(&thread).unwrap().phase != ThreadPhase::Running && model.len() > 2 {
                        let last = model.values().filter(|plain| plain.process == model.get(&thread).unwrap().process).count() == 1;
                        if !last {
                            ok!(k, k.terminate_thread(thread, ExitCode::new(0)));
                            model.remove(&thread);
                        }
                    }
                }
            }
            drain(&mut k);
            // 貸せるスレッドの数と、古い世代の実行が残るプロセスの扱いも手本と同じ。
            let barred = |process: ProcessId| model.values().any(|other| other.process == process && other.stale);
            let ready = |plain: &Plain| plain.phase == ThreadPhase::Ready && plain.suspend == 0;
            assert_eq!(k.ready_count(), model.values().filter(|plain| ready(plain) && !barred(plain.process)).count(), "seed {seed}");
            assert_eq!(k.ready_thread(0), plain_pick(&model), "seed {seed}");
        }
        // 最後に全て貸し切る。優先度と待ち順のとおりに出てくる。
        for permit in held.drain(..) {
            let thread = permit.thread();
            assert_eq!(ok!(k, k.relinquish(permit, Stop::Trap, Budget::new(0))), ThreadFate::Servicing);
            let plain = model.get_mut(&thread).unwrap();
            (plain.phase, plain.stale) = (ThreadPhase::Servicing, false);
        }
        while let Some(expected) = plain_pick(&model) {
            let permit = ok!(k, k.grant(W0)).unwrap();
            assert_eq!(permit.thread(), expected, "seed {seed}");
            assert_eq!(ok!(k, k.relinquish(permit, Stop::Trap, Budget::new(0))), ThreadFate::Servicing);
            model.get_mut(&expected).unwrap().phase = ThreadPhase::Servicing;
        }
        assert_eq!((k.ready_count(), ok!(k, k.grant(W0))), (0, None));
    }
}

#[test]
fn no_seat_is_lent_before_itself_and_any_two_are_ordered() {
    let seats = [(1u8, 5u64), (1, 6), (2, 5), (2, 6), (255, 0), (0, u64::MAX)].map(|(level, turn)| (Priority::new(level), turn));
    for a in seats {
        assert!(!crate::runq::lent_before(a, a));
        for b in seats {
            let expected = a.0 > b.0 || (a.0 == b.0 && a.1 < b.1);
            assert_eq!(crate::runq::lent_before(a, b), expected, "{a:?} {b:?}");
            assert_eq!(crate::runq::lent_before(a, b) || crate::runq::lent_before(b, a), a != b);
        }
    }
}

#[test]
fn threads_held_back_by_old_runs_return_in_their_original_order() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (other, _) = process(&mut k);
    let (runner, _) = thread(&mut k, p);
    let (a, _) = thread(&mut k, p);
    let (outside, _) = thread(&mut k, other);
    let (b, _) = thread(&mut k, p);
    ok!(k, k.set_priority(b, Priority::new(200)));
    let permit = ok!(k, k.grant_thread(W0, runner));
    let backing = ok!(k, k.create_backing(p, PAGE));
    ok!(k, k.map(p, range(0x1000, PAGE), backed(backing, 0), Prot::READ_WRITE));
    assert_eq!((k.ready_count(), k.ready_thread(0)), (3, Some(b)));
    ok!(k, k.unmap(p, range(0x1000, PAGE)));
    // 古い世代の実行が残る間、そのプロセスのスレッドは貸せるものに数えない。他のプロセスは貸せる。
    assert_eq!((k.ready_count(), k.ready_thread(0), k.ready_thread(1)), (1, Some(outside), None));
    assert_eq!(k.grant_thread(W1, b).map(|_| ()), Err(Error::Refused(Refusal::Barrier)));
    // 外れている間に実行待ちになったもの、優先度を変えたもの、停止を要求したものも、戻る時に正しく扱う。
    let (late, _) = thread(&mut k, p);
    ok!(k, k.set_priority(a, Priority::new(201)));
    ok!(k, k.suspend_thread(b));
    assert_eq!(k.ready_count(), 1);
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Interrupted, Budget::new(0))), ThreadFate::Ready);
    ok!(k, k.unsuspend_thread(b));
    // a (優先度 201)、b (200、停止を解いたので末尾の順番)、あとは待った順に outside、late、runner。
    let mut order = Vec::new();
    while let Some(permit) = ok!(k, k.grant(W0)) {
        order.push(permit.thread());
        assert_eq!(ok!(k, k.relinquish(permit, Stop::Trap, Budget::new(0))), ThreadFate::Servicing);
    }
    assert_eq!(order, vec![a, b, outside, late, runner]);
}

/// 文脈の数を一つ進めるだけの実行器。止まる理由は、決めた順に返す。
struct Counter {
    stops: Vec<Stop>,
    runs: Vec<(WorkerId, ThreadId, u32)>,
}

impl Executor for Counter {
    type Context = u32;

    fn run(&mut self, permit: &RunPermit, context: &mut u32) -> Stopped {
        *context = context.saturating_add(1);
        self.runs.push((permit.worker(), permit.thread(), *context));
        Stopped::new(self.stops.pop().unwrap_or(Stop::Yielded), permit.budget())
    }
}

#[test]
fn a_context_follows_its_thread_across_workers() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let mut contexts = Contexts::new(&k);
    let mut threads = Vec::new();
    for start in [100, 200, 300] {
        let (t, _) = thread(&mut k, p);
        contexts.insert(&k, t, start).unwrap();
        assert_eq!(contexts.insert(&k, t, 0), Err(Error::Refused(Refusal::ContextBusy)));
        threads.push(t);
    }
    let (a, b, c) = (threads[0], threads[1], threads[2]);
    // 二つの worker が、三つのスレッドを交代で実行する。文脈はスレッドに付いて回る。
    let mut executor = Counter { stops: Vec::new(), runs: Vec::new() };
    for worker in [W0, W1, W1, W0, W1, W0] {
        let ran = ok!(k, run_once(&mut k, worker, &mut executor, &mut contexts)).unwrap();
        assert_eq!((ran.stopped().stop(), ran.fate()), (Stop::Yielded, ThreadFate::Ready));
    }
    let expected = vec![(W0, a, 101), (W1, b, 201), (W1, c, 301), (W0, a, 102), (W1, b, 202), (W0, c, 302)];
    assert_eq!(executor.runs, expected);
    // 取り出している間は、同じスレッドの文脈をもう一度取り出せない。
    let permit = ok!(k, k.grant(W0)).unwrap();
    let loaded = contexts.load(&permit).unwrap();
    assert_eq!((loaded.thread(), contexts.load(&permit).map(|_| ())), (a, Err(Error::Refused(Refusal::ContextBusy))));
    contexts.save(loaded).unwrap();
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Yielded, Budget::new(0))), ThreadFate::Ready);
    // 終了まで実行したスレッドの文脈は取り除く。残りは実行を続ける。
    executor.stops = vec![Stop::Exited(ExitCode::new(4))];
    let ran = ok!(k, run_once(&mut k, W0, &mut executor, &mut contexts)).unwrap();
    assert_eq!((ran.thread(), ran.fate(), contexts.len()), (b, ThreadFate::Exited(ExitCode::new(4)), 2));
    assert_eq!(contexts.remove(b), Err(Error::Refused(Refusal::NoContext)));
    assert_eq!(contexts.remove(c), Ok(Some(302)));
    // 貸せるスレッドが無ければ、何もしない。
    for t in [a, c] {
        ok!(k, k.suspend_thread(t));
    }
    assert_eq!(ok!(k, run_once(&mut k, W0, &mut executor, &mut contexts)), None);
}

/// 置き場は、作るときの `Kernel` の生きたスレッドの文脈だけを受け入れる (レビュー e1a4c2c §2.4、再現 K2)。
#[test]
fn contexts_accept_only_live_threads_of_their_own_kernel() {
    let mut a = kernel();
    let mut b = Kernel::new(InstanceId::new(2), Limits::DEFAULT.with_workers(2)).unwrap().0;
    let (pa, _) = process(&mut a);
    let (pb, _) = process(&mut b);
    let (ta, _) = thread(&mut a, pa);
    let (tb, _) = thread(&mut b, pb);
    assert_eq!(ta.slot(), tb.slot());
    let mut contexts: Contexts<u32> = Contexts::new(&a);
    // 別の Kernel を渡しても、別の Kernel のスレッドでも拒む。どちらも何も置かない。
    assert_eq!(contexts.insert(&b, tb, 7), Err(Error::Foreign));
    assert_eq!(contexts.insert(&a, tb, 7), Err(Error::Foreign));
    assert_eq!(contexts.len(), 0);
    assert_eq!(contexts.insert(&a, ta, 1), Ok(None));
    assert_eq!(contexts.insert(&a, ta, 2), Err(Error::Refused(Refusal::ContextBusy)));
    // 終了したスレッドの文脈は置けない。
    let (gone, _) = thread(&mut a, pa);
    ok!(a, a.terminate_thread(gone, ExitCode::new(0)));
    assert_eq!(contexts.insert(&a, gone, 3), Err(Error::Stale(Tag::Thread)));
    assert_eq!((contexts.len(), contexts.remove(ta)), (1, Ok(Some(1))));
}

/// 実行していない間に終わったスレッドの文脈が残っていても、同じスロットの次のスレッドの文脈は置ける。
/// 実行のために取り出していた記録なら、返す文脈は無い (再現 K3)。
#[test]
fn a_context_left_by_an_ended_thread_gives_way_to_the_next_one() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (keep, _) = thread(&mut k, p);
    ok!(k, k.suspend_thread(keep));
    let (old, _) = thread(&mut k, p);
    let mut contexts: Contexts<u32> = Contexts::new(&k);
    contexts.insert(&k, keep, 0).unwrap();
    contexts.insert(&k, old, 5).unwrap();
    ok!(k, k.terminate_thread(old, ExitCode::new(0)));
    drain(&mut k);
    let (new, _) = thread(&mut k, p);
    assert_eq!(old.slot(), new.slot());
    assert_eq!(contexts.insert(&k, new, 1), Ok(Some(5)));
    assert_eq!((contexts.len(), contexts.remove(new)), (2, Ok(Some(1))));
    // 取り出している間に、実行を取り戻されて終わったスレッドの記録も、次のスレッドに席を譲る。
    contexts.insert(&k, new, 1).unwrap();
    let permit = ok!(k, k.grant(W0)).unwrap();
    assert_eq!(permit.thread(), new);
    let run = start_run(&mut k, permit, &mut contexts).unwrap();
    let (worker, lent) = (run.permit().worker(), run.permit().run());
    drop(run);
    ok!(k, k.terminate_thread(new, ExitCode::new(0)));
    assert_eq!(ok!(k, k.abandon_run(worker, lent)), ThreadFate::Exited(ExitCode::new(0)));
    drain(&mut k);
    let (next, _) = thread(&mut k, p);
    assert_eq!(next.slot(), new.slot());
    assert_eq!(contexts.insert(&k, next, 9), Ok(None));
    assert_eq!((contexts.len(), contexts.remove(next)), (2, Ok(Some(9))));
}

#[test]
fn a_context_is_found_by_its_slot_and_never_by_an_earlier_thread() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let mut contexts = Contexts::new(&k);
    let (first, _) = thread(&mut k, p);
    let (second, _) = thread(&mut k, p);
    // 後のスロットから置いても、前のスロットは空いたままで数えない。
    contexts.insert(&k, second, 20).unwrap();
    assert_eq!((contexts.len(), contexts.is_empty()), (1, false));
    assert_eq!(contexts.remove(first), Err(Error::Refused(Refusal::NoContext)));
    contexts.insert(&k, first, 10).unwrap();
    assert_eq!(contexts.len(), 2);
    // 終了したスレッドのスロットを次のスレッドが使う。
    ok!(k, k.terminate_thread(first, ExitCode::new(0)));
    let (reused, _) = thread(&mut k, p);
    assert_eq!((reused.slot(), reused == first), (first.slot(), false));
    // 新しいスレッドの ID では、前のスレッドの文脈を引けない・取り除けない。
    assert_eq!(contexts.remove(reused), Err(Error::Refused(Refusal::NoContext)));
    let permit = ok!(k, k.grant_thread(W0, reused));
    assert_eq!(contexts.load(&permit).map(|_| ()), Err(Error::Refused(Refusal::NoContext)));
    // 前の文脈が残っていれば、置くときに取り除いて返す (黙って捨てない)。持っている数は変わらない。
    assert_eq!(contexts.insert(&k, reused, 30), Ok(Some(10)));
    assert_eq!(contexts.len(), 2);
    assert_eq!(contexts.remove(first), Err(Error::Refused(Refusal::NoContext)));
    let mut loaded = contexts.load(&permit).unwrap();
    assert_eq!((*loaded.context(), contexts.len()), (30, 2));
    contexts.save(loaded).unwrap();
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Yielded, Budget::new(0))), ThreadFate::Ready);
    assert_eq!((contexts.remove(reused), contexts.remove(second), contexts.len()), (Ok(Some(30)), Ok(Some(20)), 0));
    assert!(contexts.is_empty());
}

#[test]
fn a_context_taken_for_an_earlier_run_is_not_put_back_over_a_later_one() {
    let mut k = kernel();
    let (t, mut contexts) = one_thread_with_context(&mut k, 1);
    let first = ok!(k, k.grant_thread(W0, t));
    let stale = contexts.load(&first).unwrap();
    // 取り出している間に文脈を取り除き、置き直して、次の実行のために取り出す。
    assert_eq!(contexts.remove(t), Ok(None));
    assert_eq!(ok!(k, k.relinquish(first, Stop::Yielded, Budget::new(0))), ThreadFate::Ready);
    contexts.insert(&k, t, 2).unwrap();
    let second = ok!(k, k.grant_thread(W0, t));
    let current = contexts.load(&second).unwrap();
    // 前の実行のために取り出した文脈は、同じスレッドでも戻せない。今の記録も壊さない。
    assert_eq!(contexts.save(stale), Err(Error::Refused(Refusal::NoContext)));
    contexts.save(current).unwrap();
    assert_eq!(ok!(k, k.relinquish(second, Stop::Yielded, Budget::new(0))), ThreadFate::Ready);
    assert_eq!(contexts.remove(t), Ok(Some(2)));
}

/// 実行の途中で文脈を取り除き、同じスレッドの文脈を置き直す。取り除く前に取り出した文脈は、
/// 置き直した文脈を上書きしない。同じ実行権でもう一度取り出しても同じである (e7323e7 レビュー §2.1)。
/// 置き場の外からは、同じ実行権で二度取り出すこともできない (exec.rs の compile_fail)。
#[test]
fn a_context_removed_during_its_run_never_overwrites_the_one_put_in_its_place() {
    // 公開の入口: start_run が取り出し、finish_run が戻す。
    let mut k = kernel();
    let (t, mut contexts) = one_thread_with_context(&mut k, 10);
    let permit = ok!(k, k.grant_thread(W0, t));
    let mut run = start_run(&mut k, permit, &mut contexts).unwrap();
    *run.context() = 11;
    assert_eq!(contexts.remove(t), Ok(None));
    contexts.insert(&k, t, 20).unwrap();
    let lost = finish_run(&mut k, run, Stopped::new(Stop::Yielded, Budget::new(0)), &mut contexts).unwrap_err();
    assert_eq!((lost.error(), k.running_count(), k.thread_phase(t)), (Error::Refused(Refusal::NoContext), 0, Ok(ThreadPhase::Servicing)));
    assert_eq!(contexts.remove(t), Ok(Some(20)));
    // 置き場の中の入口で、同じ実行権のまま取り出し直す (レビューの操作列そのもの)。
    let (t, mut contexts) = one_thread_with_context(&mut k, 10);
    let permit = ok!(k, k.grant_thread(W0, t));
    let stale = contexts.load(&permit).unwrap();
    assert_eq!(contexts.remove(t), Ok(None));
    contexts.insert(&k, t, 20).unwrap();
    let current = contexts.load(&permit).unwrap();
    assert_eq!(contexts.save(stale), Err(Error::Refused(Refusal::NoContext)));
    contexts.save(current).unwrap();
    assert_eq!(contexts.remove(t), Ok(Some(20)));
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Yielded, Budget::new(0))), ThreadFate::Ready);
}

/// 取り出しの番号を使い切ったら、何も変えずに取り出しを拒む。番号は取り除いても戻らない。
#[test]
fn load_numbers_run_out_before_anything_changes() {
    let mut k = kernel();
    let (t, mut contexts) = one_thread_with_context(&mut k, 10);
    let permit = ok!(k, k.grant_thread(W0, t));
    contexts.use_up_load_numbers();
    assert_eq!(contexts.load(&permit).map(|_| ()), Err(Error::Exhausted(Resource::Identifiers)));
    assert_eq!(contexts.remove(t), Ok(Some(10)), "拒否の後も文脈は置いたまま");
    contexts.insert(&k, t, 10).unwrap();
    assert_eq!(contexts.load(&permit).map(|_| ()), Err(Error::Exhausted(Resource::Identifiers)), "取り除いても番号は戻らない");
    assert_eq!(ok!(k, k.relinquish(permit, Stop::Yielded, Budget::new(0))), ThreadFate::Ready);
}

/// 写しから復元した Kernel は、スレッドの ID も次の実行の番号も元と同じになりうる。それでも、
/// 実行を始めた置き場と別の実行インスタンスの置き場へは戻さない。取り違えた組は、始めるときも
/// 終えるときも何も変えずに `Foreign` で拒み、実行をそのまま返す (e7323e7 レビュー §2.2)。
#[test]
fn contexts_of_a_restored_kernel_refuse_the_runs_of_the_original() {
    let mut a = kernel();
    let (p, _) = process(&mut a);
    let (t, _) = thread(&mut a, p);
    let mut b = restored(&a);
    let (mut at_a, mut at_b) = (Contexts::new(&a), Contexts::new(&b));
    assert_eq!((at_a.instance(), at_b.instance()), (a.instance(), b.instance()));
    at_a.insert(&a, t, 10).unwrap();
    at_b.insert(&b, t, 20).unwrap();
    let (pa, pb) = (ok!(a, a.grant(W0)).unwrap(), ok!(b, b.grant(W0)).unwrap());
    assert_eq!((pa.thread(), pa.run()), (pb.thread(), pb.run()), "取り違えを番号では見分けられない組");
    // 始めるとき: 実行権は自分の Kernel のものでも、置き場が別なら受け取らない。
    let before = (a.snapshot().unwrap(), b.snapshot().unwrap());
    let refused = start_run(&mut a, pa, &mut at_b).unwrap_err();
    assert_eq!(refused.error(), Error::Foreign);
    let pa = refused.into_permit().unwrap();
    let mut run_a = start_run(&mut a, pa, &mut at_a).unwrap();
    let mut run_b = start_run(&mut b, pb, &mut at_b).unwrap();
    *run_a.context() = 11;
    *run_b.context() = 21;
    // 終えるとき: 戻し先を交換すると、どちらも何も変えずに実行をそのまま返す。
    let stopped = Stopped::new(Stop::Yielded, Budget::new(1));
    let refused = finish_run(&mut a, run_a, stopped, &mut at_b).unwrap_err();
    assert_eq!(refused.error(), Error::Foreign);
    let run_a = refused.into_run().unwrap();
    let refused = finish_run(&mut b, run_b, stopped, &mut at_a).unwrap_err();
    assert_eq!(refused.error(), Error::Foreign);
    let run_b = refused.into_run().unwrap();
    assert_eq!((a.running_count(), b.running_count()), (1, 1));
    // 正しい組で終えると、それぞれの文脈がそれぞれの置き場へ戻る。
    assert_eq!(ok!(a, finish_run(&mut a, run_a, stopped, &mut at_a)).fate(), ThreadFate::Ready);
    assert_eq!(ok!(b, finish_run(&mut b, run_b, stopped, &mut at_b)).fate(), ThreadFate::Ready);
    assert_eq!((at_a.remove(t), at_b.remove(t)), (Ok(Some(11)), Ok(Some(21))));
    assert_eq!((a.running_count(), b.running_count(), a == before.0, b == before.1), (0, 0, false, false));
}

#[test]
fn a_run_that_cannot_proceed_still_returns_its_permit() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let mut contexts = Contexts::new(&k);
    let mut executor = Counter { stops: Vec::new(), runs: Vec::new() };
    // 文脈の無いスレッド: 実行せず、実行権を返してサービス中にし、失敗を返す。
    assert_eq!(run_once(&mut k, W0, &mut executor, &mut contexts), Err(Error::Refused(Refusal::NoContext)));
    assert_eq!((k.running_count(), k.thread_phase(t), executor.runs.len()), (0, Ok(ThreadPhase::Servicing), 0));
    k.audit().unwrap();
    // 状況と合わない理由を返した実行器: 文脈は戻っており、実行権も返っている。
    contexts.insert(&k, t, 7).unwrap();
    ok!(k, k.continue_thread(t));
    executor.stops = vec![Stop::Interrupted];
    assert_eq!(run_once(&mut k, W0, &mut executor, &mut contexts), Err(Error::Refused(Refusal::NotInterrupted)));
    assert_eq!((k.running_count(), k.thread_phase(t)), (0, Ok(ThreadPhase::Servicing)));
    k.audit().unwrap();
    // 実行の途中でスレッドの文脈を取り除くと、後から戻した文脈は捨てられる。
    ok!(k, k.continue_thread(t));
    let permit = ok!(k, k.grant(W0)).unwrap();
    let loaded = contexts.load(&permit).unwrap();
    assert_eq!(contexts.remove(t), Ok(None));
    assert_eq!(contexts.save(loaded), Err(Error::Refused(Refusal::NoContext)));
    assert!(contexts.is_empty());
    let _ = k.relinquish(permit, Stop::Trap, Budget::new(0));
}

/// `run_once` の失敗は理由だけで、実行権も文脈も持たない。別の実行インスタンスの置き場は借りる前に
/// 拒むので、何も変わらない (レビュー d39ef85 §1.2)。借りた後の失敗の全ての種類 (文脈が無い、文脈を
/// 取り出し中、状況と合わない理由、それぞれ終了の要求の有無) でも、失敗を返した時点で貸している
/// 実行権は無い。
#[test]
fn run_once_refuses_foreign_contexts_before_it_borrows() {
    let mut a = kernel();
    let (p, _) = process(&mut a);
    let (t, _) = thread(&mut a, p);
    let b = restored(&a);
    let mut foreign = Contexts::new(&b);
    foreign.insert(&b, t, 3).unwrap();
    let mut executor = Counter { stops: Vec::new(), runs: Vec::new() };
    let before = a.snapshot().unwrap();
    assert_eq!(run_once(&mut a, W0, &mut executor, &mut foreign), Err(Error::Foreign));
    assert_eq!((a.running_count(), a.thread_phase(t), executor.runs.len()), (0, Ok(ThreadPhase::Ready), 0));
    assert!(a == before, "借りる前の拒否で Kernel が変わった");
    assert_eq!(foreign.remove(t), Ok(Some(3)), "別の置き場の文脈に触れた");
    a.audit().unwrap();
    // 借りた後の失敗の全ての種類。どれも実行器の結果を待たずに、または受け取った後で実行権を返している。
    for (case, want) in [
        ("no-context", Error::Refused(Refusal::NoContext)),
        ("busy", Error::Refused(Refusal::ContextBusy)),
        ("bad-stop", Error::Refused(Refusal::NotInterrupted)),
    ] {
        let mut k = kernel();
        let (p, _) = process(&mut k);
        let (t, _) = thread(&mut k, p);
        let mut contexts = Contexts::new(&k);
        let mut executor = Counter { stops: Vec::new(), runs: Vec::new() };
        match case {
            "no-context" => {}
            "busy" => {
                // 取り出した実行を、同じ実行インスタンスの別の置き場で終える。元の置き場の席は取り出し中のまま残る。
                let mut other = Contexts::new(&k);
                contexts.insert(&k, t, 1).unwrap();
                let permit = ok!(k, k.grant_thread(W1, t));
                let run = start_run(&mut k, permit, &mut contexts).unwrap();
                let refused = finish_run(&mut k, run, Stopped::new(Stop::Yielded, Budget::new(0)), &mut other).map(|_| ());
                assert_eq!(refused.map_err(|refused| refused.error()), Err(Error::Refused(Refusal::NoContext)));
                ok!(k, k.continue_thread(t));
            }
            _ => {
                contexts.insert(&k, t, 1).unwrap();
                executor.stops = vec![Stop::Interrupted];
            }
        }
        assert_eq!(run_once(&mut k, W0, &mut executor, &mut contexts), Err(want), "{case}");
        assert_eq!((k.running_count(), k.thread_phase(t)), (0, Ok(ThreadPhase::Servicing)), "{case}");
        k.audit().unwrap();
    }
}

/// 名指しで借りた実行権 (`grant_thread`) で一回実行する。成功すれば文脈が進み、始める所と終える所の
/// どちらで失敗しても、理由を一つの口 (`NotRun::error`) で読め、実行権は返っている。
#[test]
fn run_permit_runs_a_named_thread_and_names_where_it_stopped() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let (u, _) = thread(&mut k, p);
    let mut contexts = Contexts::new(&k);
    contexts.insert(&k, u, 40).unwrap();
    let mut executor = Counter { stops: Vec::new(), runs: Vec::new() };
    let permit = ok!(k, k.grant_thread(W0, u));
    let ran = ok!(k, run_permit(&mut k, permit, &mut executor, &mut contexts));
    assert_eq!((ran.thread(), ran.fate(), executor.runs.last().map(|run| run.2)), (u, ThreadFate::Ready, Some(41)));
    // 始める所の失敗 (文脈が無い)。
    let permit = ok!(k, k.grant_thread(W0, t));
    let refused = run_permit(&mut k, permit, &mut executor, &mut contexts).unwrap_err();
    assert!(matches!(refused, NotRun::NotStarted(NotStarted::Failed(_))));
    assert_eq!((refused.error(), k.running_count()), (Error::Refused(Refusal::NoContext), 0));
    // 終える所の失敗 (状況と合わない理由)。
    executor.stops = vec![Stop::Interrupted];
    let permit = ok!(k, k.grant_thread(W0, u));
    let refused = run_permit(&mut k, permit, &mut executor, &mut contexts).unwrap_err();
    assert!(matches!(refused, NotRun::NotFinished(NotFinished::Failed(_))));
    assert_eq!((refused.error(), k.running_count()), (Error::Refused(Refusal::NotInterrupted), 0));
    k.audit().unwrap();
}

#[test]
fn a_bad_stop_with_a_pending_exit_ends_the_thread_and_drops_its_context() {
    // 実行中に終了を頼まれたスレッドの実行器が、状況と合わない理由を返す (レビュー 21f94c7 §5)。
    // 実行権は Trap で返り、保留された終了でスレッドは終わる。正しく終えた実行と同じく文脈も取り除く。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let (other, _) = thread(&mut k, p);
    let mut contexts = Contexts::new(&k);
    contexts.insert(&k, t, 7).unwrap();
    contexts.insert(&k, other, 8).unwrap();
    let permit = ok!(k, k.grant_thread(W0, t));
    let run = start_run(&mut k, permit, &mut contexts).unwrap();
    ok!(k, k.terminate_thread(t, CODE));
    // 予算を使い切っていないのに「使い切った」と返す。
    let refused = finish_run(&mut k, run, Stopped::new(Stop::BudgetExhausted, Budget::new(0)), &mut contexts).map(|_| ());
    assert_eq!(refused.map_err(|refused| refused.error()), Err(Error::Refused(Refusal::BudgetRemains)));
    assert_eq!(k.running_count(), 0);
    assert!(drain(&mut k).iter().any(|effect| matches!(effect, Effect::ThreadExited { thread, .. } if *thread == t)));
    // 終わったスレッドの文脈は残らない。ほかのスレッドの文脈には触れない。
    assert_eq!(contexts.remove(t), Err(Error::Refused(Refusal::NoContext)));
    assert_eq!(contexts.remove(other), Ok(Some(8)));
    assert!(contexts.is_empty());
    k.audit().unwrap();
}

#[test]
fn after_any_finished_or_refused_run_a_context_remains_exactly_while_its_thread_lives() {
    // 止まった理由の全て × 終了の要求の有無 × 使った量 (0 か全て) を数え上げる。成功しても
    // (Ok)、理由が状況と合わずに失敗しても (Failed)、文脈が残るのはスレッドが生きているときだけ。
    let stops = [
        Stop::BudgetExhausted,
        Stop::Yielded,
        Stop::Interrupted,
        Stop::Trap,
        Stop::Fault(MemFault::new(GuestAddr::new(0x1000), MemFaultKind::Unmapped)),
        Stop::Exited(CODE),
    ];
    for stop in stops {
        for kill in [false, true] {
            for all in [false, true] {
                let mut k = kernel();
                let (t, mut contexts) = one_thread_with_context(&mut k, 1);
                let permit = ok!(k, k.grant_thread(W0, t));
                let lent = permit.budget();
                let run = start_run(&mut k, permit, &mut contexts).unwrap();
                if kill {
                    ok!(k, k.terminate_thread(t, CODE));
                }
                let consumed = if all { lent } else { Budget::new(0) };
                let outcome = finish_run(&mut k, run, Stopped::new(stop, consumed), &mut contexts);
                let shown = format!("{stop:?} kill={kill} all={all}");
                let ended = drain(&mut k).iter().any(|effect| matches!(effect, Effect::ThreadExited { thread, .. } if *thread == t));
                match &outcome {
                    Ok(ran) => assert_eq!(matches!(ran.fate(), ThreadFate::Exited(_)), ended, "{shown}"),
                    Err(NotFinished::Failed(_)) => {}
                    Err(NotFinished::Rejected { .. }) => panic!("{shown}: この Kernel が貸した実行権を拒んだ"),
                }
                assert_eq!(contexts.remove(t).is_ok(), !ended, "{shown}: {:?}", outcome.map(|ran| ran.fate()).map_err(|refused| refused.error()));
                assert_eq!(k.running_count(), 0, "{shown}");
                k.audit().unwrap();
            }
        }
    }
}

/// 書き込みの途中で失敗する内容の置き場。`left` バイト書いたところで失敗する。
struct Flaky {
    bytes: Bytes,
    left: usize,
}

impl Contents for Flaky {
    fn read(&self, backing: BackingId, offset: BackingOffset, out: &mut [u8]) -> Result<(), HostError> {
        self.bytes.read(backing, offset, out)
    }

    fn write(&mut self, backing: BackingId, offset: BackingOffset, data: &[u8]) -> Result<(), HostError> {
        let done = data.len().min(self.left);
        self.left = self.left.saturating_sub(done);
        self.bytes.write(backing, offset, &data[..done])?;
        if done < data.len() { Err(HostError::new(9)) } else { Ok(()) }
    }
}

#[test]
fn a_backing_counts_the_mappings_that_may_run_it() {
    // 自前レビュー 538391c P3: 実体ごとに、実行できる権限で見せているマッピングの数を持つ。0 の実体への
    // 監視つきの書き込みは、全てのプロセスのマッピングを見ない。数は分割・まとめ・権限の変更・外す・終了で合う。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, 4 * PAGE));
    ok!(k, k.retain_backing(q, b));
    let executable = |k: &Kernel| k.backings.get(b).unwrap().executable;
    ok!(k, k.map(p, range(0x1000, 4 * PAGE), backed(b, 0), Prot::READ_WRITE));
    assert_eq!(executable(&k), 0);
    // 真ん中の 2 頁だけを実行できるようにすると、三つに分かれ、実行できるのは一つ。
    ok!(k, k.protect(p, range(0x2000, 2 * PAGE), Prot::READ_EXECUTE));
    assert_eq!((k.backings.get(b).unwrap().maps, executable(&k)), (3, 1));
    k.audit().unwrap();
    // 実行できる範囲の真ん中を外すと、実行できるマッピングが二つになる。
    ok!(k, k.unmap(p, range(0x2000, PAGE)));
    assert_eq!(executable(&k), 1);
    ok!(k, k.map(p, range(0x2000, PAGE), backed(b, PAGE), Prot::READ_EXECUTE));
    assert_eq!(executable(&k), 2);
    // 権限を戻すと、続いている項目は一つにまとまり、実行できるものは無くなる。
    ok!(k, k.protect(p, range(0x1000, 4 * PAGE), Prot::READ_WRITE));
    assert_eq!((k.backings.get(b).unwrap().maps, executable(&k)), (1, 0));
    k.audit().unwrap();
    // 実行できる写しが無い実体は、見せ方を一つも渡さない。
    let mut seen = 0;
    assert_eq!(k.executable_views(b, BackingOffset::new(0), 4 * PAGE, |_, _| seen += 1), Ok(()));
    assert_eq!(seen, 0);
    // 別のプロセスが実行できる権限で見せ、そのプロセスが終わると数は戻る。
    ok!(k, k.map(q, range(0x8000, PAGE), backed(b, 0), Prot::READ_EXECUTE));
    assert_eq!(executable(&k), 1);
    assert_eq!(k.executable_views(b, BackingOffset::new(0), 4 * PAGE, |_, _| seen += 1), Ok(()));
    assert_eq!(seen, 1);
    // 見張りを付けても実行の許可は残り、見張りが外れれば同じ中身を実行できるので、数も見せ方も変わらない。
    ok!(k, k.protect(q, range(0x8000, PAGE), Prot::READ_EXECUTE.guarded()));
    assert_eq!(executable(&k), 1);
    assert_eq!(k.executable_views(b, BackingOffset::new(0), 4 * PAGE, |_, _| seen += 1), Ok(()));
    assert_eq!(seen, 2);
    k.audit().unwrap();
    ok!(k, k.exit_process(q, ExitCode::new(0)));
    let _ = drain(&mut k);
    assert_eq!(executable(&k), 0);
    k.audit().unwrap();
}

#[test]
fn a_write_through_another_view_drops_the_code_of_every_executable_view() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, 2 * PAGE));
    ok!(k, k.retain_backing(q, b));
    let mut bytes = Bytes::default();
    bytes.0.insert(b, vec![0; 2 * SIZE]);
    let exec = Prot::READ_EXECUTE;
    // 同じ実体を、p では書ける範囲 (0x1000) と実行できる範囲 (0x8000)、q では 2 ページ目だけを実行できる範囲に見せる。
    ok!(k, k.map(p, range(0x1000, 2 * PAGE), backed(b, 0), Prot::READ_WRITE));
    ok!(k, k.map(p, range(0x8000, 2 * PAGE), backed(b, 0), exec));
    ok!(k, k.map(q, range(0x4000, PAGE), backed(b, PAGE), exec));
    let mut code = Seen::default();
    // 書ける側から書く。書いた範囲に実行の権限は無いが、同じ内容を見せている実行できる範囲のコードを捨てる。
    assert_eq!(guest_write_watched(&k, &mut bytes, &mut code, p, GuestAddr::new(0x1010), b"code"), Ok(()));
    assert_eq!(code.dropped, vec![(p, range(0x8010, 4))]);
    // ページをまたぐ書き込みは、別のプロセスの見せ方にも届く。それぞれ、見せている部分だけを捨てる。
    code.dropped.clear();
    assert_eq!(guest_write_watched(&k, &mut bytes, &mut code, p, GuestAddr::new(0x1ffe), b"over"), Ok(()));
    assert_eq!(code.dropped, vec![(p, range(0x8ffe, 4)), (q, range(0x4000, 2))]);
    // 見せ方の先頭の一バイトだけに届く書き込みも、その一バイトを捨てる。
    code.dropped.clear();
    assert_eq!(guest_write_watched(&k, &mut bytes, &mut code, p, GuestAddr::new(0x2000), b"x"), Ok(()));
    assert_eq!(code.dropped, vec![(p, range(0x9000, 1)), (q, range(0x4000, 1))]);
    // 実行できる見せ方があっても、長さ 0 の範囲には渡すものが無い。
    let mut empty = 0;
    assert_eq!(k.executable_views(b, BackingOffset::new(0), 0, |_, _| empty += 1), Ok(()));
    assert_eq!(empty, 0);
    // 実行できる見せ方が無くなれば、捨てるものも無い。
    ok!(k, k.unmap(p, range(0x8000, 2 * PAGE)));
    ok!(k, k.unmap(q, range(0x4000, PAGE)));
    // 実行できる写しの数が 0 になり、見せ方を探さずに返る (自前レビュー 538391c P3)。
    assert_eq!(k.backings.get(b).unwrap().executable, 0);
    code.dropped.clear();
    assert_eq!(guest_write_watched(&k, &mut bytes, &mut code, p, GuestAddr::new(0x1ffe), b"over"), Ok(()));
    assert_eq!(code.dropped, vec![]);
    // 見せ方を数える操作は、長さ 0 と古い実体でも状態を変えずに答える。
    let mut none = 0;
    assert_eq!(k.executable_views(b, BackingOffset::new(0), 0, |_, _| none += 1), Ok(()));
    assert_eq!(k.executable_views(b, BackingOffset::new(u64::MAX), 2, |_, _| none += 1), Ok(()));
    ok!(k, k.unmap(p, range(0x1000, 2 * PAGE)));
    ok!(k, k.release_backing(p, b));
    ok!(k, k.release_backing(q, b));
    assert_eq!(k.executable_views(b, BackingOffset::new(0), 1, |_, _| none += 1), Err(Error::Stale(Tag::Backing)));
    assert_eq!(none, 0);
}

#[test]
fn a_write_that_fails_partway_still_drops_the_code_it_may_have_changed() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, 2 * PAGE));
    let c = ok!(k, k.create_backing(p, PAGE));
    let mut flaky = Flaky { bytes: Bytes::default(), left: 3 };
    flaky.bytes.0.insert(b, vec![0; 2 * SIZE]);
    flaky.bytes.0.insert(c, vec![0; SIZE]);
    let rwx = Prot::READ_WRITE_EXECUTE;
    ok!(k, k.map(p, range(0x1000, PAGE), backed(b, 0), rwx));
    ok!(k, k.map(p, range(0x2000, PAGE), backed(c, 0), rwx));
    let mut code = Seen::default();
    // 3 バイト書いたところで backend が失敗する。内容は変わっているので、範囲の全体のコードを捨ててから失敗を返す。
    let failed = guest_write_watched(&k, &mut flaky, &mut code, p, GuestAddr::new(0x1ffc), b"12345678");
    assert_eq!(failed, Err(AccessError::Host(HostError::new(9))));
    assert_eq!(&flaky.bytes.0[&b][SIZE - 4..SIZE], b"123\0");
    assert_eq!(code.dropped, vec![(p, range(0x1ffc, 4)), (p, range(0x2000, 4))]);
    // 書く前に分かる失敗 (書けない範囲) は、何も書かず、何も捨てない。
    code.dropped.clear();
    flaky.left = usize::MAX;
    let fault = guest_write_watched(&k, &mut flaky, &mut code, p, GuestAddr::new(0x2ffe), b"over");
    assert!(matches!(fault, Err(AccessError::Fault(_))));
    assert_eq!((code.dropped.len(), &flaky.bytes.0[&c][SIZE - 2..]), (0, &[0u8, 0][..]));
}

#[test]
fn a_permit_of_another_kernel_never_runs_and_comes_back_whole() {
    // 同じ形の Kernel を二つ作る。スロットも世代も同じなので、実行インスタンスだけが違う。
    let setup = |instance: u64| {
        let mut k = Kernel::new(InstanceId::new(instance), Limits::DEFAULT.with_workers(2)).unwrap().0;
        let (p, _) = process(&mut k);
        let (t, _) = thread(&mut k, p);
        (k, t)
    };
    let (mut ours, _) = setup(1);
    let (mut theirs, t) = setup(2);
    let mut contexts = Contexts::new(&theirs);
    contexts.insert(&theirs, t, 5).unwrap();
    let mut executor = Counter { stops: vec![Stop::Yielded], runs: Vec::new() };
    let permit = ok!(theirs, theirs.grant(W0)).unwrap();
    assert_eq!(ours.lent(&permit), Err(Error::Foreign));
    assert_eq!(theirs.lent(&permit), Ok(()));
    // 別の Kernel へ渡すと、実行器は一度も動かず、実行権がそのまま返ってくる。
    let before = ours.snapshot().unwrap();
    let Err(NotRun::NotStarted(NotStarted::Rejected { permit, error: Error::Foreign })) = run_permit(&mut ours, permit, &mut executor, &mut contexts) else {
        panic!("別の Kernel の実行権を受け取った");
    };
    assert_eq!((executor.runs.len(), theirs.running_count(), ours == before), (0, 1, true));
    // 実行の後半を別の Kernel へ渡しても、始めた実行 (実行権と文脈) がそのまま返ってくる。
    let mut run = start_run(&mut theirs, permit, &mut contexts).unwrap();
    *run.context() = 50;
    let stopped = Stopped::new(Stop::Yielded, Budget::new(1));
    let refused = finish_run(&mut ours, run, stopped, &mut contexts).unwrap_err();
    assert_eq!((refused.error(), theirs.running_count(), ours == before), (Error::Foreign, 1, true));
    // 取り戻す口は、実行権と文脈を組のまま返す (レビュー K3: 実行権だけを取り出して文脈を失わない)。
    let mut run = refused.into_run().unwrap();
    assert_eq!((*run.context(), run.permit().thread()), (50, t));
    let ran = ok!(theirs, finish_run(&mut theirs, run, stopped, &mut contexts));
    assert_eq!((ran.stopped().consumed(), theirs.limits().workers()), (Budget::new(1), 2));
    assert_eq!((ran.fate(), theirs.running_count()), (ThreadFate::Ready, 0));
    // 戻した文脈で、次の実行を続けられる。
    let ran = ok!(theirs, run_once(&mut theirs, W0, &mut executor, &mut contexts)).unwrap();
    assert_eq!((ran.thread(), executor.runs.last().map(|run| run.2)), (t, Some(51)));
    assert_eq!(contexts.remove(t), Ok(Some(51)));
    contexts.insert(&theirs, t, 5).unwrap();
    // 始める前の拒否は、実行権を返す。文脈は取り出していない。
    let permit = ok!(theirs, theirs.grant(W0)).unwrap();
    let refused = start_run(&mut ours, permit, &mut contexts).unwrap_err();
    assert_eq!(refused.error(), Error::Foreign);
    let permit = refused.into_permit().unwrap();
    assert_eq!(ok!(theirs, theirs.relinquish(permit, Stop::Yielded, Budget::new(0))), ThreadFate::Ready);
    assert_eq!(NotStarted::Failed(Error::Foreign).into_permit(), None);
    assert!(NotFinished::<u8>::Failed(Error::Foreign).into_run().is_none());
    // 実行の途中で文脈の記録を取り除かれたら、文脈は戻せない。実行権は返り、スレッドはサービス中になる。
    let mut fresh: Contexts<u8> = Contexts::new(&theirs);
    fresh.insert(&theirs, t, 6).unwrap();
    let permit = ok!(theirs, theirs.grant(W0)).unwrap();
    let run = start_run(&mut theirs, permit, &mut fresh).unwrap();
    assert_eq!(fresh.remove(t), Ok(None));
    let lost = finish_run(&mut theirs, run, stopped, &mut fresh).unwrap_err();
    assert_eq!((lost.error(), theirs.running_count()), (Error::Refused(Refusal::NoContext), 0));
    assert!(lost.into_run().is_none());
}

/// 二つの実行を同時に始めても、それぞれの実行権と文脈は組のまま動く (レビュー K4)。組を作れるのは
/// start_run だけなので、別の実行の文脈で終えることは書けない (exec.rs の compile_fail 試験)。
#[test]
fn two_started_runs_finish_with_their_own_contexts() {
    let mut k = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(2)).unwrap().0;
    let (p, _) = process(&mut k);
    let (a, _) = thread(&mut k, p);
    let (b, _) = thread(&mut k, p);
    let mut contexts = Contexts::new(&k);
    contexts.insert(&k, a, 10u32).unwrap();
    contexts.insert(&k, b, 20u32).unwrap();
    let first = ok!(k, k.grant(W0)).unwrap();
    let second = ok!(k, k.grant(W1)).unwrap();
    let mut runs = [start_run(&mut k, first, &mut contexts).unwrap(), start_run(&mut k, second, &mut contexts).unwrap()];
    for run in &mut runs {
        let (permit, context) = run.parts();
        assert_eq!(*context, if permit.thread() == a { 10 } else { 20 });
        *context = context.saturating_add(1);
    }
    let stopped = Stopped::new(Stop::Yielded, Budget::new(1));
    // 始めた順と逆に終えてもよい。
    let [run_a, run_b] = runs;
    for run in [run_b, run_a] {
        let ran = ok!(k, finish_run(&mut k, run, stopped, &mut contexts));
        assert_eq!(ran.fate(), ThreadFate::Ready);
    }
    assert_eq!((contexts.remove(a), contexts.remove(b), k.running_count()), (Ok(Some(11)), Ok(Some(21)), 0));
}

#[test]
fn a_run_number_names_one_run_of_one_thread() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (a, _) = thread(&mut k, p);
    let (b, _) = thread(&mut k, p);
    // a の最初の実行に中断を求める。同じ worker が次に b の最初の実行をしても、求めの番号とは合わない。
    let first = ok!(k, k.grant_thread(W0, a));
    ok!(k, k.preempt_thread(a));
    let wanted = drain(&mut k);
    assert_eq!(wanted, vec![Effect::Interrupt { worker: W0, thread: a, run: first.run() }]);
    let asked = first.run();
    assert_eq!(ok!(k, k.relinquish(first, Stop::Interrupted, Budget::new(0))), ThreadFate::Ready);
    let next = ok!(k, k.grant_thread(W0, b));
    assert_ne!(next.run(), asked, "別のスレッドの実行が、前の実行と同じ番号になった");
    assert_eq!(ok!(k, k.relinquish(next, Stop::Yielded, Budget::new(0))), ThreadFate::Ready);
    // どのスレッドのどの実行も、番号が重ならない。
    let mut seen = alloc::collections::BTreeSet::from([asked]);
    for round in 0..rounds(200) {
        let worker = if round % 2 == 0 { W0 } else { W1 };
        let permit = ok!(k, k.grant(worker)).unwrap();
        assert!(seen.insert(permit.run()), "実行の番号が重なった");
        assert_eq!(ok!(k, k.relinquish(permit, Stop::Yielded, Budget::new(0))), ThreadFate::Ready);
    }
}

/// 割り当ては、プロセスが作るタイマの数、作った実体の長さ、作った通信路の容量も縛る。どれも状態全体の
/// 上限より先に効き、他のプロセスには効かない。実体と通信路は、回収されるまで作ったプロセスに数える
/// (保持を手放しても、他のプロセスへ渡しても、マッピングが残る間も数える)。
#[test]
fn a_quota_bounds_the_timers_and_bytes_a_process_creates() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let quota = Quota::UNLIMITED.with_timers(2).with_backing_bytes(3 * PAGE).with_channel_bytes(8);
    ok!(k, k.set_quota(p, quota));
    // タイマ。外せば、また作れる。
    let target = event(&mut k, p);
    let first = ok!(k, k.create_timer(p, target));
    let _second = ok!(k, k.create_timer(p, target));
    let before = k.snapshot().unwrap();
    assert_eq!(k.create_timer(p, target), Err(Error::Exhausted(Resource::Timers)));
    assert_eq!(k, before);
    ok!(k, k.drop_timer(first));
    let _third = ok!(k, k.create_timer(p, target));
    let elsewhere = event(&mut k, q);
    for _ in 0..3 {
        let _ = ok!(k, k.create_timer(q, elsewhere));
    }
    // 作った実体の長さ。
    let big = ok!(k, k.create_backing(p, 2 * PAGE));
    let before = k.snapshot().unwrap();
    assert_eq!(k.create_backing(p, 2 * PAGE), Err(Error::Exhausted(Resource::BackingBytes)));
    assert_eq!(k, before);
    let small = ok!(k, k.create_backing(p, PAGE));
    assert_eq!(k.create_backing(p, 1), Err(Error::Exhausted(Resource::BackingBytes)));
    // 保持を他へ渡して手放しても、マッピングが残っていても、回収されるまでは作ったプロセスに数える。
    ok!(k, k.retain_backing(q, small));
    ok!(k, k.release_backing(p, small));
    ok!(k, k.map(p, range(0x10000, 2 * PAGE), backed(big, 0), Prot::READ));
    ok!(k, k.release_backing(p, big));
    assert_eq!(k.create_backing(p, 1), Err(Error::Exhausted(Resource::BackingBytes)));
    ok!(k, k.unmap(p, range(0x10000, 2 * PAGE)));
    assert!(drain(&mut k).contains(&Effect::BackingReclaimed { backing: big }));
    let again = ok!(k, k.create_backing(p, 2 * PAGE));
    ok!(k, k.release_backing(q, small));
    let _last = ok!(k, k.create_backing(p, PAGE - 1));
    assert_eq!(k.create_backing(p, 2), Err(Error::Exhausted(Resource::BackingBytes)));
    // 他のプロセスには効かない。
    let _wide = ok!(k, k.create_backing(q, 8 * PAGE));
    // 作った通信路の容量。両端を閉じて回収されれば、また作れる。
    let pipe = ok!(k, k.create_channel(p, ChannelSpec::stream(8)));
    let before = k.snapshot().unwrap();
    assert_eq!(k.create_channel(p, ChannelSpec::stream(1)).map(|_| ()), Err(Error::Exhausted(Resource::ChannelBytes)));
    assert_eq!(k, before);
    let _theirs = ok!(k, k.create_channel(q, ChannelSpec::stream(64)));
    ok!(k, k.release_channel(p, pipe.channel(), End::Send));
    ok!(k, k.release_channel(p, pipe.channel(), End::Receive));
    let _next = ok!(k, k.create_channel(p, ChannelSpec::stream(8)));
    // 割り当てを使用量より下げても取り上げず、増やす操作だけを拒む。
    ok!(k, k.set_quota(p, quota.with_backing_bytes(PAGE)));
    assert_eq!(k.create_backing(p, 1), Err(Error::Exhausted(Resource::BackingBytes)));
    ok!(k, k.release_backing(p, again));
    // 残りは PAGE - 1 バイト。割り当てまで 1 バイトだけ空く。
    assert_eq!(k.create_backing(p, 2), Err(Error::Exhausted(Resource::BackingBytes)));
    let _fits = ok!(k, k.create_backing(p, 1));
    k.audit().unwrap();
}

#[test]
fn a_quota_bounds_one_process_and_leaves_the_others_alone() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    assert_eq!(k.quota(p), Ok(Quota::UNLIMITED));
    let quota = Quota::UNLIMITED.with_threads(2).with_ios(1).with_holdings(2).with_mappings(2).with_mapped_bytes(2 * PAGE);
    assert_eq!(ok!(k, k.set_quota(p, quota)), Quota::UNLIMITED);
    assert_eq!(Quota::UNLIMITED.with_named("nothing", 1), None);
    // スレッド。
    let (first, _) = thread(&mut k, p);
    let (_second, _) = thread(&mut k, p);
    let before = k.snapshot().unwrap();
    assert_eq!(k.create_thread(p, Start::Ready), Err(Error::Exhausted(Resource::ProcessThreads)));
    assert_eq!(k, before);
    // I/O 要求。回収すれば、また作れる。
    let io = ok!(k, k.prepare_io(p, IoLinks::NONE));
    let before_io = k.snapshot().unwrap();
    assert_eq!(k.prepare_io(p, IoLinks::NONE), Err(Error::Exhausted(Resource::ProcessIos)));
    assert_eq!(k, before_io);
    assert_eq!(ok!(k, k.cancel_io(io)), CancelReply::Withdrawn);
    ok!(k, k.release_io(io));
    let again = ok!(k, k.prepare_io(p, IoLinks::NONE));
    assert_eq!(ok!(k, k.cancel_io(again)), CancelReply::Withdrawn);
    ok!(k, k.release_io(again));
    // 参照できる資源の種類数。待機可能な資源、実体、通信路の端のそれぞれに効く。
    let b = ok!(k, k.create_backing(p, 4 * PAGE));
    let _c = ok!(k, k.create_backing(p, PAGE));
    assert_eq!(k.create_backing(p, PAGE), Err(Error::Exhausted(Resource::Holdings)));
    let spec = SignalSpec::new(SignalMode::Keep, 1);
    let _o = ok!(k, k.create_object(p, spec));
    let _o = ok!(k, k.create_object(p, spec));
    assert_eq!(k.create_object(p, spec), Err(Error::Exhausted(Resource::Holdings)));
    let _pipe = ok!(k, k.create_channel(p, ChannelSpec::stream(4)));
    let _pipe = ok!(k, k.create_channel(p, ChannelSpec::stream(4)));
    assert_eq!(k.create_channel(p, ChannelSpec::stream(4)), Err(Error::Exhausted(Resource::Holdings)));
    // 実体つきで対応づけているバイト数。予約だけのマッピングは数えない。
    ok!(k, k.map(p, range(0x1000, PAGE), backed(b, 0), Prot::READ));
    assert_eq!(k.mapped_bytes(p), Ok(PAGE));
    let before_map = k.snapshot().unwrap();
    assert_eq!(k.map(p, range(0x4000, 2 * PAGE), backed(b, 0), Prot::READ), Err(Error::Exhausted(Resource::MappedBytes)));
    assert_eq!(k, before_map);
    ok!(k, k.map(p, range(0x4000, PAGE), backed(b, PAGE), Prot::READ));
    assert_eq!(k.mapped_bytes(p), Ok(2 * PAGE));
    // マッピング数。数えるのは項目で、既に二つある。
    assert_eq!(k.map(p, range(0x8000, PAGE), MapSource::Reserved, Prot::NONE), Err(Error::Exhausted(Resource::Mappings)));
    // 範囲の途中を外すと項目が増えるので、それも拒否する。端から外すのは増えない。
    ok!(k, k.unmap(p, range(0x4000, PAGE)));
    ok!(k, k.map(p, range(0x4000, 4 * PAGE), MapSource::Reserved, Prot::NONE));
    assert_eq!(k.unmap(p, range(0x5000, PAGE)), Err(Error::Exhausted(Resource::Mappings)));
    assert_eq!(k.mapped_bytes(p), Ok(PAGE));
    // 割り当てを使用量より小さくしても、既にあるものは取り上げない。増やす操作だけを拒否する。
    assert_eq!(ok!(k, k.set_quota(p, quota.with_threads(1).with_mapped_bytes(0))), quota);
    assert_eq!((k.thread_count(p), k.mapped_bytes(p)), (Ok(2), Ok(PAGE)));
    assert_eq!(k.create_thread(p, Start::Ready), Err(Error::Exhausted(Resource::ProcessThreads)));
    ok!(k, k.terminate_thread(first, ExitCode::new(0)));
    assert_eq!(k.create_thread(p, Start::Ready), Err(Error::Exhausted(Resource::ProcessThreads)));
    // 割り当ては他のプロセスに効かない。全体の上限は、割り当てを大きくしても超えられない。
    for _ in 0..3 {
        let _ = thread(&mut k, q);
        let _ = ok!(k, k.create_object(q, spec));
    }
    let mut small = kernel_with(Limits::DEFAULT.with_holdings(1));
    let (only, _) = process(&mut small);
    ok!(small, small.set_quota(only, Quota::UNLIMITED.with_holdings(9)));
    let _ = ok!(small, small.create_object(only, spec));
    assert_eq!(small.create_object(only, spec), Err(Error::Exhausted(Resource::Holdings)));
    // 写しから復元した状態も、同じ割り当てを持つ。
    let copy = k.snapshot().unwrap().restore(InstanceId::new(2)).unwrap().0;
    assert_eq!(copy.quota(p), Ok(quota.with_threads(1).with_mapped_bytes(0)));
}

/// 実体ごとのバイト列を持つ、試験用の内容の置き場。確保していない実体と範囲の外は失敗にする。
/// ページの大きさ (添字の型)。
const SIZE: usize = 0x1000;

#[derive(Default)]
struct Bytes(alloc::collections::BTreeMap<BackingId, Vec<u8>>);

impl Bytes {
    fn part(&self, backing: BackingId, offset: BackingOffset, len: usize) -> Option<core::ops::Range<usize>> {
        let start = usize::try_from(offset.get()).ok()?;
        let end = start.checked_add(len)?;
        (end <= self.0.get(&backing)?.len()).then_some(start..end)
    }
}

impl Contents for Bytes {
    fn read(&self, backing: BackingId, offset: BackingOffset, out: &mut [u8]) -> Result<(), HostError> {
        let part = self.part(backing, offset, out.len()).ok_or(HostError::new(1))?;
        out.copy_from_slice(&self.0[&backing][part]);
        Ok(())
    }

    fn write(&mut self, backing: BackingId, offset: BackingOffset, data: &[u8]) -> Result<(), HostError> {
        let part = self.part(backing, offset, data.len()).ok_or(HostError::new(2))?;
        self.0.get_mut(&backing).ok_or(HostError::new(2))?[part].copy_from_slice(data);
        Ok(())
    }
}

/// 知らされた変更と、捨てるよう言われたコードの範囲を覚える。
#[derive(Default)]
struct Seen {
    changes: Vec<(ProcessId, MapGen, MapChange)>,
    dropped: Vec<(ProcessId, GuestRange)>,
    gone: Vec<ProcessId>,
}

impl SpaceObserver for Seen {
    fn changed(&mut self, process: ProcessId, generation: MapGen, change: MapChange) {
        self.changes.push((process, generation, change));
    }

    fn cleared(&mut self, process: ProcessId) {
        self.gone.push(process);
    }
}

impl CodeCache for Seen {
    fn invalidate(&mut self, process: ProcessId, range: GuestRange) {
        self.dropped.push((process, range));
    }

    fn forget(&mut self, process: ProcessId) {
        self.gone.push(process);
    }
}

#[test]
fn privatize_observed_copies_then_replaces_and_tells_once() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let a = ok!(k, k.create_backing(p, 2 * PAGE));
    let b = ok!(k, k.create_backing(p, PAGE));
    let n = ok!(k, k.create_backing(p, 4 * PAGE));
    let mut bytes = Bytes::default();
    bytes.0.insert(a, (0..2 * SIZE).map(|at| u8::try_from(at % 251).unwrap()).collect());
    bytes.0.insert(b, vec![0xbb; SIZE]);
    bytes.0.insert(n, vec![0; 4 * SIZE]);
    let copy = Prot::READ.copy_on_write();
    // 0x1000 は a の 2 ページ目から 1 ページ、0x2000 は b。差し替える範囲は 0x1800 から 0x2fff まで。
    ok!(k, k.map(p, range(0x1000, PAGE), backed(a, PAGE), copy));
    ok!(k, k.map(p, range(0x2000, PAGE), backed(b, 0), copy));
    let mut seen = Seen::default();
    let wanted = GuestRange::spanning(GuestAddr::new(0x1000), GuestAddr::new(0x2fff)).unwrap();
    let generation = privatize_observed(&mut k, &mut bytes, &mut seen, p, wanted, n, BackingOffset::new(PAGE)).unwrap();
    k.audit().unwrap();
    // 新しい実体の位置 PAGE から先に、差し替えの前に範囲が見せていた内容がある。
    assert_eq!(&bytes.0[&n][SIZE..2 * SIZE], &bytes.0[&a][SIZE..2 * SIZE]);
    assert_eq!(&bytes.0[&n][2 * SIZE..3 * SIZE], &vec![0xbb; SIZE][..]);
    assert_eq!(&bytes.0[&n][..SIZE], &vec![0; SIZE][..]);
    assert_eq!(seen.changes, vec![(p, generation, MapChange::Privatized { range: wanted, source: backed(n, PAGE), prot: copy.copied() })]);
    // 書けるようになった範囲へのゲストの書き込みは、新しい実体へ届き、古い実体は変わらない。
    assert_eq!(guest_write(&k, &mut bytes, p, GuestAddr::new(0x1fff), b"zz"), Ok(()));
    assert_eq!((&bytes.0[&n][2 * SIZE - 1..2 * SIZE + 1], bytes.0[&b][0]), (&b"zz"[..], 0xbb));
    // 内容を写せなければ差し替えない (kernel も受け取り手も変わらない)。
    let c = ok!(k, k.create_backing(p, PAGE));
    let lost = ok!(k, k.create_backing(p, PAGE));
    ok!(k, k.map(p, range(0x5000, PAGE), backed(c, 0), copy));
    bytes.0.insert(c, vec![1; SIZE]);
    let before = k.snapshot().unwrap();
    let mut quiet = Seen::default();
    assert_eq!(privatize_observed(&mut k, &mut bytes, &mut quiet, p, range(0x5000, PAGE), lost, BackingOffset::new(0)), Err(PrivatizeError::Host(HostError::new(2))));
    assert_eq!(k, before);
    assert!(quiet.changes.is_empty());
}

#[test]
fn guest_access_crosses_mappings_and_fails_as_a_whole() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let a = ok!(k, k.create_backing(p, 2 * PAGE));
    let b = ok!(k, k.create_backing(p, PAGE));
    let mut bytes = Bytes::default();
    bytes.0.insert(a, vec![0; 2 * SIZE]);
    bytes.0.insert(b, vec![0; SIZE]);
    // 0x1000 は a の 2 ページ目、0x2000 は b、0x3000 は読むだけ、0x4000 は予約だけ。
    ok!(k, k.map(p, range(0x1000, PAGE), backed(a, PAGE), Prot::READ_WRITE));
    ok!(k, k.map(p, range(0x2000, PAGE), backed(b, 0), Prot::READ_WRITE));
    ok!(k, k.map(p, range(0x3000, PAGE), backed(a, 0), Prot::READ));
    ok!(k, k.map(p, range(0x4000, PAGE), MapSource::Reserved, Prot::NONE));
    // 境界をまたぐ書き込みは、それぞれの実体の正しい位置へ届く。
    assert_eq!(guest_write(&k, &mut bytes, p, GuestAddr::new(0x1ffe), b"wxyz"), Ok(()));
    assert_eq!((&bytes.0[&a][2 * SIZE - 2..], &bytes.0[&b][..2]), (&b"wx"[..], &b"yz"[..]));
    let mut out = [0u8; 4];
    assert_eq!(guest_read(&k, &bytes, p, GuestAddr::new(0x1ffe), &mut out), Ok(()));
    assert_eq!(&out, b"wxyz");
    // 途中で書けなくなる範囲は、何も書かずに、最初に失敗したアドレスを返す。
    let denied = MemFault::new(GuestAddr::new(0x3000), MemFaultKind::Denied);
    assert_eq!(guest_write(&k, &mut bytes, p, GuestAddr::new(0x2ffe), b"1234"), Err(AccessError::Fault(denied)));
    assert_eq!(&bytes.0[&b][SIZE - 2..], &[0, 0]);
    // 読むのは 0x3000 までできて、予約だけの 0x4000 で失敗する。出力には触れない。
    let mut out = [7u8; 4];
    let reserved = MemFault::new(GuestAddr::new(0x4000), MemFaultKind::Reserved);
    assert_eq!(guest_read(&k, &bytes, p, GuestAddr::new(0x3ffe), &mut out), Err(AccessError::Fault(reserved)));
    assert_eq!(out, [7; 4]);
    // 長さ 0 は何もしない。アドレスの端を越える範囲は、マッピングが無い失敗になる。
    assert_eq!(guest_read(&k, &bytes, p, GuestAddr::new(0x9000), &mut []), Ok(()));
    let edge = MemFault::new(GuestAddr::new(u64::MAX), MemFaultKind::Unmapped);
    assert_eq!(guest_read(&k, &bytes, p, GuestAddr::new(u64::MAX), &mut out), Err(AccessError::Fault(edge)));
    // 古い ID と、内容を持たない実体は、ゲストの失敗とは別の失敗である。
    let (q, _) = process(&mut k);
    ok!(k, k.exit_process(q, ExitCode::new(0)));
    assert_eq!(guest_read(&k, &bytes, q, GuestAddr::new(0x1000), &mut out), Err(AccessError::Kernel(Error::Stale(Tag::Process))));
    // 長さ 0 でも、古い ID は成功にしない。
    assert_eq!(guest_read(&k, &bytes, q, GuestAddr::new(0x1000), &mut []), Err(AccessError::Kernel(Error::Stale(Tag::Process))));
    bytes.0.remove(&b);
    assert_eq!(guest_read(&k, &bytes, p, GuestAddr::new(0x2000), &mut out), Err(AccessError::Host(HostError::new(1))));
}

#[test]
fn every_accepted_space_change_is_told_once_and_drops_the_code_it_must() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let b = ok!(k, k.create_backing(p, 2 * PAGE));
    let mut seen = Seen::default();
    let mut code = CodeWatch::new(Seen::default());
    let exec = Prot::READ_EXECUTE;
    let both = range(0x1000, 2 * PAGE);
    let first = ok!(k, map_observed(&mut k, &mut Both::new(&mut seen, &mut code), p, both, backed(b, 0), exec));
    // 予約だけのマッピングは、求めた権限に関係なく権限なしと知らされる。
    let hole = range(0x8000, PAGE);
    let second = ok!(k, map_observed(&mut k, &mut Both::new(&mut seen, &mut code), p, hole, MapSource::Reserved, Prot::READ));
    // 拒否された変更と、何も変えない変更は知らされない。
    assert_eq!(map_observed(&mut k, &mut Both::new(&mut seen, &mut code), p, both, backed(b, 0), exec), Err(Error::Refused(Refusal::Overlap)));
    assert_eq!(ok!(k, protect_observed(&mut k, &mut Both::new(&mut seen, &mut code), p, both, exec)), first.max(second));
    assert_eq!(ok!(k, unmap_observed(&mut k, &mut Both::new(&mut seen, &mut code), p, range(0x20000, PAGE))), 0);
    let writable = Prot::READ_WRITE;
    let page = range(0x2000, PAGE);
    let third = ok!(k, protect_observed(&mut k, &mut Both::new(&mut seen, &mut code), p, page, writable));
    assert_eq!(ok!(k, unmap_observed(&mut k, &mut Both::new(&mut seen, &mut code), p, range(0x1000, PAGE))), PAGE);
    let fourth = k.map_generation(p).unwrap();
    assert_eq!(
        seen.changes,
        vec![
            (p, first, MapChange::Mapped { range: both, source: backed(b, 0), prot: exec }),
            (p, second, MapChange::Mapped { range: hole, source: MapSource::Reserved, prot: Prot::NONE }),
            (p, third, MapChange::Protected { range: page, prot: writable }),
            (p, fourth, MapChange::Unmapped { range: range(0x1000, PAGE) }),
        ]
    );
    assert!(first < second && second < third && third < fourth);
    // コードを捨てるのは、権限を変えた範囲と外した範囲。置いただけの範囲は捨てない。
    assert_eq!(code.cache().dropped, vec![(p, page), (p, range(0x1000, PAGE))]);
    // 実行できる範囲に重なる書き込みは、書いた範囲のコードを捨てさせる。実行できない範囲への書き込みは捨てない。
    let mut bytes = Bytes::default();
    bytes.0.insert(b, vec![0; 2 * SIZE]);
    let rwx = Prot::READ_WRITE_EXECUTE;
    ok!(k, k.map(p, range(0x3000, PAGE), backed(b, 0), rwx));
    code.cache().dropped.clear();
    assert_eq!(guest_write_watched(&k, &mut bytes, code.cache(), p, GuestAddr::new(0x2010), b"data"), Ok(()));
    assert_eq!(code.cache().dropped, vec![]);
    assert_eq!(guest_write_watched(&k, &mut bytes, code.cache(), p, GuestAddr::new(0x2ffe), b"code"), Ok(()));
    // 捨てるのは、実行できる権限で見せている部分だけ (0x3000 からの 2 バイト)。
    assert_eq!(code.cache().dropped, vec![(p, range(0x3000, 2))]);
    // 書けなかった書き込みは、何も捨てない。
    let fault = guest_write_watched(&k, &mut bytes, code.cache(), p, GuestAddr::new(0x3ffe), b"over");
    assert!(matches!(fault, Err(AccessError::Fault(_))));
    assert_eq!(code.cache().dropped.len(), 1);
    // プロセスのアドレス空間が無くなったことは、ホストが両方へ伝える。
    Both::new(&mut seen, &mut code).cleared(p);
    assert_eq!((seen.gone, &code.cache().gone), (vec![p], &vec![p]));
}

/// 資源を名指す操作 (待機、数の変更、タイマと I/O の通知先・対象、マッピング、運ぶ) は、名指した
/// プロセスが保持しているときだけ受け付ける。保持していなければ `Refused(NotHeld)` で、何も変えない。
/// 保持を一つ得れば同じ操作が通り、保持の数は `object_holds`/`backing_holds` で読める。
#[test]
fn only_a_holder_may_name_a_resource() {
    let not_held = Error::Refused(Refusal::NotHeld);
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let (waiter, _) = thread(&mut k, q);
    assert_eq!(trap(&mut k, W0), waiter);
    let object = event(&mut k, p);
    let backing = ok!(k, k.create_backing(p, PAGE));
    let channel = ok!(k, k.create_channel(q, ChannelSpec::messages(4).each_up_to(16))).channel();
    assert_eq!(k.object_holds(p, object), Ok(1));
    assert_eq!(k.object_holds(q, object), Ok(0));
    assert_eq!(k.backing_holds(p, backing), Ok(1));
    assert_eq!(k.backing_holds(q, backing), Ok(0));
    let before = k.census();

    let waited = k.wait(waiter, &[object], WaitMode::Any, Deadline::Never, Interruptible::No);
    assert_eq!(waited.err(), Some(not_held), "保持していない資源を待てた");
    assert_eq!(k.signal(q, object, SignalOp::Set(1)).err(), Some(not_held), "保持していない資源の数を変えられた");
    assert_eq!(k.create_timer(q, object).err(), Some(not_held), "保持していない資源をタイマの通知先にできた");
    assert_eq!(k.prepare_io(q, IoLinks::NONE.with_notify(object)).err(), Some(not_held), "保持していない資源を I/O の通知先にできた");
    assert_eq!(k.prepare_io(q, IoLinks::NONE.with_target(object)).err(), Some(not_held), "保持していない資源を I/O の対象にできた");
    let mapped = k.map(q, range(0x1000, PAGE), backed(backing, 0), Prot::READ);
    assert_eq!(mapped.err(), Some(not_held), "保持していない実体をマッピングできた");
    let parcel = k.send(q, channel, b"x", Some(Parcel::Object(object)));
    assert_eq!(parcel.err(), Some(not_held), "保持していない資源を運べた");
    let parcel = k.send(q, channel, b"x", Some(Parcel::Backing(backing)));
    assert_eq!(parcel.err(), Some(not_held), "保持していない実体を運べた");
    // 拒んだ操作は何も変えない。
    assert_eq!(k.census(), before);
    assert_eq!(k.observe().signal_count(object), Ok(0));
    assert_eq!(k.mapping_at(q, GuestAddr::new(0x1000)), Ok(None));
    assert!(k.audit().is_ok());

    // 保持を得れば、同じ操作が通る。
    ok!(k, k.retain_object(q, object));
    ok!(k, k.retain_backing(q, backing));
    assert_eq!(k.object_holds(q, object), Ok(1));
    assert_eq!(k.backing_holds(q, backing), Ok(1));
    assert_eq!(ok!(k, k.signal(q, object, SignalOp::Set(1))), 0);
    let waited = k.wait(waiter, &[object], WaitMode::Any, Deadline::Never, Interruptible::No);
    assert_eq!(ok!(k, waited), WaitStart::Done(WaitOutcome::Signaled { index: 0 }));
    ok!(k, k.create_timer(q, object));
    ok!(k, k.prepare_io(q, IoLinks::NONE.with_notify(object)));
    ok!(k, k.map(q, range(0x1000, PAGE), backed(backing, 0), Prot::READ));
    assert_eq!(ok!(k, k.send(q, channel, b"x", Some(Parcel::Object(object)))), Sent::Accepted(1));
    assert!(k.audit().is_ok());
}

/// 自前レビュー e1d5472 §S2: 読むだけの口 (`signal_count`、`channel_queued`、`next_message_len`、`backing_len`) は、
/// ID を知っていれば誰の資源でも読めた。名指す操作と同じく、名指したプロセスが保持しているときだけ答え、
/// 保持していなければ `Refused(NotHeld)`。古い ID は保持より先に `Stale` で答える。保持を確かめない読み出しは
/// `Kernel::observe` (機能 `observe`、試験だけが使う) だけにある。
#[test]
fn reading_a_resource_needs_a_hold_like_naming_it() {
    let not_held = Some(Error::Refused(Refusal::NotHeld));
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (q, _) = process(&mut k);
    let object = event(&mut k, p);
    ok!(k, k.signal(p, object, SignalOp::Set(1)));
    let backing = ok!(k, k.create_backing(p, PAGE));
    let channel = ok!(k, k.create_channel(p, ChannelSpec::messages(4).each_up_to(16))).channel();
    assert_eq!(ok!(k, k.send(p, channel, b"abc", None)), Sent::Accepted(3));
    // 保持しているプロセスには答える。保持を確かめない読み出しと同じ値。
    assert_eq!((k.signal_count(p, object), k.observe().signal_count(object)), (Ok(1), Ok(1)));
    assert_eq!((k.backing_len(p, backing), k.observe().backing_len(backing)), (Ok(PAGE), Ok(PAGE)));
    assert_eq!((k.channel_queued(p, channel), k.observe().channel_queued(channel)), (Ok(3), Ok(3)));
    assert_eq!((k.next_message_len(p, channel), k.observe().next_message_len(channel)), (Ok(Some(3)), Ok(Some(3))));
    // 保持していないプロセスには答えない。
    let before = k.census();
    assert_eq!(k.signal_count(q, object).err(), not_held);
    assert_eq!(k.backing_len(q, backing).err(), not_held);
    assert_eq!(k.channel_queued(q, channel).err(), not_held);
    assert_eq!(k.next_message_len(q, channel).err(), not_held);
    assert_eq!(k.census(), before);
    // 送る端だけなら量は読めるが、次の長さ (受ける側の問い) は読めない。受ける端を得れば読める。
    ok!(k, k.retain_channel(q, channel, End::Send));
    assert_eq!((k.channel_queued(q, channel), k.next_message_len(q, channel).err()), (Ok(3), not_held));
    ok!(k, k.retain_channel(q, channel, End::Receive));
    ok!(k, k.release_channel(q, channel, End::Send));
    assert_eq!((k.channel_queued(q, channel), k.next_message_len(q, channel)), (Ok(3), Ok(Some(3))));
    // 保持を得れば答え、手放せばまた答えない。
    ok!(k, k.retain_object(q, object));
    ok!(k, k.retain_backing(q, backing));
    assert_eq!((k.signal_count(q, object), k.backing_len(q, backing)), (Ok(1), Ok(PAGE)));
    ok!(k, k.release_object(q, object));
    ok!(k, k.release_backing(q, backing));
    assert_eq!((k.signal_count(q, object).err(), k.backing_len(q, backing).err()), (not_held, not_held));
    // 古い ID は保持より先に分かる。終了したプロセス (スレッドが無く、もう表に無い) も古い ID と答える。
    let gone = ok!(k, k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)));
    ok!(k, k.release_object(p, gone));
    assert_eq!(k.signal_count(p, gone), Err(Error::Stale(Tag::Object)));
    assert_eq!(k.observe().signal_count(gone), Err(Error::Stale(Tag::Object)));
    ok!(k, k.exit_process(q, ExitCode::new(0)));
    assert_eq!(k.signal_count(q, object), Err(Error::Stale(Tag::Process)));
    assert!(k.audit().is_ok());
}

/// 自前レビュー e1d5472 §P2: 成立しない「すべて」の待機は、通知のたびに全ての対象を見直していた (64 個を待つ 255 本で
/// 通知一回 27 µs)。待機ごとに数が 0 の対象の数を持ち、対象の数が 0 と 0 でないの間を移るたびに直す。資源ごとに
/// 「すべて」の待機の数も持ち、0 なら移っても待機列をたどらない。数が 0 の対象の数が 0 になったときだけ成立する。
#[test]
fn a_waiter_for_all_counts_its_unset_targets() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let (u, _) = thread(&mut k, p);
    let targets: Vec<ObjectId> = (0..4).map(|_| semaphore(&mut k, p, 0, 2)).collect();
    ok!(k, k.signal(p, targets[2], SignalOp::Set(1)));
    assert_eq!(trap(&mut k, W0), t);
    assert_eq!(trap(&mut k, W0), u);
    let started = k.wait(t, &targets, WaitMode::All, Deadline::Never, Interruptible::No);
    assert_eq!(ok!(k, started), WaitStart::Blocked);
    let all_waiters = |k: &Kernel| targets.iter().map(|object| k.objects.get(*object).unwrap().all_waiters).collect::<Vec<_>>();
    assert_eq!((wait_mut(&mut k, t).unset, all_waiters(&k)), (3, vec![1; 4]));
    // 「どれか一つ」の待機は数えない。
    let started = k.wait(u, &targets[..1], WaitMode::Any, Deadline::Never, Interruptible::No);
    assert_eq!(ok!(k, started), WaitStart::Blocked);
    assert_eq!(all_waiters(&k), vec![1; 4]);
    // 0 でない数を増やしても変わらない。0 から移れば一つ減り、0 へ戻れば一つ増える。
    ok!(k, k.signal(p, targets[2], SignalOp::Add(1)));
    assert_eq!(wait_mut(&mut k, t).unset, 3);
    ok!(k, k.signal(p, targets[1], SignalOp::Set(1)));
    assert_eq!(wait_mut(&mut k, t).unset, 2);
    ok!(k, k.signal(p, targets[1], SignalOp::Set(0)));
    assert_eq!(wait_mut(&mut k, t).unset, 3);
    // 先頭の対象の通知では、先に並んだ「どれか一つ」の u が消費して 0 に戻す。t は数え直して 3 のまま。
    ok!(k, k.signal(p, targets[0], SignalOp::Set(1)));
    assert_eq!(drain(&mut k), vec![Effect::WaitDone { thread: u, outcome: WaitOutcome::Signaled { index: 0 } }]);
    assert_eq!(wait_mut(&mut k, t).unset, 3);
    for at in [1, 3, 0] {
        ok!(k, k.signal(p, targets[at], SignalOp::Set(1)));
    }
    assert_eq!(drain(&mut k), vec![Effect::WaitDone { thread: t, outcome: WaitOutcome::AllSignaled }]);
    // 消費して 0 に戻った。数えていた資源の「すべて」の待機の数も 0 に戻る。
    let counts: Vec<u64> = targets.iter().map(|object| k.observe().signal_count(*object).unwrap()).collect();
    assert_eq!((counts, all_waiters(&k)), (vec![0, 0, 1, 0], vec![0; 4]));
}

/// 数が 0 の対象の数で見直しを省いても、待機の起こし方は全てを見直したときと同じ: 待機と数の変更の乱数の列について、
/// 起きる待機・順序・結果・数を、全てを見直す素朴なモデル (この試験の中に書く) と比べる。
#[test]
fn counted_rechecks_wake_exactly_like_full_rechecks() {
    /// 素朴なモデル: 資源ごとの数と待機列、スレッドごとの待機。
    struct Model {
        counts: Vec<u64>,
        consume: Vec<bool>,
        queues: Vec<Vec<usize>>,
        waits: Vec<Option<(Vec<usize>, WaitMode)>>,
    }
    impl Model {
        fn evaluate(&self, targets: &[usize], mode: WaitMode) -> Option<WaitOutcome> {
            let set = |at: &usize| self.counts[*at] != 0;
            match mode {
                WaitMode::Any => targets.iter().position(set).map(|index| WaitOutcome::Signaled { index: u32::try_from(index).unwrap() }),
                WaitMode::All => targets.iter().all(set).then_some(WaitOutcome::AllSignaled),
            }
        }
        fn consume(&mut self, targets: &[usize], outcome: WaitOutcome) {
            let used: Vec<usize> = match outcome {
                WaitOutcome::Signaled { index } => vec![targets[usize::try_from(index).unwrap()]],
                WaitOutcome::AllSignaled => targets.to_vec(),
                WaitOutcome::TimedOut | WaitOutcome::Interrupted => Vec::new(),
            };
            for at in used {
                if self.consume[at] {
                    self.counts[at] -= 1;
                }
            }
        }
        fn settle(&mut self, object: usize, woken: &mut Vec<(usize, WaitOutcome)>) {
            let mut read = 0;
            while read < self.queues[object].len() && self.counts[object] != 0 {
                let waiter = self.queues[object][read];
                let (targets, mode) = self.waits[waiter].clone().unwrap();
                match self.evaluate(&targets, mode) {
                    Some(outcome) => {
                        self.consume(&targets, outcome);
                        self.waits[waiter] = None;
                        for queue in &mut self.queues {
                            queue.retain(|queued| *queued != waiter);
                        }
                        woken.push((waiter, outcome));
                    }
                    None => read += 1,
                }
            }
        }
    }
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed % u64::try_from(below).unwrap()).unwrap()
    };
    // 一つの操作ごとに監査する (ok!)。Miri の下では 200 操作の一回に 7 分かかる (自前レビュー 282563c §R3-4: 40 回で
    // CI の Miri が上限を超えた)。Miri の下では 4 回の 50 操作 (約 7 分) にする。
    for _ in 0..rounds_or(40, 4) {
        let mut k = kernel();
        let (p, _) = process(&mut k);
        let objects: Vec<ObjectId> = (0..6)
            .map(|at| {
                let mode = if at % 2 == 0 { SignalMode::Keep } else { SignalMode::Consume };
                ok!(k, k.create_object(p, SignalSpec::new(mode, 2)))
            })
            .collect();
        let threads: Vec<ThreadId> = (0..10)
            .map(|_| {
                let (made, _) = thread(&mut k, p);
                assert_eq!(trap(&mut k, W0), made);
                made
            })
            .collect();
        let mut model = Model { counts: vec![0; 6], consume: (0..6).map(|at| at % 2 == 1).collect(), queues: vec![Vec::new(); 6], waits: vec![None; 10] };
        for _ in 0..rounds_or(200, 50) {
            let mut woken = Vec::new();
            let who = next(threads.len());
            if model.waits[who].is_none() && next(3) != 0 {
                let mut targets: Vec<usize> = Vec::new();
                for _ in 0..=next(4) {
                    let at = next(6);
                    if !targets.contains(&at) {
                        targets.push(at);
                    }
                }
                let mode = if next(3) == 0 { WaitMode::Any } else { WaitMode::All };
                let named: Vec<ObjectId> = targets.iter().map(|at| objects[*at]).collect();
                let started = ok!(k, k.wait(threads[who], &named, mode, Deadline::Never, Interruptible::No));
                match model.evaluate(&targets, mode) {
                    Some(outcome) => {
                        model.consume(&targets, outcome);
                        assert_eq!(started, WaitStart::Done(outcome));
                    }
                    None => {
                        assert_eq!(started, WaitStart::Blocked);
                        for at in &targets {
                            model.queues[*at].push(who);
                        }
                        model.waits[who] = Some((targets, mode));
                    }
                }
            } else {
                let (object, value) = (next(6), u64::try_from(next(3)).unwrap());
                ok!(k, k.signal(p, objects[object], SignalOp::Set(value)));
                model.counts[object] = value;
                model.settle(object, &mut woken);
            }
            let expected: Vec<Effect> = woken.iter().map(|(who, outcome)| Effect::WaitDone { thread: threads[*who], outcome: *outcome }).collect();
            assert_eq!(drain(&mut k), expected);
            let counts: Vec<u64> = objects.iter().map(|object| k.observe().signal_count(*object).unwrap()).collect();
            assert_eq!(counts, model.counts);
        }
    }
}

/// マッピングの割り当ては、変更が残すマッピングの数で判定する (分割で増え、続いた項目の結合で減る数を、確定の前に
/// 数える)。8 ページの空間に、対応づけ・外す・権限の変更の乱数の列を作り、各変更について、割り当て無しで
/// 行ったときに残る数を基準にする。割り当てをその数 (と前の数の大きい方) にすれば受け付けて同じ数を残し、
/// 増える変更は割り当てを一つ減らせば `Exhausted(Mappings)` で拒んで何も変えない (自前レビュー 282563c の
/// 週次の変異試験: 先に数える手順の誤りが、割り当ての境目でしか見えなかった)。
#[test]
fn the_mapping_quota_is_judged_by_the_count_the_change_leaves() {
    #[derive(Clone, Copy, Debug)]
    enum Op {
        Map { page: u64, pages: u64, offset: Option<u64>, prot: Prot },
        Unmap { page: u64, pages: u64 },
        Protect { page: u64, pages: u64, prot: Prot },
    }
    const PAGES: u64 = 8;
    const BASE: u64 = 0x1_0000;
    let prots = [Prot::NONE, Prot::READ, Prot::READ_WRITE];
    let build = |ops: &[Op]| {
        let mut k = kernel();
        let (p, _) = process(&mut k);
        let backing = ok!(k, k.create_backing(p, PAGES * PAGE));
        for op in ops {
            apply(&mut k, p, backing, *op).unwrap();
        }
        (k, p, backing)
    };
    fn apply(k: &mut Kernel, p: ProcessId, backing: BackingId, op: Op) -> Result<(), Error> {
        let at = |page: u64, pages: u64| range(BASE + page * PAGE, pages * PAGE);
        match op {
            Op::Map { page, pages, offset, prot } => {
                let source = match offset {
                    Some(offset) => MapSource::Backing { backing, offset: BackingOffset::new(offset * PAGE) },
                    None => MapSource::Reserved,
                };
                k.map(p, at(page, pages), source, prot).map(|_| ())
            }
            Op::Unmap { page, pages } => k.unmap(p, at(page, pages)).map(|_| ()),
            Op::Protect { page, pages, prot } => k.protect(p, at(page, pages), prot).map(|_| ()),
        }
    }
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below
    };
    let (mut judged, mut grew, mut shrank) = (0usize, 0usize, 0usize);
    // 手で選んだ取り合わせ: 続いた二つ (権限だけが違う) の、前の項目の途中から後ろの項目の途中までを前の項目の
    // 権限にする (前の残りと結合し、後ろは分かれる)。範囲が項目の先頭から始まり、手前の項目と結合する変更。
    let chosen = [
        vec![Op::Map { page: 0, pages: 4, offset: Some(0), prot: Prot::READ_WRITE }, Op::Map { page: 4, pages: 4, offset: Some(4), prot: Prot::READ }, Op::Protect { page: 2, pages: 4, prot: Prot::READ_WRITE }],
        vec![Op::Map { page: 0, pages: 4, offset: Some(0), prot: Prot::READ_WRITE }, Op::Map { page: 4, pages: 4, offset: Some(4), prot: Prot::READ }, Op::Protect { page: 4, pages: 2, prot: Prot::READ_WRITE }],
        vec![Op::Map { page: 1, pages: 3, offset: Some(1), prot: Prot::READ }, Op::Map { page: 4, pages: 3, offset: Some(4), prot: Prot::READ_WRITE }, Op::Protect { page: 2, pages: 4, prot: Prot::READ }],
        // 範囲の直後の項目が、さらに後ろの項目と続いている (対応づけは隣と結合しない)。
        vec![Op::Map { page: 0, pages: 2, offset: Some(0), prot: Prot::READ }, Op::Map { page: 2, pages: 2, offset: Some(2), prot: Prot::READ_WRITE }, Op::Map { page: 4, pages: 2, offset: Some(4), prot: Prot::READ_WRITE }, Op::Protect { page: 0, pages: 2, prot: Prot::READ_WRITE }],
        vec![Op::Map { page: 0, pages: 2, offset: Some(0), prot: Prot::READ }, Op::Map { page: 3, pages: 2, offset: Some(3), prot: Prot::READ_WRITE }, Op::Map { page: 5, pages: 2, offset: Some(5), prot: Prot::READ_WRITE }, Op::Protect { page: 0, pages: 2, prot: Prot::READ_WRITE }],
    ];
    for round in 0..rounds_or(40, 4).saturating_add(chosen.len()) {
        let mut history: Vec<Op> = Vec::new();
        let mut script = chosen.get(round).cloned().unwrap_or_default().into_iter();
        for _ in 0..rounds_or(24, 6) {
            let page = next(PAGES);
            let pages = 1 + next(PAGES - page);
            let prot = prots[usize::try_from(next(3)).unwrap()];
            let op = match script.next() {
                Some(op) => op,
                None => match next(3) {
                // 実体の位置は、ページと同じ (隣と続く) か、ずらす (続かない)。
                    0 => Op::Map { page, pages, offset: [Some(page), Some((page + 1) % (PAGES - pages + 1)), None][usize::try_from(next(3)).unwrap()], prot },
                    1 => Op::Unmap { page, pages },
                    _ => Op::Protect { page, pages, prot },
                },
            };
            let (mut free, p, backing) = build(&history);
            let before = free.mapping_count(p).unwrap();
            // 権限の変更は、計画が数えた数が確定の後に残る数と一致する。
            let planned = match op {
                Op::Protect { page, pages, prot } => match free.plan_protect(p, range(BASE + page * PAGE, pages * PAGE), prot) {
                    Ok(Protecting::Change(plan)) => Some(plan.count),
                    Ok(Protecting::Unchanged(_)) => Some(before),
                    Err(_) => None,
                },
                Op::Map { .. } | Op::Unmap { .. } => None,
            };
            match apply(&mut free, p, backing, op) {
                Ok(()) => {}
                Err(Error::Refused(_)) => continue,
                Err(other) => panic!("{history:?} の後の {op:?} が {other:?}"),
            }
            let after = free.mapping_count(p).unwrap();
            if let Some(planned) = planned {
                assert_eq!(planned, after, "{history:?} の後の {op:?}: 計画の数と残った数が違う");
            }
            // 割り当てがちょうど残る数なら受け付け、同じ数を残す。
            let (mut fits, p, backing) = build(&history);
            ok!(fits, fits.set_quota(p, Quota::UNLIMITED.with_mappings(u32::try_from(before.max(after)).unwrap())));
            assert_eq!(apply(&mut fits, p, backing, op), Ok(()), "{history:?} の後の {op:?} ({before} → {after})");
            assert_eq!(fits.mapping_count(p), Ok(after), "{history:?} の後の {op:?}");
            fits.audit().unwrap();
            // 増える変更は、割り当てを一つ減らせば拒み、何も変えない。
            if after > before {
                let (mut tight, p, backing) = build(&history);
                ok!(tight, tight.set_quota(p, Quota::UNLIMITED.with_mappings(u32::try_from(after - 1).unwrap())));
                assert_eq!(apply(&mut tight, p, backing, op), Err(Error::Exhausted(Resource::Mappings)), "{history:?} の後の {op:?} ({before} → {after})");
                assert_eq!(tight.mapping_count(p), Ok(before));
                grew += 1;
            } else if after < before {
                shrank += 1;
            }
            judged += 1;
            history.push(op);
        }
    }
    assert!(judged > rounds_or(200, 8) && grew > rounds_or(20, 1) && shrank > rounds_or(20, 1), "変更の取り合わせが足りない: {judged} {grew} {shrank}");
}

/// 別のプロセスから届く資源は、受け手の保持を増やす前に、送り手の運ばれている数を減らせることを確かめる。
/// 記録が食い違っていれば (送り手の運ばれている数が 0)、受け手の保持も通信路の中身も変えずに `Broken` を返す
/// (自前レビュー 282563c の週次の変異試験: 先に確かめる手順を外しても、どの試験も変わらなかった)。
#[test]
fn a_parcel_from_another_process_lands_only_if_its_sender_can_count_it_off() {
    for parcel in [0, 1] {
        let mut k = kernel();
        let (p, _) = process(&mut k);
        let (q, _) = process(&mut k);
        let c = pipe(&mut k, p).channel();
        ok!(k, k.retain_channel(q, c, End::Receive));
        let sent = if parcel == 0 { Parcel::Object(ok!(k, k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)))) } else { Parcel::Backing(ok!(k, k.create_backing(p, PAGE))) };
        assert_eq!(ok!(k, k.send(p, c, &[], Some(sent))), Sent::Accepted(0));
        // 送り手の運ばれている数を 0 に壊す。
        let sender = k.processes.get_mut(p).unwrap();
        match sent {
            Parcel::Object(_) => sender.objects.corrupt_carried(0),
            Parcel::Backing(_) => sender.backings.corrupt_carried(0),
        }
        let before = k.snapshot().unwrap();
        assert_eq!(k.receive(q, c, &mut []), Err(Error::Broken(Invariant::ChannelKept)), "{sent:?}");
        assert!(k == before, "{sent:?}: 食い違いを見つけた受け取りが何かを変えた");
    }
}

/// 内部の食い違いを見つける手順が、それぞれの部分を見る (自前レビュー 282563c の週次の変異試験: 条件の一部を
/// 変えても、どの試験も変わらなかった)。どれも壊した状態から、何も変えずに `Broken` を返す。
#[test]
fn internal_mismatches_are_found_by_every_part_of_their_checks() {
    // 保持か固定のどちらか一方でも残る資源は破棄しない。
    for (handles, pins) in [(1, 0), (0, 1)] {
        let mut k = kernel();
        let (p, _) = process(&mut k);
        let o = event(&mut k, p);
        let entry = k.objects.get_mut(o).unwrap();
        (entry.handles, entry.pins) = (handles, pins);
        let before = k.snapshot().unwrap();
        assert_eq!(k.reclaim_object(o), Err(Error::Broken(Invariant::ObjectRefs)), "保持 {handles}、固定 {pins}");
        assert!(k == before);
    }
    // 取り戻す実行権の worker と、スレッドが覚えている worker が違えば取り戻さない。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let permit = ok!(k, k.grant(W0)).unwrap();
    if let Run::Running { worker, .. } = &mut thread_mut(&mut k, t).run {
        *worker = W1;
    }
    let before = k.snapshot().unwrap();
    assert_eq!(k.abandon_run(permit.worker(), permit.run()), Err(Error::Broken(Invariant::RunOnePermit)));
    assert!(k == before);
    // 期限の列の項目と、タイマの覚えている登録順が違えば (時刻は同じ)、処理しない。
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let sem = semaphore(&mut k, p, 0, 100);
    let timer = ok!(k, k.create_timer(p, sem));
    ok!(k, k.arm_timer(timer, at(5), None));
    let armed = k.timers.get_mut(timer).unwrap().armed.as_mut().unwrap();
    armed.booking.seq = armed.booking.seq.wrapping_add(1);
    assert_eq!(k.advance(at(5)).err(), Some(Error::Broken(Invariant::TimeOrder)));
}

/// 表の引き方は、ページに揃わない番地でも契約どおりに答える (自前レビュー 282563c の週次の変異試験: 揃った番地
/// だけでは、「`last` より後に始まる」と「`last` 以後に始まる」の区別がつかなかった)。
#[test]
fn lookups_answer_exactly_at_the_edges_of_a_mapping() {
    let mapping = |start: u64, last: u64| crate::mem::Mapping { start, last, prot: Prot::READ, source: MapSource::Reserved };
    let table = [mapping(0x10, 0x1f), mapping(0x30, 0x3f)];
    // 二番目は 0x30 に始まる: 0x30 までの範囲は入らず、0x2f までなら入る。
    assert!(!crate::lookup::free_at(&table, 1, 0x30));
    assert!(crate::lookup::free_at(&table, 1, 0x2f));
    assert!(crate::lookup::free_at(&table, 2, u64::MAX));
    // 含むマッピングは、先頭と最後のバイトちょうどでも見つかり、その外では見つからない。
    assert_eq!(crate::lookup::containing(&table, 0x30), Some(1));
    assert_eq!(crate::lookup::containing(&table, 0x3f), Some(1));
    assert_eq!(crate::lookup::containing(&table, 0x2f), None);
    assert_eq!(crate::lookup::containing(&table, 0x40), None);
    assert_eq!(crate::lookup::first_ending_at_or_after(&table, 0x1f), 0);
    assert_eq!(crate::lookup::first_ending_at_or_after(&table, 0x20), 1);
    assert_eq!(crate::lookup::first_ending_at_or_after(&table, 0x40), 2);
}

/// ヒープの手順 (heap.rs) を、長い操作の列で、全てを並べた手本と比べる。Kani の証明は 5 項目までなので、
/// 深い木と、変更の積み重ねはこの試験が見る (自前レビュー 282563c §R9)。
#[test]
fn the_small_heap_items_are_ordered_strictly() {
    use crate::heap::Ordered;
    // 狭義の全順序: 自分より先ではなく、異なる二つにはちょうど一方向の順序が付く。等しい項目を先と言うと、
    // 上へ動かす手順が同じ順位の項目を入れ替え続ける。
    for a in [0u16, 1, 0x0100, 0x01ff, u16::MAX] {
        assert!(!a.precedes(&a));
        for b in [0u16, 1, 0x0100, 0x01ff, u16::MAX] {
            if a != b {
                assert_ne!(a.precedes(&b), b.precedes(&a));
            }
        }
    }
}

#[test]
fn the_shared_heap_steps_agree_with_a_sorted_list_over_long_runs() {
    use crate::heap;
    use crate::store::List;
    let mut items: List<u16> = List::new();
    items.reserve_total(256).unwrap();
    // 持ち主の番号 (下位 8 ビット) ごとの、覚えている位置。
    let mut seats = [usize::MAX; 256];
    let mut model: Vec<u16> = Vec::new();
    let mut state = 0x2545_f491_u32;
    let mut next = |bound: u32| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state % bound
    };
    let mut free: Vec<u16> = (0..=255).collect();
    for _ in 0..rounds_or(20_000, 300) {
        let choice = next(4);
        let mut tell = |item: u16, at: usize| {
            seats[usize::from(item & 0xff)] = at;
            Ok(())
        };
        match choice {
            0 | 1 if !free.is_empty() => {
                let id = free.swap_remove(usize::try_from(next(u32::try_from(free.len()).unwrap())).unwrap());
                let item = (u16::try_from(next(16)).unwrap() << 8) | id;
                let last = items.len();
                items.push_within(item).unwrap();
                heap::place(&mut items, last, &mut tell).unwrap();
                model.push(item);
            }
            2 if !model.is_empty() => {
                let at = usize::try_from(next(u32::try_from(items.len()).unwrap())).unwrap();
                let (gone, refill) = heap::detach(&mut items, at).unwrap();
                if let Some(refill) = refill {
                    heap::place(&mut items, refill, &mut tell).unwrap();
                }
                model.retain(|item| *item != gone);
                free.push(gone & 0xff);
            }
            3 if !model.is_empty() => {
                let at = usize::try_from(next(u32::try_from(items.len()).unwrap())).unwrap();
                let item = items.get_mut(at).unwrap();
                let old = *item;
                *item = (u16::try_from(next(16)).unwrap() << 8) | (old & 0xff);
                let new = *item;
                heap::place(&mut items, at, &mut tell).unwrap();
                *model.iter_mut().find(|item| **item == old).unwrap() = new;
            }
            _ => {
                // 順序を崩してから並べ直す (期限をまとめて書き換えた後の並べ直し)。
                let len = items.len();
                for at in 0..len / 2 {
                    items.swap(at, len - 1 - at).unwrap();
                }
                heap::rebuild(&mut items, &mut tell).unwrap();
            }
        }
        // 先頭は手本の最小、全ての項目は親より先でなく、全ての持ち主は自分の位置を知っている。
        assert_eq!(items.get(0).copied(), model.iter().min().copied());
        assert_eq!(items.len(), model.len());
        for (at, item) in items.iter().enumerate() {
            assert_eq!(seats[usize::from(item & 0xff)], at);
            if let Some(parent) = at.checked_sub(1).map(|below| below >> 1) {
                assert!(items.get(parent).unwrap() < item);
            }
        }
    }
}

// ---- 保存と読み込み ----

/// 保存する種類の値を一通り持つ状態。
fn eventful() -> Kernel {
    let mut k = kernel_with(Limits::DEFAULT.with_workers(2).with_effects(4096));
    let (p, _) = process(&mut k);
    let (q, _) = ok!(k, k.create_process(AddrWidth::Bits64, PageSize::new(PAGE).unwrap()));
    ok!(k, k.set_quota(q, Quota::UNLIMITED.with_threads(9)));
    let (event, tickets) = (event(&mut k, p), semaphore(&mut k, p, 0, 5));
    let threads: [ThreadId; 4] = core::array::from_fn(|_| {
        thread(&mut k, p);
        trap(&mut k, W0)
    });
    let ready = thread(&mut k, p).0;
    ok!(k, k.set_priority(ready, Priority::new(7)));
    thread(&mut k, q);
    ok!(k, k.create_thread(q, Start::Suspended));
    let [any, all, forever, _servicing] = threads;
    ok!(k, k.wait(any, &[event, tickets], WaitMode::Any, Deadline::At(at(900)), Interruptible::Yes));
    ok!(k, k.wait(all, &[tickets, event], WaitMode::All, Deadline::At(at(700)), Interruptible::No));
    assert_eq!(wait_any(&mut k, forever, &[tickets]), WaitStart::Blocked);
    let timers: [TimerId; 3] = core::array::from_fn(|_| ok!(k, k.create_timer(p, tickets)));
    ok!(k, k.arm_timer(timers[0], at(500_000), Some(Period::new(Duration::from_nanos(200_000)).unwrap())));
    ok!(k, k.arm_timer(timers[1], at(300), None));

    let (code, data) = (ok!(k, k.create_backing(p, 4 * PAGE)), ok!(k, k.create_backing(p, 2 * PAGE)));
    ok!(k, k.map(p, range(0x10000, 2 * PAGE), backed(code, PAGE), Prot::READ_EXECUTE));
    ok!(k, k.map(p, range(0x20000, PAGE), backed(data, 0), Prot::READ.copy_on_write()));
    ok!(k, k.map(p, range(0x30000, PAGE), backed(data, PAGE), Prot::READ_WRITE.guarded()));
    ok!(k, k.map(p, range(0x40000, 3 * PAGE), MapSource::Reserved, Prot::NONE));

    let mail = ok!(k, k.create_channel(p, ChannelSpec::messages(3).each_up_to(8)));
    ok!(k, k.send(p, mail.channel(), b"kome", Some(Parcel::Backing(data))));
    ok!(k, k.send(p, mail.channel(), &[], Some(Parcel::Object(event))));
    let stream = ok!(k, k.create_channel(p, ChannelSpec::stream(6)));
    ok!(k, k.send(p, stream.channel(), &[0, 0xff, 0x80], None));

    // 積まれたままの Effect を残す: 開始の要求と、回収の通知。
    let ios: [IoId; 6] = core::array::from_fn(|_| ok!(k, k.prepare_io(p, IoLinks::NONE.with_notify(tickets))));
    for io in ios.iter().skip(1).take(4) {
        ok!(k, k.issue_io(*io));
    }
    drain(&mut k);
    let here = k.instance();
    let done = |io, outcome| Completion::new(here, CompletionKind::Io { io, outcome });
    ok!(k, k.cancel_io(ios[2]));
    ok!(k, k.complete(done(ios[3], IoOutcome::Failed { error: HostError::new(5), transferred: 1 })));
    ok!(k, k.complete(done(ios[4], IoOutcome::Done { transferred: 300 })));
    ok!(k, k.publish_io(ios[4]));
    ok!(k, k.issue_io(ios[5]));
    let gone = self::event(&mut k, q);
    ok!(k, k.release_object(q, gone));
    k
}

fn loaded(k: &Kernel, instance: u64) -> Kernel {
    Kernel::load(k.save().unwrap().as_bytes(), InstanceId::new(instance)).unwrap().0
}

/// 中身を直接壊した状態は、保存できても読み込めない。
fn refused_after(damage: impl FnOnce(&mut Kernel)) -> LoadError {
    let mut k = eventful();
    damage(&mut k);
    Kernel::load(k.save().unwrap().as_bytes(), InstanceId::new(2)).err().unwrap()
}

fn inconsistent(error: LoadError) -> &'static str {
    match error {
        LoadError::Inconsistent(violation) => violation.detail(),
        LoadError::Malformed | LoadError::Newer | LoadError::Kernel(_) => panic!("不変条件の違反ではない: {error:?}"),
    }
}

/// 数え直した値も、ヒープの位置も、応答待ちの I/O も、保存したときと同じになる。
#[test]
fn a_loaded_state_equals_the_saved_one_field_by_field() {
    let k = eventful();
    let copy = k.duplicate(k.lineage.succeeded_by(InstanceId::new(2)).unwrap()).unwrap();
    let mut once = loaded(&k, 2);
    assert_eq!(once, copy);
    once.audit().unwrap();
    // 読み込んだ状態は動き続け、もう一度保存できる。
    let (p, _) = process(&mut once);
    thread(&mut once, p);
    assert_eq!(loaded(&once, 3).census(), once.census());
}

/// ホストが三つの値で保存した ID は、読み込んだ状態の同じ資源を指す。発行していない値の ID は拒まれる。
#[test]
fn a_host_keeps_its_ids_across_a_save() {
    fn kept<K: Kind>(id: Id<K>) -> Id<K> {
        Id::saved(id.slot(), core::num::NonZeroU32::new(id.generation()).unwrap(), id.issuer())
    }
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let (t, _) = thread(&mut k, p);
    let e = event(&mut k, p);
    let mut after = loaded(&k, 2);
    assert_eq!((kept(p), kept(t), kept(e)), (p, t, e));
    let unborn = Id::saved(e.slot(), core::num::NonZeroU32::MAX, e.issuer());
    assert_eq!(after.release_object(kept(p), unborn), Err(Error::Stale(Tag::Object)));
    ok!(after, after.release_object(kept(p), kept(e)));
}

/// 読み込んだ状態は、対応づけだけが残る実体も含めて、生きている実体の全てと長さを挙げる。
#[test]
fn a_host_checks_its_contents_against_the_loaded_backings() {
    let mut k = kernel();
    let (p, _) = process(&mut k);
    let [held, mapped, gone] = [1, 2, 3].map(|pages| ok!(k, k.create_backing(p, pages * PAGE)));
    let range = GuestRange::new(GuestAddr::new(PAGE), PAGE).unwrap();
    ok!(k, k.map(p, range, MapSource::Backing { backing: mapped, offset: BackingOffset::new(0) }, Prot::READ));
    ok!(k, k.release_backing(p, mapped));
    ok!(k, k.release_backing(p, gone));
    let expected = [(held, PAGE), (mapped, 2 * PAGE)];
    assert_eq!(k.backings().collect::<Vec<_>>(), expected);
    assert_eq!(loaded(&k, 2).backings().collect::<Vec<_>>(), expected);
}

#[test]
fn a_lent_permit_cannot_be_saved() {
    let (mut k, _, _, _, permit) = first_of_two_lent();
    assert_eq!(k.save().err(), Some(Error::Refused(Refusal::PermitsLent)));
    ok!(k, k.relinquish(permit, Stop::Yielded, Budget::new(1)));
    assert!(k.save().is_ok());
}

#[test]
fn a_save_is_loaded_only_as_another_instance() {
    let k = eventful();
    let same = Some(LoadError::Kernel(Error::Refused(Refusal::SameInstance)));
    let load = |k: &Kernel, instance| Kernel::load(k.save().unwrap().as_bytes(), InstanceId::new(instance)).err();
    assert_eq!(load(&k, 1), same);
    let next = loaded(&k, 2);
    assert_eq!((load(&next, 1), load(&next, 2), load(&next, 3)), (same, same, None));
}

/// 応答待ちの I/O は、完了するまで一覧に出る。前の実行インスタンス宛ての完了は受け取らない。
#[test]
fn a_request_in_flight_is_listed_until_it_completes() {
    let k = eventful();
    let mut next = loaded(&k, 2);
    let waiting: Vec<(IoId, IoPhase)> = next.unanswered_ios().map(|io| (io, next.io_phase(io).unwrap())).collect();
    let phases: Vec<IoPhase> = waiting.iter().map(|(_, phase)| *phase).collect();
    assert_eq!(phases, [IoPhase::Issued, IoPhase::CancelRequested]);
    let outcome = IoOutcome::Cancelled { transferred: 0 };
    for (io, _) in &waiting {
        let kind = CompletionKind::Io { io: *io, outcome };
        assert_eq!(next.complete(Completion::new(k.instance(), kind)), Err(Error::Foreign));
        assert_eq!(ok!(next, next.complete(Completion::new(next.instance(), kind))), IoSettled::Held(outcome));
    }
    assert_eq!(next.unanswered_ios().count(), 0);
    // 積まれたままだった開始の要求は、取り出した後で一覧に出る。
    let submitted: Vec<IoId> = drain(&mut next)
        .into_iter()
        .filter_map(|effect| if let Effect::IoSubmit { io } = effect { Some(io) } else { None })
        .collect();
    assert_eq!(submitted.len(), 1);
    assert_eq!(next.unanswered_ios().collect::<Vec<_>>(), submitted);
}

/// 前の版が書いた保存は読めて、今の版は最後のものと同じ列を書く。
///
/// ファイルは一度置いたら書き換えない。形式を変えたら、今の列を次の番号のファイルに置いて `SAVES` に足す。
/// 32 ビットの Wasm でも同じ試験が走るので、保存がホストの幅に依らないことも確かめる。
#[test]
fn saves_of_every_released_format_still_load() {
    const SAVES: [&str; 1] = [include_str!("../testdata/save/1.hex")];
    let made: String = eventful().save().unwrap().as_bytes().chunks(32).map(|line| line.iter().map(|b| format!("{b:02x}")).collect::<String>() + "\n").collect();
    assert!(SAVES.last() == Some(&made.as_str()), "今の版が書く列が最後の保存と違う。形式を変えたなら次の番号で置く:\n{made}");
    for saved in SAVES {
        let digits: Vec<u8> = saved.bytes().filter(u8::is_ascii_hexdigit).collect();
        let bytes: Vec<u8> = digits.chunks(2).map(|pair| u8::from_str_radix(core::str::from_utf8(pair).unwrap(), 16).unwrap()).collect();
        let (k, _) = Kernel::load(&bytes, InstanceId::new(2)).unwrap();
        assert_eq!(k.census(), eventful().census());
    }
}

/// どの一バイトを変えても、どこで切っても、読み込みは拒むか、不変条件を満たす状態を返す。
#[test]
fn a_damaged_save_is_refused_or_loads_a_consistent_state() {
    let saved = eventful().save().unwrap();
    let saved = saved.as_bytes();
    let step = if cfg!(miri) { 401 } else { 1 };
    let mut refused = 0usize;
    let mut check = |bytes: &[u8]| match Kernel::load(bytes, InstanceId::new(2)) {
        Ok((k, _)) => k.audit().unwrap(),
        Err(_) => refused += 1,
    };
    for at in (0..saved.len()).step_by(step) {
        check(saved.get(..at).unwrap());
        for change in [0x01u8, 0x80, 0xff] {
            let mut bytes = saved.to_vec();
            *bytes.get_mut(at).unwrap() ^= change;
            check(&bytes);
        }
    }
    assert!(refused > saved.len() / step, "拒んだのは {refused} 回だけ");
}

#[test]
fn a_save_of_another_shape_is_named() {
    let load = |bytes: &[u8]| Kernel::load(bytes, InstanceId::new(2)).err().unwrap();
    assert_eq!(load(b""), LoadError::Malformed);
    assert_eq!(load(b"kome\x02"), LoadError::Newer);
    assert_eq!(load(b"kome\x01"), LoadError::Malformed);
    // 知らない欄 (16 番) と、二つある欄。
    assert_eq!(load(b"kome\x01\x10\x00"), LoadError::Newer);
    assert_eq!(load(b"kome\x01\x03\x01\x00\x03\x01\x00"), LoadError::Malformed);
}

#[test]
fn values_outside_their_type_are_malformed() {
    use crate::save::Restore;
    let malformed = LoadError::Malformed;
    // 64 ビットを超える数、続きの無い数、最も短くない数。
    assert_eq!(u64::load(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01]), Ok(u64::MAX));
    assert_eq!(u64::load(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02]), Err(malformed));
    assert_eq!(u64::load(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x81, 0x01]), Err(malformed));
    assert_eq!(u64::load(&[0x80]), Err(malformed));
    assert_eq!(u64::load(&[0x80, 0x00]), Err(malformed));
    assert_eq!(u64::load(&[1, 1]), Err(malformed));
    assert_eq!(u32::load(&[0xff, 0xff, 0xff, 0xff, 0x1f]), Err(malformed));
    assert_eq!(bool::load(&[2]), Err(malformed));
    assert_eq!(Priority::load(&[0x80, 0x02]), Err(malformed));
    assert_eq!(PageSize::load(&[3]), Err(malformed));
    assert_eq!(Period::load(&[0]), Err(malformed));
    assert_eq!(core::num::NonZeroU32::load(&[0]), Err(malformed));
    // 書ける権限と書き込み時コピーを同時に持つ権限。
    assert_eq!(Prot::load(&[1, 1, 1, 2, 1, 1, 3, 1, 0, 4, 1, 0, 5, 1, 1]), Err(malformed));
    // 種類の番号の後ろに余りがある、中身の無い種類に中身がある、知らない種類。
    assert_eq!(WaitMode::load(&[1, 0, 0]), Err(malformed));
    assert_eq!(WaitMode::load(&[3, 0]), Err(LoadError::Newer));
    assert_eq!(Run::load(&[1, 1, 0]), Err(malformed));
    assert_eq!(Run::load(&[4, 0]), Err(LoadError::Newer));
}

#[test]
fn a_save_that_names_a_missing_entry_is_refused() {
    // 保持だけが指す資源を表から消す。数の照合は、表にある資源しか見ない。
    let detail = inconsistent(refused_after(|k| {
        let p = k.processes.next_from(0).unwrap();
        let object = k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)).unwrap();
        k.objects.remove(object).unwrap();
    }));
    assert_eq!(detail, "無い資源を指す記録がある");
}

#[test]
fn a_save_from_no_known_instance_is_refused() {
    let detail = inconsistent(refused_after(|k| k.lineage = crate::id::Lineage::new(InstanceId::new(44))));
    assert_eq!(detail, "この状態も祖先も発行していない ID の項目がある");
}

#[test]
fn a_save_with_an_order_not_handed_out_is_refused() {
    let detail = inconsistent(refused_after(|k| {
        k.seq = k.due.iter().map(|entry| entry.seq).max().unwrap();
        while let Some(first) = k.ready.get(0).copied() {
            k.suspend_thread(first.thread).unwrap();
        }
    }));
    assert_eq!(detail, "期限の登録順が、まだ配っていない番号である");
}

#[test]
fn a_save_over_its_own_limits_is_refused() {
    let over = |limits: Limits| refused_after(|k| k.limits = limits);
    let limits = *eventful().limits();
    assert_eq!(over(limits.with_threads(3)), LoadError::Kernel(Error::Exhausted(Resource::Threads)));
    assert_eq!(over(limits.with_effects(4)), LoadError::Kernel(Error::Exhausted(Resource::Effects)));
}

/// 中断の要求は実行権を貸している間だけあるので、保存に入らない。入っていれば拒む。
#[test]
fn a_save_with_an_interrupt_is_refused() {
    let error = refused_after(|k| {
        let thread = k.threads.next_from(0).unwrap();
        k.effects.promise(1).unwrap();
        k.effects.emit_interrupt(W0, thread, RunGen::new(1)).unwrap();
    });
    assert_eq!(error, LoadError::Kernel(Error::Broken(Invariant::EffectsKept)));
}

/// 欄を足した後の版は、前の保存を決めた値で読み、やめた欄を読み飛ばす。前の版は、知らない欄を拒む。
#[test]
fn a_later_version_reads_the_fields_an_earlier_one_wrote() {
    use crate::save::{Persist, Restore, Writer, persist_record};
    #[derive(Debug, PartialEq)]
    struct Before {
        kept: u64,
        dropped: u32,
    }
    #[derive(Debug, PartialEq)]
    struct After {
        added: Option<u64>,
        kept: u64,
    }
    persist_record!(Before { 1 => kept, 2 => dropped });
    persist_record!(After { 3 => added or Some(8), 1 => kept } retired [2]);
    let written = |value: &dyn Fn(&mut Writer) -> Result<(), Error>| {
        let mut out = Writer::new();
        value(&mut out).unwrap();
        out.as_slice().to_vec()
    };
    let old = written(&|out| Before { kept: 300, dropped: 9 }.save(out));
    assert_eq!(After::load(&old), Ok(After { added: Some(8), kept: 300 }));
    let new = written(&|out| After { added: None, kept: 1 }.save(out));
    assert_eq!(After::load(&new), Ok(After { added: None, kept: 1 }));
    assert_eq!(Before::load(&new), Err(LoadError::Newer));
    assert_eq!(Before::load(&[]), Err(LoadError::Malformed));
    assert!(!crate::save::distinct(&[1, 2, 3, 2]) && crate::save::distinct(&[1, 2, 3]));
}
