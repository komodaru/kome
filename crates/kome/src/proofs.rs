//! Kani による証明。`cargo kani -p kome` (scripts/ci/kani.sh) で動かす。
//!
//! 証明には二種類ある。どちらであるかと前提は、証明ごとに `docs/proofs.tsv` に書く
//! (`kome-lint` の ledger が、この表と照合する)。
//!
//! - 整数だけの関数 (範囲、時刻、周期、I/O の遷移、席の勘定、送信の受け付け、止まった理由の扱い、貸す順序) は、引数の全ての値について示す。
//! - 表やキューを使う証明 (ID、`Effect` の発行) は、小さな上限と、決まった長さの操作の列に
//!   限って示す。記憶域の確保が成功した場合だけを対象にする。上限や列の長さを変えた場合は
//!   示していない。その部分は試験と決定的シミュレーションが見る。

use core::num::NonZeroU32;

use crate::addr::{GuestAddr, GuestRange, PageSize};
use crate::effect::{Effect, Effects, Seats};
use crate::sched::RunGen;
use crate::error::{Error, Invariant, Refusal, Resource};
use crate::fast::{CodePages, LinearOffset, TlbEntry, TlbPage, TlbWord, landing, page_base};
use crate::id::{Arena, IoId, ThreadId, kind};
use crate::ipc::ChannelSpec;
use crate::io::{HostError, IoEmit, IoEvent, IoOutcome, IoState, io_step};
use crate::mem::{MemFault, MemFaultKind, fault_of};
use crate::wait::{WaitMode, WaitOutcome};
use crate::process::{Ceiling, ExitCode};
use crate::runq::lent_before;
use crate::sched::{Budget, Next, Priority, Stop, WorkerId, after_stop, stop_allowed};
use crate::heap;
use crate::store::{List, Queue};
use crate::time::{Duration, Instant, Period};
use crate::kernel::InstanceId;
use crate::addr::{Access, Prot};
use crate::effect::{Completion, CompletionKind};
use crate::id::{Id, ObjectId};
use crate::io::IoLinks;
use crate::ipc::Framing;
use crate::object::{SignalMode, SignalSpec};

fn any_range() -> GuestRange {
    let range = GuestRange::spanning(GuestAddr::new(kani::any()), GuestAddr::new(kani::any()));
    kani::assume(range.is_some());
    range.unwrap()
}

/// 範囲は回り込まない。作れるのは、長さが 1 以上で末尾が `u64` に収まるときだけである。
#[kani::proof]
fn range_new_never_wraps() {
    let start: u64 = kani::any();
    let len: u64 = kani::any();
    let fits = len != 0 && u128::from(start) + u128::from(len) - 1 <= u128::from(u64::MAX);
    match GuestRange::new(GuestAddr::new(start), len) {
        Some(range) => {
            assert!(fits);
            assert!(range.start().get() == start);
            assert!(range.last().get() >= start);
            assert!(u128::from(range.last().get()) == u128::from(start) + u128::from(len) - 1);
            assert!(range.byte_len() == Some(len));
        }
        None => assert!(!fits),
    }
}

/// バイト数が表現できないのは、範囲が `u64` 全体のときだけである。
#[kani::proof]
fn range_len_is_none_only_for_everything() {
    let range = any_range();
    let whole = range.start().get() == 0 && range.last().get() == u64::MAX;
    assert!(range.byte_len().is_none() == whole);
    if let Some(len) = range.byte_len() {
        assert!(GuestRange::new(range.start(), len) == Some(range));
    }
}

/// 「重なる」は「共有するバイトがある」と同じである。
#[kani::proof]
fn range_overlap_is_a_shared_byte() {
    let a = any_range();
    let b = any_range();
    let addr = GuestAddr::new(kani::any());
    if a.contains(addr) && b.contains(addr) {
        assert!(a.overlaps(b));
    }
    assert!(a.overlaps(b) == b.overlaps(a));
    if a.overlaps(b) {
        let shared = GuestAddr::new(a.start().get().max(b.start().get()));
        assert!(a.contains(shared) && b.contains(shared));
    }
}

/// 粒度の倍数の判定は、剰余が 0 であることと同じである。
#[kani::proof]
fn page_size_divides_is_remainder_zero() {
    let bytes: u64 = kani::any();
    let value: u64 = kani::any();
    match PageSize::new(bytes) {
        Some(page) => {
            assert!(bytes != 0 && bytes & (bytes - 1) == 0);
            assert!(page.divides(value) == (value % bytes == 0));
        }
        None => assert!(bytes == 0 || bytes & (bytes - 1) != 0),
    }
}

/// 時刻の加算は回り込まない。
#[kani::proof]
fn instant_add_never_wraps() {
    let at: u64 = kani::any();
    let span: u64 = kani::any();
    match Instant::from_nanos(at).checked_add(Duration::from_nanos(span)) {
        Some(later) => assert!(later.nanos() >= at && later.nanos() - at == span),
        None => assert!(u128::from(at) + u128::from(span) > u128::from(u64::MAX)),
    }
}

/// 周期を足した次の期限は、表現できる限り必ず今の期限より後になる (周期タイマは同じ時刻に留まらない)。
#[kani::proof]
fn a_period_moves_the_deadline_forward() {
    let at: u64 = kani::any();
    let span: u64 = kani::any();
    match Period::new(Duration::from_nanos(span)) {
        Some(period) => match Instant::from_nanos(at).checked_add(period.get()) {
            Some(next) => assert!(next > Instant::from_nanos(at)),
            None => assert!(u128::from(at) + u128::from(span) > u128::from(u64::MAX)),
        },
        None => assert!(span == 0),
    }
}

fn any_outcome() -> IoOutcome {
    let transferred: u64 = kani::any();
    match kani::any::<u8>() % 3 {
        0 => IoOutcome::Done { transferred },
        1 => IoOutcome::Failed { error: HostError::new(kani::any()), transferred },
        _ => IoOutcome::Cancelled { transferred },
    }
}

