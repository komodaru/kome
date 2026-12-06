//! kome-host-std の Kani の証明。段階 ([`Stage`]) と錠の中身 ([`Behind`]) が、どの順に操作しても段階を戻さず、
//! 最初の失敗を持ち続け、眠っている worker を起こすのは理由があるときだけであることを示す。錠を取り合う
//! スレッドの並びは Loom と Shuttle が見る (ここは一つの錠の中の動き)。

use kome::{Contexts, Effect, Error, Instant, InstanceId, Kernel, Limits, Ran};

use crate::caught::Behind;
use crate::stage::Stage;
use crate::{Clock, HostFault, Personality, Phase, State};

/// 何もしない Personality (錠の中身の動きだけを見る)。
struct Quiet;

impl Personality<u8> for Quiet {
    fn stopped(&mut self, _kernel: &mut Kernel, _contexts: &mut Contexts<u8>, _ran: &Ran) -> Result<(), Error> {
        Ok(())
    }

    fn effect(&mut self, _kernel: &mut Kernel, _effect: Effect) -> Result<(), Error> {
        Ok(())
    }
}

/// ホストの失敗の全ての種類 (kome の失敗は一つで代表する)。
fn any_fault() -> HostFault {
    match kani::any::<u8>() {
        0 => HostFault::Kernel(Error::Foreign),
        1 => HostFault::Poisoned,
        2 => HostFault::NoWorker,
        3 => HostFault::WorkerBusy,
        4 => HostFault::ExecutorPanicked,
        _ => HostFault::RealTimeClock,
    }
}

/// 段階の順位。`Open` < `Closing` < `Failed` の順にだけ進む。
const fn rank(phase: Phase) -> u8 {
    match phase {
        Phase::Open => 0,
        Phase::Closing => 1,
        Phase::Failed(_) => 2,
    }
}

/// 閉じるか失敗するかの一つを行い、段階が戻らず、最初の失敗を持ち、Personality を書き換えられるのは
/// `Failed` でない間だけであることを確かめる。`first` は最初の失敗。
fn step(stage: &mut Stage<u8>, first: &mut Option<HostFault>) {
    let before = stage.phase();
    if kani::any() {
        stage.close();
        let expected = if before == Phase::Open { Phase::Closing } else { before };
        assert!(stage.phase() == expected);
    } else {
        let fault = any_fault();
        assert!(stage.fail(fault) == fault);
        let kept = *first.get_or_insert(fault);
        assert!(stage.phase() == Phase::Failed(kept));
    }
    assert!(rank(stage.phase()) >= rank(before));
    assert!(stage.live().is_none() == matches!(stage.phase(), Phase::Failed(_)));
    assert!(*stage.personality() == 7);
}

/// 段階は開いた所から始まり、閉じる・失敗するをどの順に三回行っても戻らず、最初の失敗を持ち続ける。
/// 失敗した後は Personality を書き換えられる参照を渡さない。
#[kani::proof]
fn the_host_stage_moves_only_forward_and_keeps_its_first_failure() {
    let mut stage = Stage::new(7u8);
    assert!(stage.phase() == Phase::Open && stage.live().is_some());
    let mut first = None;
    step(&mut stage, &mut first);
    step(&mut stage, &mut first);
    step(&mut stage, &mut first);
}

/// 錠の中身は開いた段階で始まり、眠っている worker を起こすのは、閉じたか、貸せるスレッドがあるか、最も近い
/// 期限が変わったときだけである。待っている者がいれば、必ず知らせる。閉じても失敗しても段階は戻らない。
#[kani::proof]
fn a_lock_state_wakes_sleepers_only_for_a_reason() {
    // 記憶域の確保が成功した場合だけを対象にする。
    let (kernel, keeper) = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(1)).unwrap();
    let contexts: Contexts<u8> = Contexts::new(&kernel);
    let state = State { kernel, contexts, stage: Stage::new(Quiet), unhandled: Vec::new(), idle: 0, watchers: 0 };
    let mut behind: Behind<u8, Quiet> = Behind::new(state, keeper);
    assert!(behind.phase() == Phase::Open && behind.next_deadline().is_none());
    let asleep: bool = kani::any();
    let waiting: bool = kani::any();
    behind.idle(asleep);
    behind.watch(waiting);
    let before = if kani::any() { Some(Instant::from_nanos(kani::any())) } else { None };
    // 貸せるスレッドは無く、期限も無い。
    assert!(behind.wake_reasons(before) == (waiting, asleep && before.is_some()));
    if kani::any() {
        behind.close();
        assert!(behind.phase() == Phase::Closing);
    }
    let fault = any_fault();
    assert!(behind.fail(fault) == fault && behind.phase() == Phase::Failed(fault));
    behind.close();
    assert!(behind.phase() == Phase::Failed(fault));
    // 閉じたか失敗した後は、眠っている worker を必ず起こす。
    assert!(behind.wake_reasons(before) == (waiting, asleep));
}

/// 手で進める時計は作った時刻を読み、下限より前なら下限まで進み、戻らない。
#[kani::proof]
fn a_manual_clock_reads_its_time_and_never_goes_back() {
    let start: u64 = kani::any();
    let clock: Clock = Clock::manual(Instant::from_nanos(start));
    assert!(clock.now() == Instant::from_nanos(start));
    let floor: u64 = kani::any();
    let reached = clock.at_least(Instant::from_nanos(floor));
    assert!(reached == Instant::from_nanos(start.max(floor)) && clock.now() == reached);
}