fn any_state() -> IoState {
    match kani::any::<u8>() % 5 {
        0 => IoState::Prepared,
        1 => IoState::Issued,
        2 => IoState::CancelRequested,
        3 => IoState::Settled(any_outcome()),
        _ => IoState::Published(any_outcome()),
    }
}

fn any_event() -> IoEvent {
    match kani::any::<u8>() % 4 {
        0 => IoEvent::Issue,
        1 => IoEvent::Cancel,
        2 => IoEvent::Complete(any_outcome()),
        _ => IoEvent::Publish,
    }
}

const fn outcome_of(state: IoState) -> Option<IoOutcome> {
    match state {
        IoState::Prepared | IoState::Issued | IoState::CancelRequested => None,
        IoState::Settled(outcome) | IoState::Published(outcome) => Some(outcome),
    }
}

/// 終端結果は一度確定したら変わらない (台帳 IO-1)。どの出来事の列でも成り立つよう、
/// 一歩について全ての状態と出来事を調べる。
#[kani::proof]
fn io_outcome_is_settled_once() {
    let before = any_state();
    let event = any_event();
    if let Ok((after, _)) = io_step(before, event) {
        if let Some(outcome) = outcome_of(before) {
            assert!(outcome_of(after) == Some(outcome));
        }
        // 完了通知を受理するのは、発行済みで終端していない要求だけである。
        if matches!(event, IoEvent::Complete(_)) {
            assert!(matches!(before, IoState::Issued | IoState::CancelRequested));
        }
    }
}

/// 遷移が出す `Effect` は、遷移前の状態が予約していた席に収まる (台帳 FX-1)。
#[kani::proof]
fn io_promises_cover_every_emission() {
    let before = any_state();
    if let Ok((after, emit)) = io_step(before, any_event()) {
        let emitted = match emit {
            IoEmit::Nothing => 0u32,
            IoEmit::Submit | IoEmit::Cancel => 1,
        };
        assert!(before.promises() >= after.promises() + emitted);
    }
}

fn some_io() -> IoId {
    let mut arena: Arena<kind::Io, ()> = Arena::new(crate::InstanceId::new(1), 1);
    let id = arena.insert(());
    kani::assume(id.is_ok());
    id.unwrap()
}

fn any_seats() -> (Seats, u64) {
    let mut seats = Seats::new(kani::any());
    let queued: u64 = kani::any();
    // 予約できた状態から始める。空の勘定から予約できる数は、キューの数と合わせて上限以下である。
    kani::assume(seats.promise(queued, kani::any()).is_ok());
    (seats, queued)
}

/// 席の勘定は回り込まず、キューと予約の合計は上限を超えない (台帳 FX-1)。断られた予約は何も変えない。
/// 上限、キューの数、予約の数は全ての値。勘定は整数だけなので、確保の成否を前提にしない。
#[kani::proof]
fn seats_never_promise_beyond_the_limit() {
    let (mut seats, queued) = any_seats();
    assert!(seats.within_limit(queued));
    let (limit, held) = (seats.limit(), seats.promised());
    let count: u32 = kani::any();
    let fits = u128::from(queued) + u128::from(held) + u128::from(count) <= u128::from(limit);
    assert!(seats.room_for(queued, count).is_ok() == fits);
    match seats.promise(queued, count) {
        Ok(()) => assert!(fits && u64::from(seats.promised()) == u64::from(held) + u64::from(count)),
        Err(error) => assert!(!fits && matches!(error, Error::Exhausted(_)) && seats.promised() == held),
    }
    assert!(seats.within_limit(queued) && seats.limit() == limit);
}

/// 予約を返すと、返した数だけ減る。持っている数より多くは返せず、そのときは何も変えない。
/// 予約した `Effect` を出すとき (一席を返してキューが一つ増える) も、合計は上限を超えない (台帳 FX-1)。
#[kani::proof]
fn seats_return_only_what_was_promised() {
    let (mut seats, queued) = any_seats();
    let held = seats.promised();
    let back: u32 = kani::any();
    match seats.forgo(back) {
        Ok(()) => assert!(back <= held && seats.promised() == held - back),
        Err(error) => assert!(back > held && matches!(error, Error::Broken(_)) && seats.promised() == held),
    }
    assert!(seats.within_limit(queued));
    // 発行: 一席を返せたなら、キューが一つ増えても上限に収まる。
    let before = seats.promised();
    if seats.forgo(1).is_ok() {
        assert!(before >= 1 && queued < u64::MAX && seats.within_limit(queued + 1));
    }
}

/// 予約した `Effect` は必ず出せる。予約していない `Effect` は出せない (台帳 FX-1)。
#[kani::proof]
#[kani::unwind(4)]
fn effects_emit_exactly_what_was_promised() {
    let mut effects = match Effects::new(2) {
        Ok(effects) => effects,
        Err(_) => return,
    };
    let count: u32 = kani::any();
    kani::assume(count <= 2);
    assert!(effects.promise(count).is_ok());
    let io = some_io();
    let mut sent = 0u32;
    while sent < count {
        assert!(effects.emit(Effect::IoSubmit { io }).is_ok());
        sent += 1;
        assert!(effects.within_limit());
    }
    assert!(effects.emit(Effect::IoSubmit { io }).is_err());
    assert!(effects.promised() == 0);
    // 予約の無いところへ返すことはできない。
    assert!(effects.forgo(1).is_err() && effects.promised() == 0);
    // 出した Effect は取り出されるまで席を使い続ける。
    assert!(effects.promise(1).is_ok() == (count < 2));
    // 使わなかった予約は返せて、返した席はまた予約できる。
    if count < 2 {
        assert!(effects.forgo(1).is_ok() && effects.promised() == 0 && effects.within_limit());
        assert!(effects.promise(1).is_ok());
    }
}

/// 中断の要求は、スレッドが予約した席の数までキューに入り、予約を減らさない (台帳 FX-1、レビュー e1a4c2c
/// §2.5)。`emit` は中断の要求を受け付けない。終わった実行への要求を外すことは
/// `cancelling_an_interrupt_drops_only_that_request` と `a_queue_removes_only_the_first_match` が示す。
#[kani::proof]
#[kani::unwind(4)]
fn interrupts_stay_within_the_promised_seats() {
    let mut effects = match Effects::new(2) {
        Ok(effects) => effects,
        Err(_) => return,
    };
    let count: u32 = kani::any();
    kani::assume(count <= 2);
    assert!(effects.promise(count).is_ok());
    let thread = some_thread();
    let worker = crate::sched::WorkerId::new(kani::any());
    assert!(effects.emit(Effect::Interrupt { worker, thread, run: RunGen::new(0) }).is_err());
    let mut sent = 0u32;
    while sent < count {
        assert!(effects.emit_interrupt(worker, thread, RunGen::new(u64::from(sent))).is_ok());
        sent += 1;
        assert!(effects.within_limit() && effects.interrupts() == sent && effects.promised() == count);
    }
    assert!(effects.emit_interrupt(worker, thread, RunGen::new(9)).is_err());
    assert!(effects.interrupts() == count && effects.promised() == count);
}

fn some_thread() -> ThreadId {
    let mut threads: Arena<kind::Thread, ()> = Arena::new(crate::InstanceId::new(1), 1);
    let thread = threads.insert(());
    kani::assume(thread.is_ok());
    thread.unwrap()
}

/// 二つの席を予約し、中断の要求 (実行 0 と 1) か普通の `Effect` かを任意に選んで出した `Effects`。
/// 返す二つの真偽は、それぞれの位置に中断の要求を出したか。
fn any_two_effects(worker: WorkerId) -> Option<(Effects, bool, bool)> {
    let mut effects = Effects::new(2).ok()?;
    assert!(effects.promise(2).is_ok());
    let thread = some_thread();
    let io = some_io();
    let first: bool = kani::any();
    let second: bool = kani::any();
    if first {
        assert!(effects.emit_interrupt(worker, thread, RunGen::new(0)).is_ok());
    } else {
        assert!(effects.emit(Effect::IoSubmit { io }).is_ok());
    }
    if second {
        assert!(effects.emit_interrupt(worker, thread, RunGen::new(1)).is_ok());
    } else {
        assert!(effects.emit(Effect::IoCancel { io }).is_ok());
    }
    // 普通の Effect は予約を一つ使い、中断の要求はスレッドの予約の席のまま数える。
    assert!(effects.interrupts() == u32::from(first) + u32::from(second));
    assert!(effects.promised() == u32::from(first) + u32::from(second));
    Some((effects, first, second))
}

/// 終わった実行への中断の要求を外すと、その実行への要求があったときだけ、キューが一つ短くなり、
/// キューの中の中断の要求の数が一つ減る。予約は変わらず、席の勘定は上限の中に残る。外した後に同じ実行を
/// もう一度外しても何も変わらない (その実行への要求はもうキューに無い) (台帳 FX-1、レビュー e1a4c2c §2.5)。
/// どの要素を外し、残りの順序を保つかは、キューの操作そのものを `a_queue_removes_only_the_first_match` が示す。
#[kani::proof]
#[kani::unwind(4)]
fn cancelling_an_interrupt_drops_only_that_request() {
    let Some((mut effects, first, second)) = any_two_effects(WorkerId::new(kani::any())) else { return };
    let target: u64 = kani::any();
    effects.cancel_interrupt(RunGen::new(target));
    let hit = (target == 0 && first) || (target == 1 && second);
    let left = if hit { 1 } else { 2 };
    assert!(effects.queued() == left);
    assert!(effects.interrupts() == u32::from(first) + u32::from(second) - u32::from(hit));
    assert!(effects.promised() == u32::from(first) + u32::from(second) && effects.within_limit());
}

/// 取り出した中断の要求は、キューの中の中断の要求の数だけを一つ減らし、席はスレッドの予約に残す。
/// 普通の `Effect` を取り出しても、中断の要求の数は変わらない (台帳 FX-1)。
#[kani::proof]
#[kani::unwind(4)]
fn polling_an_interrupt_keeps_its_seat() {
    let Some((mut effects, first, second)) = any_two_effects(WorkerId::new(kani::any())) else { return };
    let polled = effects.poll();
    assert!(polled.is_some());
    let promised = u32::from(first) + u32::from(second);
    assert!(effects.interrupts() == u32::from(second) && effects.promised() == promised && effects.within_limit());
    assert!(matches!(polled, Some(Effect::Interrupt { .. })) == first);
    let polled = effects.poll();
    assert!(matches!(polled, Some(Effect::Interrupt { .. })) == second);
    assert!(effects.poll().is_none());
    assert!(effects.interrupts() == 0 && effects.queued() == 0 && effects.promised() == promised && effects.within_limit());
}

/// キューから最初に条件を満たす要素だけを外し、残りの要素とその順序を変えず、確保しない。満たす要素が
/// 無ければ何も変えない (`Effects::cancel_interrupt` が使う操作)。
#[kani::proof]
#[kani::unwind(5)]
fn a_queue_removes_only_the_first_match() {
    let mut queue: Queue<u8> = Queue::new();
    if queue.reserve_total(3).is_err() {
        return;
    }
    let values: [u8; 3] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= 3);
    let mut at = 0usize;
    while at < len {
        assert!(queue.push_back_within(values[at]).is_ok());
        at += 1;
    }
    let capacity = queue.capacity();
    let target: u8 = kani::any();
    let found = values[..len].iter().position(|value| *value == target);
    assert!(queue.remove_first(|value| *value == target) == found.map(|_| target));
    assert!(queue.capacity() == capacity);
    let mut at = 0usize;
    while at < len {
        if Some(at) != found {
            assert!(queue.pop_front() == Some(values[at]));
        }
        at += 1;
    }
    assert!(queue.pop_front().is_none());
}

/// 世代 `first` から始まる Arena で、資源を作って取り除き、もう一つ作る。古い ID と新しい ID を返す。
fn recycled(first: NonZeroU32) -> (Arena<kind::Io, u8>, IoId, IoId) {
    let mut arena: Arena<kind::Io, u8> = Arena::starting_at(crate::InstanceId::new(1), 1, first);
    let made = arena.insert(1);
    kani::assume(made.is_ok());
    let old = made.unwrap();
    assert!(arena.remove(old) == Some(1));
    assert!(arena.get(old).is_none());
    let made = arena.insert(2);
    kani::assume(made.is_ok());
    let new = made.unwrap();
    (arena, old, new)
}

/// 取り除いた資源の ID は、スロットが再利用されても二度と解決しない (台帳 ID-1)。
/// 最初の世代は任意 (使い切る直前まで)。
#[kani::proof]
#[kani::unwind(3)]
fn a_removed_id_never_resolves_again() {
    let first: u32 = kani::any();
    kani::assume(first != 0 && first != u32::MAX);
    let (mut arena, old, new) = recycled(NonZeroU32::new(first).unwrap());
    assert!(new.slot() == old.slot() && new.generation() == first + 1);
    assert!(arena.get(old).is_none());
    assert!(arena.remove(old).is_none());
    assert!(arena.get(new) == Some(&2));
}

/// 世代を使い切ったスロットは退役し、古い ID と同じ値の ID は二度と作られない (台帳 ID-1)。
#[kani::proof]
#[kani::unwind(3)]
fn an_exhausted_slot_is_retired() {
    let (arena, old, new) = recycled(NonZeroU32::MAX);
    assert!(new.slot() != old.slot());
    assert!(arena.get(old).is_none());
    assert!(arena.get(new) == Some(&2));
}

/// 別の実行インスタンスが発行した ID は、スロットと世代が同じでも資源を指さない (台帳 ID-1)。
#[kani::proof]
#[kani::unwind(3)]
fn an_id_from_another_issuer_never_resolves() {
    let (here, there): (u64, u64) = (kani::any(), kani::any());
    kani::assume(here != there);
    let mut mine: Arena<kind::Io, u8> = Arena::new(crate::InstanceId::new(here), 1);
    let mut theirs: Arena<kind::Io, u8> = Arena::new(crate::InstanceId::new(there), 1);
    let (made, other) = (mine.insert(1), theirs.insert(2));
    kani::assume(made.is_ok() && other.is_ok());
    let (own, foreign) = (made.unwrap(), other.unwrap());
    assert!(own.slot() == foreign.slot() && own.generation() == foreign.generation());
    assert!(own != foreign);
    assert!(mine.get(foreign).is_none());
    assert!(mine.get_mut(foreign).is_none());
    assert!(mine.remove(foreign).is_none());
    assert!(mine.get(own) == Some(&1));
}

/// 受け付けた送信は通信路に収まる (台帳 IPC-1)。
///
/// メッセージの列では、受け付けるのは「長さが上限以下で、数が上限より少ない」ときだけで、丸ごと
/// 受け付ける。どのメッセージも長さの上限以下で、数が上限以下なら、中身は「数 × 長さの上限」(容量)
/// 以下である。この最後の掛け算は証明の中では計算していない (`Kernel::audit` が状態ごとに確かめる)。
/// 流れでは、受け付けた後の中身が容量以下であることを直接示す。
#[kani::proof]
fn an_admitted_send_fits_the_channel() {
    let framed: bool = kani::any();
    let (count, max_len, bytes): (u32, u32, u32) = (kani::any(), kani::any(), kani::any());
    let spec = if framed { ChannelSpec::messages(count).each_up_to(max_len) } else { ChannelSpec::stream(bytes) };
    // 数や容量が 0 の形と、中身とメッセージの記録の合計が u64 に収まらない形は作れない (レビュー 538391c §S1)。
    let records = u128::from(count) * u128::from(ChannelSpec::FRAME_BYTES);
    let fits = u128::from(count) * u128::from(max_len) + records <= u128::from(u64::MAX);
    assert!(spec.sizes().is_some() == if framed { count != 0 && fits } else { bytes != 0 });
    let (len, queued, frames, parcel): (u32, u64, u64, bool) = (kani::any(), kani::any(), kani::any(), kani::any());
    let capacity = u64::from(bytes);
    if framed {
        kani::assume(frames <= u64::from(count));
    } else {
        kani::assume(frames == 0 && queued <= capacity);
    }
    let admitted = spec.admit(len, queued, frames, parcel);
    if framed && len > max_len {
        assert!(admitted == Err(Refusal::MessageTooLong));
    } else if !framed && parcel {
        assert!(admitted == Err(Refusal::ParcelOnStream));
    } else {
        assert!(admitted.is_ok());
        match admitted.ok().flatten() {
            Some(take) if framed => assert!(take == len && len <= max_len && frames < u64::from(count)),
            Some(take) => {
                // 流れは、全部か、空きを埋めるぶん。
                assert!(u64::from(take) + queued <= capacity && queued < capacity);
                assert!(take == len || u64::from(take) + queued == capacity);
            }
            // 受け付けないのは、空きが無いときだけ。
            None => assert!(if framed { frames == u64::from(count) } else { queued == capacity }),
        }
    }
}

fn any_stop() -> Stop {
    match kani::any::<u8>() % 6 {
        0 => Stop::BudgetExhausted,
        1 => Stop::Yielded,
        2 => Stop::Interrupted,
        3 => Stop::Trap,
        4 => Stop::Fault(MemFault::new(GuestAddr::new(kani::any()), MemFaultKind::Unmapped)),
        _ => Stop::Exited(ExitCode::new(kani::any())),
    }
}

/// 止まった理由の扱い (台帳 RUN-1)。受理するかどうかと、受理した後のスレッドの行き先を、
/// 理由・中断の要求の有無・貸した量・実行した量・終了要求の全ての値について示す。
#[kani::proof]
fn a_stop_reason_is_accepted_only_when_it_fits() {
    let stop = any_stop();
    let interrupted: bool = kani::any();
    let (lent, consumed): (u64, u64) = (kani::any(), kani::any());
    let allowed = stop_allowed(stop, interrupted, Budget::new(lent), Budget::new(consumed));
    // 拒否するのは、実行量が残っているのに使い切ったと言う場合と、要求の無い中断に応じたと言う場合だけ。
    let budget_remains = matches!(stop, Stop::BudgetExhausted) && consumed < lent;
    let not_interrupted = matches!(stop, Stop::Interrupted) && !interrupted;
    assert!(allowed.is_err() == (budget_remains || not_interrupted));
    let kill: Option<ExitCode> = if kani::any() { Some(ExitCode::new(kani::any())) } else { None };
    let next = after_stop(stop, kill);
    // 実行中に受けた終了要求は、どの理由よりも先に効く。
    if let Some(code) = kill {
        assert!(next == Next::Exit(code));
    } else if let Stop::Exited(code) = stop {
        assert!(next == Next::Exit(code));
    } else {
        // 続きをそのまま実行できる理由だけが、実行待ちへ戻る。
        let resumable = matches!(stop, Stop::BudgetExhausted | Stop::Yielded | Stop::Interrupted);
        assert!(next == if resumable { Next::Requeue } else { Next::Service });
    }
}

/// 貸す順序は、どの二つの席にも必ず付き、回らない。だから実行待ちの列 (ヒープ) の先頭は
/// ただ一つに決まる。優先度が高い方が先で、同じなら先に実行待ちになった方が先である。
#[kani::proof]
fn the_lending_order_is_a_strict_total_order() {
    let a = (Priority::new(kani::any()), kani::any::<u64>());
    let b = (Priority::new(kani::any()), kani::any::<u64>());
    let c = (Priority::new(kani::any()), kani::any::<u64>());
    assert!(!lent_before(a, a));
    assert!(!(lent_before(a, b) && lent_before(b, a)));
    assert!(lent_before(a, b) || lent_before(b, a) || a == b);
    if lent_before(a, b) && lent_before(b, c) {
        assert!(lent_before(a, c));
    }
    if a.0 > b.0 {
        assert!(lent_before(a, b));
    }
    if a.0 == b.0 {
        assert!(lent_before(a, b) == (a.1 < b.1));
    }
}

/// 表の項目の照合 (変換したコードが行うもの) を、語の幅 `W` について確かめる。
///
/// 頁の先頭の番地と、頁の全体の位置が `W` に収まる項目について:
/// 許した側は、その頁の全てのアドレスで当たり、位置は「頁の位置 + 頁の中の位置」で、回り込まない。
/// 許していない側は、どのアドレスでも当たらない。別の頁のアドレスは、どちらの側でも当たらない。
fn a_tlb_entry_hits_exactly_its_page<W: TlbWord>() {
    let shift: u32 = kani::any();
    kani::assume(shift >= 1 && shift <= 63);
    let page = PageSize::new(1u64 << shift).unwrap();
    let addr: u64 = kani::any();
    let base = page_base(page, addr);
    let position: u64 = kani::any();
    // 揃っていない先頭の番地からは、表に載せる頁を作れない。
    let unaligned: u64 = kani::any();
    kani::assume(page_base(page, unaligned) != unaligned);
    assert!(TlbPage::<W>::new(page, unaligned, position).is_none());
    // 頁の全体の位置か先頭の番地が語に収まらなければ、作れない。収まれば作れる。
    let last = position.checked_add(page.bytes() - 1);
    let fits = W::narrow(base).is_some() && last.and_then(W::narrow).is_some();
    let made = TlbPage::<W>::new(page, base, position);
    assert!(made.is_some() == fits);
    let Some(span) = made else { return };
    let readable: bool = kani::any();
    let writable: bool = kani::any();
    let entry = TlbEntry::<W>::filled(span, readable, writable);
    let expected = Some(position + (addr - base));
    for (allowed, side) in [(readable, entry.read()), (writable, entry.write())] {
        let got = landing(page, side, entry.addend(), addr).map(W::widen);
        assert!(got == if allowed { expected } else { None });
        let other: u64 = kani::any();
        kani::assume(page_base(page, other) != base);
        assert!(landing(page, side, entry.addend(), other).is_none());
    }
    // 空の項目は、どのアドレスにも当たらない。
    let empty = TlbEntry::<W>::EMPTY;
    assert!(landing(page, empty.read(), empty.addend(), addr).is_none());
    assert!(landing(page, empty.write(), empty.addend(), addr).is_none());
}

/// 32 ビットの語 (Wasm32 の変換したコード) の項目は、埋めた頁にだけ、許した側でだけ当たる。
#[kani::proof]
fn a_tlb_entry_of_u32_hits_exactly_its_page() {
    a_tlb_entry_hits_exactly_its_page::<u32>();
}

/// 64 ビットの語の項目は、埋めた頁にだけ、許した側でだけ当たる。
#[kani::proof]
fn a_tlb_entry_of_u64_hits_exactly_its_page() {
    a_tlb_entry_hits_exactly_its_page::<u64>();
}

/// コードの頁は、バイトを含む粒度の区切りちょうど一つである。
///
/// 粒度 `g` について、`page_base(g, o)` は `o` を含み、`g` に揃っている。二つのバイトが同じ頁に
/// なるのは、同じ区切りの中にあるとき、そのときだけである。だから、粒度に揃った頁だけを載せる表と
/// コードの頁は、「同じバイトを含む」と「同じ頁である」が一致する (レビュー K2、`SoftTlb::fill`)。
#[kani::proof]
fn a_code_page_is_the_one_granule_that_holds_the_byte() {
    let shift: u32 = kani::any();
    kani::assume(shift >= 1 && shift <= 63);
    let granule = PageSize::new(1u64 << shift).unwrap();
    let offset: u64 = kani::any();
    let at = page_base(granule, offset);
    assert!(at <= offset && offset - at < granule.bytes());
    assert!(page_base(granule, at) == at);
    let other: u64 = kani::any();
    let same = page_base(granule, other) == at;
    assert!(same == (other >= at && other - at < granule.bytes()));
}

/// 数の上限は、数を増やして上限を超える操作だけを拒む。上限を今の数より下げても、同じか減らす操作は拒まない。
#[kani::proof]
fn a_ceiling_refuses_only_growth_past_it() {
    let limit: u64 = kani::any();
    let before: u64 = kani::any();
    let after: u64 = kani::any();
    let refused = Ceiling::of(limit).refuses(before, after);
    assert_eq!(refused, after > before && after > limit);
    if after <= before {
        assert!(!refused);
    }
    assert_eq!(Ceiling::of(limit).admit(before, after, Resource::Holdings).is_err(), refused);
}

/// 粒度の違う二つの頁は、同じバイトを一つでも含むとき、そのときだけ重なる。
#[kani::proof]
fn pages_of_any_granules_overlap_exactly_when_they_share_a_byte() {
    let first: u32 = kani::any();
    let second: u32 = kani::any();
    kani::assume(first >= 1 && first <= 40 && second >= 1 && second <= 40);
    let (one, two) = (PageSize::new(1u64 << first).unwrap(), PageSize::new(1u64 << second).unwrap());
    let mut arena: Arena<kind::Backing, ()> = Arena::new(crate::InstanceId::new(1), 1);
    let backing = arena.insert(());
    kani::assume(backing.is_ok());
    let backing = backing.unwrap();
    let (a, b): (u64, u64) = (kani::any(), kani::any());
    kani::assume(a < 1u64 << 48 && b < 1u64 << 48);
    let (left, right) = (CodePages::of(one).page_of(backing, crate::BackingOffset::new(a)), CodePages::of(two).page_of(backing, crate::BackingOffset::new(b)));
    let byte: u64 = kani::any();
    let inside = |page: &crate::BackingPage, at: u64| at >= page.offset().get() && at - page.offset().get() < page.granule().bytes();
    if inside(&left, byte) && inside(&right, byte) {
        assert!(left.overlaps(&right));
    }
    if left.overlaps(&right) {
        let shared = left.offset().get().max(right.offset().get());
        assert!(inside(&left, shared) && inside(&right, shared));
    }
    assert!(left.overlaps(&right) == right.overlaps(&left));
}

/// 待機の成立の判定 (台帳 WAIT-1)。対象 3 つまでの全ての数と、どちらの成立の条件についても、「どれか一つ」は数が
/// 1 以上の最初の対象の位置、「すべて」は対象が一つ以上あり全ての数が 1 以上のときだけ成立する。
#[kani::proof]
#[kani::unwind(5)]
fn a_wait_is_decided_by_the_counts_alone() {
    let counts: [u64; 3] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= 3);
    let mode = if kani::any() { WaitMode::Any } else { WaitMode::All };
    let shown = counts.get(..len).unwrap_or(&[]);
    let decided = crate::wait::decide(mode, shown.iter().map(|count| Ok(*count)));
    let first = shown.iter().position(|count| *count != 0);
    let expected = match mode {
        WaitMode::Any => first.and_then(|index| u32::try_from(index).ok()).map(|index| WaitOutcome::Signaled { index }),
        WaitMode::All => (len != 0 && shown.iter().all(|count| *count != 0)).then_some(WaitOutcome::AllSignaled),
    };
    assert!(decided == Ok(expected));
    // 数を読めない対象があれば、その失敗をそのまま返す。
    let broken = crate::wait::decide(mode, [Ok(1), Err(Error::Broken(Invariant::WaitOnce))]);
    assert!(broken == Err(Error::Broken(Invariant::WaitOnce)));
}

/// 証明する列の長さの上限 (足す項目の番号はこの値)。
const HEAP_MAX: usize = 4;

/// 証明の列の項目 (上位 8 ビットが順位、下位 8 ビットが持ち主の番号) の、持ち主の番号。
fn some_id(item: u16) -> usize {
    usize::from(item & 0xff)
}

/// 証明の列の項目: 順位 `rank` の、番号 `id` の持ち主。
fn some_item(rank: u8, id: usize) -> u16 {
    (u16::from(rank) << 8) | u16::try_from(id).unwrap_or(0xff)
}

/// 列がヒープの順序で、全ての項目の持ち主が覚えている位置がその項目の位置か。
fn some_heap_holds(items: &List<u16>, seats: &[usize; HEAP_MAX + 1]) -> bool {
    let mut at = 0usize;
    while at < items.len() {
        let Some(item) = items.get(at).copied() else { return false };
        if seats.get(some_id(item)) != Some(&at) {
            return false;
        }
        if let Some(parent) = at.checked_sub(1).map(|below| below >> 1)
            && items.get(parent).is_none_or(|parent| item < *parent)
        {
            return false;
        }
        at += 1;
    }
    true
}

/// 任意の並び (`len` 項目まで、順位は任意、番号は 0 から順に) の列。
fn some_list(len: usize, ranks: &[u8; HEAP_MAX + 1]) -> Option<List<u16>> {
    let mut items: List<u16> = List::new();
    if items.reserve_total(HEAP_MAX + 1).is_err() {
        return None;
    }
    let mut id = 0usize;
    while id < len {
        if items.push_within(some_item(ranks[id], id)).is_err() {
            return None;
        }
        id += 1;
    }
    Some(items)
}

/// ヒープの手順 (heap.rs) は、任意の並びを作り直すと、ヒープの順序になり、全ての持ち主が位置を知る
/// (期限の列をまとめて進めた後の並べ直し。台帳 TIME-1。自前レビュー 282563c §R9)。
#[kani::proof]
#[kani::unwind(6)]
fn rebuilding_puts_any_order_into_a_heap() {
    let ranks: [u8; HEAP_MAX + 1] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= HEAP_MAX);
    let Some(mut items) = some_list(len, &ranks) else { return };
    let mut seats = [usize::MAX; HEAP_MAX + 1];
    assert!(heap::rebuild(&mut items, &mut |item: u16, at| {
        seats[some_id(item)] = at;
        Ok(())
    })
    .is_ok());
    assert!(items.len() == len);
    assert!(some_heap_holds(&items, &seats));
}

/// 実行待ちの列と期限の列が使うヒープの手順 (heap.rs) は、ヒープの順序で全ての持ち主が位置を知っている列への
/// 一つの変更 (末尾へ足して並べる、ある項目の順位を変えて並べる、ある項目を外して埋めた位置を並べる) の後も、
/// ヒープの順序と位置の記録を保ち、外した項目だけが無くなる (台帳 RUN-2、TIME-1。自前レビュー 282563c §R9)。
/// 手順は項目の型によらず `Ordered::precedes` だけで比べるので、狭義の全順序を持つ小さな項目 (u16) で示す。
#[kani::proof]
#[kani::unwind(6)]
fn a_heap_keeps_its_order_and_every_seat() {
    let ranks: [u8; HEAP_MAX + 1] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= HEAP_MAX);
    let Some(mut items) = some_list(len, &ranks) else { return };
    // 項目 i が位置 i にあり、それがヒープの順序である列だけを始まりにする。
    let mut seats = [usize::MAX; HEAP_MAX + 1];
    let mut id = 0usize;
    while id < len {
        seats[id] = id;
        id += 1;
    }
    kani::assume(some_heap_holds(&items, &seats));
    let at: usize = kani::any();
    let change: u8 = kani::any();
    kani::assume(change < 3);
    let mut gone = None;
    let changed = match change {
        0 => {
            assert!(items.push_within(some_item(ranks[HEAP_MAX], HEAP_MAX)).is_ok());
            heap::place(&mut items, len, &mut |item: u16, at| {
                seats[some_id(item)] = at;
                Ok(())
            })
        }
        1 => {
            kani::assume(at < len);
            let Some(item) = items.get_mut(at) else { return };
            *item = some_item(ranks[HEAP_MAX], some_id(*item));
            heap::place(&mut items, at, &mut |item: u16, at| {
                seats[some_id(item)] = at;
                Ok(())
            })
        }
        _ => {
            kani::assume(at < len);
            let detached = heap::detach(&mut items, at);
            assert!(detached.is_ok());
            let Ok((item, refill)) = detached else { return };
            gone = Some(some_id(item));
            seats[some_id(item)] = usize::MAX;
            match refill {
                Some(refill) => heap::place(&mut items, refill, &mut |item: u16, at| {
                    seats[some_id(item)] = at;
                    Ok(())
                }),
                None => Ok(()),
            }
        }
    };
    assert!(changed.is_ok());
    assert!(some_heap_holds(&items, &seats));
    // 項目の数は、足せば一つ増え、外せば一つ減り、外した項目だけが無い。
    let expected = match change {
        0 => len + 1,
        1 => len,
        _ => len - 1,
    };
    assert!(items.len() == expected);
    let mut index = 0usize;
    while index < items.len() {
        assert!(items.get(index).is_some_and(|item| Some(some_id(*item)) != gone));
        index += 1;
    }
}

/// 数を包む型は、作った数をそのまま返す。周期は 0 の長さからは作れず、それ以外の長さからは作れてその長さを返す。
/// 記憶の失敗は、作ったときのアドレスと種類を返す。
#[kani::proof]
fn every_number_type_gives_back_what_it_was_made_from() {
    let wide: u64 = kani::any();
    let narrow: u32 = kani::any();
    let level: u8 = kani::any();
    let budget: Budget = Budget::new(wide);
    assert!(budget.get() == wide);
    let worker: WorkerId = WorkerId::new(narrow);
    assert!(worker.get() == narrow);
    let run: RunGen = RunGen::new(wide);
    assert!(run.get() == wide);
    let priority: Priority = Priority::new(level);
    assert!(priority.get() == level);
    let error: HostError = HostError::new(narrow);
    assert!(error.get() == narrow);
    let code: ExitCode = ExitCode::new(wide);
    assert!(code.get() == wide);
    let instance: InstanceId = InstanceId::new(wide);
    assert!(instance.get() == wide);
    let instant: Instant = Instant::from_nanos(wide);
    assert!(instant.nanos() == wide);
    let duration: Duration = Duration::from_nanos(wide);
    assert!(duration.nanos() == wide);
    let offset: LinearOffset = LinearOffset::new(wide);
    assert!(offset.get() == wide);
    match Period::new(duration) {
        Some(period) => {
            let period: Period = period;
            assert!(wide != 0 && period.get() == duration);
        }
        None => assert!(wide == 0),
    }
    let kind = match level % 3 {
        0 => MemFaultKind::Unmapped,
        1 => MemFaultKind::Reserved,
        _ => MemFaultKind::Denied,
    };
    let fault: MemFault = MemFault::new(GuestAddr::new(wide), kind);
    assert!(fault.addr() == GuestAddr::new(wide) && fault.kind() == kind);
}

/// 組み立てる値 (資源の仕様、通信路の仕様、I/O の繋ぎ先、完了の知らせ、権限) は、渡したものをそのまま返す。
/// 初めて発行した ID は、発行した実行インスタンスと、0 でない世代と、最初のスロットを持つ。
#[kani::proof]
fn builders_keep_what_they_were_given() {
    let (max, initial, count, len): (u64, u64, u32, u32) = (kani::any(), kani::any(), kani::any(), kani::any());
    let mode = if kani::any() { SignalMode::Keep } else { SignalMode::Consume };
    let spec: SignalSpec = SignalSpec::new(mode, max).starting_at(initial);
    assert!(spec.mode() == mode && spec.max() == max && spec.initial() == initial);
    let fresh: SignalSpec = SignalSpec::new(mode, max);
    assert!(fresh.initial() == 0);
    let messages: ChannelSpec = ChannelSpec::messages(count).each_up_to(len);
    assert!(messages.framing() == Framing::Messages { count, max_len: len });
    let stream: ChannelSpec = ChannelSpec::stream(len);
    assert!(stream.framing() == Framing::Stream { bytes: len });
    let issuer = InstanceId::new(kani::any());
    let mut objects: Arena<kind::Object, ()> = Arena::new(issuer, 2);
    let (Ok(first), Ok(second)) = (objects.insert(()), objects.insert(())) else { return };
    let first: Id<kind::Object> = first;
    assert!(first.issuer() == issuer && first.generation() != 0 && first.slot() == 0 && second.slot() == 1);
    let Some(generation) = core::num::NonZeroU32::new(second.generation()) else { return };
    assert!(Id::saved(second.slot(), generation, second.issuer()) == second);
    let links: IoLinks = IoLinks::NONE;
    assert!(links.target().is_none() && links.notify().is_none());
    let linked: IoLinks = IoLinks::NONE.with_target(first).with_notify(second);
    assert!(linked.target() == Some(first) && linked.notify() == Some(second));
    let io = some_io();
    let outcome = IoOutcome::Done { transferred: kani::any() };
    let completion: Completion = Completion::new(issuer, CompletionKind::Io { io, outcome });
    assert!(completion.instance() == issuer && completion.kind() == CompletionKind::Io { io, outcome });
    let granted: bool = kani::any();
    for access in [Access::Read, Access::Write, Access::Execute] {
        let prot: Prot = Prot::NONE.with_if(access, granted);
        assert!(prot.allows(access) == granted);
        assert!(prot == if granted { Prot::NONE.with(access) } else { Prot::NONE });
    }
}

/// 不変条件の識別子は変種ごとに異なり、破れを報せる `Violation` は渡した条件と説明をそのまま返す。
/// 条件が成り立てば何も報せない。
#[kani::proof]
#[kani::unwind(9)]
fn a_violation_names_its_invariant_and_each_code_once() {
    let first: usize = kani::any();
    let second: usize = kani::any();
    kani::assume(first < Invariant::ALL.len() && second < Invariant::ALL.len());
    let (one, other) = (Invariant::ALL[first], Invariant::ALL[second]);
    assert_eq!(one == other, first == second);
    assert_eq!(one.code().as_bytes() == other.code().as_bytes(), first == second);
    let holds: bool = kani::any();
    match crate::audit::ensure(holds, one, "説明") {
        Ok(()) => assert!(holds),
        Err(violation) => {
            let violation: crate::audit::Violation = violation;
            assert!(!holds);
            assert!(violation.invariant() == one && violation.detail().as_bytes() == "説明".as_bytes());
        }
    }
}

/// 権限の全ての形: 読み・書き・実行の許可の組に、書き込み時の複製 (書き込みを外す) と見張りを重ねたもの。
/// 権限の値は、この順に組み立てる公開の道からしか作れない。
fn any_prot() -> Prot {
    let mut prot = Prot::NONE.with_if(Access::Read, kani::any()).with_if(Access::Write, kani::any()).with_if(Access::Execute, kani::any());
    if kani::any() {
        prot = prot.copy_on_write();
    }
    if kani::any() {
        prot = prot.guarded();
    }
    prot
}

/// 権限の印 (見張り、書き込み時の複製) は名指したものだけを変える。見張りのある権限は何も許さず、書き込み時の
/// 複製は書き込みを許さない。どの組み立てでも、書き込みの許可と書き込み時の複製は同時に立たない。
#[kani::proof]
fn protection_modifiers_follow_their_rules() {
    let p = any_prot();
    let q = any_prot();
    let accesses = [Access::Read, Access::Write, Access::Execute];
    let open = p.unguarded();
    assert!(!(open.allows(Access::Write) && p.is_copy_on_write()));
    assert!(p.guarded().is_guarded() && !p.unguarded().is_guarded());
    assert!(p.guarded().unguarded() == open && p.unguarded().guarded() == p.guarded());
    assert!(p.guarded().is_copy_on_write() == p.is_copy_on_write());
    assert!(p.shows_code() == open.allows(Access::Execute) && p.guarded().shows_code() == p.shows_code());
    let copy = p.copy_on_write();
    assert!(copy.is_copy_on_write() && copy.is_guarded() == p.is_guarded() && !copy.unguarded().allows(Access::Write));
    let copied = p.copied();
    assert!(!copied.is_copy_on_write() && copied.is_guarded() == p.is_guarded());
    assert!(p.is_copy_on_write() || copied == p);
    assert!(!p.is_copy_on_write() || copied.unguarded().allows(Access::Write));
    for access in accesses {
        assert!(!p.guarded().allows(access));
        assert!(p.allows(access) == (!p.is_guarded() && open.allows(access)));
        if !matches!(access, Access::Write) {
            assert!(copy.unguarded().allows(access) == open.allows(access));
            assert!(copied.unguarded().allows(access) == open.allows(access));
        }
        let widened = p.with(access);
        assert!(widened.is_guarded() == p.is_guarded() && widened.unguarded().allows(access));
        assert!(!matches!(access, Access::Write) || !widened.is_copy_on_write());
        for other in accesses {
            assert!(!open.allows(other) || widened.unguarded().allows(other));
        }
    }
    let covered = accesses.iter().all(|access| !q.allows(*access) || p.allows(*access));
    assert!(p.covers(q) == covered);
}

/// 失敗の種類は権限だけで決まる: 見張りの下の権限 (書き込み時の複製の書き込みを含む) が許さなければ権限なし、
/// 許して見張りがあれば見張り、見張りが無ければ書き込み時の複製への書き込みは複製の失敗。
#[kani::proof]
fn a_fault_kind_follows_the_protection() {
    let prot = any_prot();
    for access in [Access::Read, Access::Write, Access::Execute] {
        let kind = fault_of(prot, access);
        assert!(kind.is_none() == prot.allows(access));
        let copying = prot.is_copy_on_write() && matches!(access, Access::Write);
        let reachable = prot.unguarded().allows(access) || copying;
        assert!((kind == Some(MemFaultKind::Denied)) == !reachable);
        assert!((kind == Some(MemFaultKind::Guarded)) == (reachable && prot.is_guarded()));
        assert!((kind == Some(MemFaultKind::CopyOnWrite)) == (!prot.is_guarded() && copying));
    }
}
