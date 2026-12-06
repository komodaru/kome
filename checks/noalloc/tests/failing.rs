//! 確保の失敗を実際に起こして、kome の操作の約束「確保の失敗も返す」「失敗は何も変えない」を通す
//! (自前レビュー 538391c §T1)。
//!
//! 操作ごとに、同じ状態から n = 0, 1, 2, … 回めの確保を失敗させて呼び、次を確かめる。
//!
//! - 確保を失敗させた呼び出しは、`Exhausted(HostMemory)` を返して状態を写しと等しく保つか、確保の
//!   要らない道で受理する。それ以外の拒否は誤りである。
//! - 失敗の後も監査 (`Kernel::audit`) が通る。
//! - 確保しないと分けた操作 ([`Alloc::Never`]) は、一度も確保しない。確保しうると分けた操作
//!   ([`Alloc::May`]) は、少なくとも一か所で確保を失敗させられる (分け方が古くなれば落ちる)。
//!
//! kome-testkit の `FRAMES` の全ての操作と、メモリの操作、写しと復元を並べる。並べ漏れは kome-lint の
//! alloc-failure-sweep が見つける。

use kome::{
    AddrWidth, BackingId, BackingOffset, Budget, ChannelCreated, ChannelSpec, Completion, CompletionKind, Deadline, End, Error,
    ExitCode, GuestAddr, GuestRange, InstanceId, Instant, Interruptible, IoId, IoLinks, IoOutcome, Kernel, Limits, MapSource,
    ObjectId, PageSize, Parcel, Priority, ProcessId, Prot, Quota, Resource, RunPermit, SignalMode, SignalOp, SignalSpec, Start,
    Stop, ThreadId, Timekeeper, TimerId, WaitMode, WorkerId,
};
use kome_noalloc::{Counting, fail_after, stop_failing};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const W0: WorkerId = WorkerId::new(0);
const W1: WorkerId = WorkerId::new(1);
const DONE: IoOutcome = IoOutcome::Done { transferred: 12 };
/// 世界が実体を見せる範囲の先頭と長さ (分割を繰り返せるよう 128 頁)。
const MAP_AT: u64 = 0x20000;
const MAPPED: u64 = 0x80000;
/// [`Alloc::Grows`] の操作を、確かめる一回の前に呼ぶ回数の上限。表は倍々に伸びるので、伸びる位置
/// (1, 2, 4, …, 32 個め) を全て通る。
const GROWS_WITHIN: u64 = 33;

/// 一つの操作を呼ぶための状態。どの操作も、ここから呼んで意味のある状態にしてある。
struct World {
    k: Kernel,
    /// `k` の時刻を進める権利。
    keeper: Timekeeper,
    p: ProcessId,
    q: ProcessId,
    /// 実行権を返して、サービスを待っているスレッド。
    serviced: ThreadId,
    /// 実行待ちのスレッド。
    ready: ThreadId,
    /// worker 1 で実行中のスレッドと、その実行権。
    running: ThreadId,
    permit: Option<RunPermit>,
    /// 期限つきで `objects[5]` を待っているスレッド。
    waiter: ThreadId,
    objects: Vec<ObjectId>,
    backing: BackingId,
    channel: ChannelCreated,
    timer: TimerId,
    armed: TimerId,
    prepared: IoId,
    issued: IoId,
    completed: IoId,
    /// 同じ操作を繰り返して呼ぶとき、何回めか ([`Alloc::Grows`])。
    calls: u64,
}

impl World {
    /// 何回めの呼び出しかを返して、数を一つ進める。
    fn next(&mut self) -> u64 {
        let nth = self.calls;
        self.calls = nth.saturating_add(1);
        nth
    }
}

fn page() -> PageSize {
    PageSize::new(0x1000).unwrap()
}

fn range(start: u64, len: u64) -> GuestRange {
    GuestRange::new(GuestAddr::new(start), len).unwrap()
}

/// 実行権を借りて、サービスを待つ状態で返したスレッドを作る。
fn serviced(k: &mut Kernel, p: ProcessId) -> ThreadId {
    let (thread, _) = k.create_thread(p, Start::Ready).unwrap();
    let permit = k.grant_thread(W0, thread).unwrap();
    k.relinquish(permit, Stop::Trap, Budget::new(0)).unwrap();
    thread
}

fn world() -> World {
    let (mut k, keeper) = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(2)).unwrap();
    let (p, _) = k.create_process(AddrWidth::Bits32, page()).unwrap();
    let (q, _) = k.create_process(AddrWidth::Bits32, page()).unwrap();
    let serviced_thread = serviced(&mut k, p);
    let waiter = serviced(&mut k, p);
    let objects: Vec<ObjectId> = (0..6).map(|_| k.create_object(p, SignalSpec::new(SignalMode::Consume, 1)).unwrap()).collect();
    k.continue_thread(waiter).unwrap();
    let permit = k.grant_thread(W0, waiter).unwrap();
    k.relinquish(permit, Stop::Trap, Budget::new(0)).unwrap();
    k.wait(waiter, &objects[5..6], WaitMode::Any, Deadline::At(Instant::from_nanos(50)), Interruptible::Yes).unwrap();
    let backing = k.create_backing(p, MAPPED).unwrap();
    let source = MapSource::Backing { backing, offset: BackingOffset::new(0) };
    k.map(p, range(MAP_AT, MAPPED), source, Prot::READ_WRITE).unwrap();
    let channel = k.create_channel(p, ChannelSpec::messages(4).each_up_to(16)).unwrap();
    k.send(p, channel.channel(), b"abc", Some(Parcel::Object(objects[4]))).unwrap();
    k.retain_channel(q, channel.channel(), End::Receive).unwrap();
    let timer = k.create_timer(p, objects[0]).unwrap();
    let armed = k.create_timer(p, objects[0]).unwrap();
    k.arm_timer(armed, Instant::from_nanos(100), None).unwrap();
    let prepared = k.prepare_io(p, IoLinks::NONE.with_notify(objects[3])).unwrap();
    let issued = k.prepare_io(p, IoLinks::NONE.with_notify(objects[3])).unwrap();
    k.issue_io(issued).unwrap();
    let completed = k.prepare_io(p, IoLinks::NONE.with_notify(objects[3])).unwrap();
    k.issue_io(completed).unwrap();
    k.complete(Completion::new(k.instance(), CompletionKind::Io { io: completed, outcome: DONE })).unwrap();
    let (ready, _) = k.create_thread(p, Start::Ready).unwrap();
    let (running, _) = k.create_thread(p, Start::Ready).unwrap();
    let permit = Some(k.grant_thread(W1, running).unwrap());
    k.audit().unwrap();
    World {
        k,
        keeper,
        p,
        q,
        serviced: serviced_thread,
        ready,
        running,
        permit,
        waiter,
        objects,
        backing,
        channel,
        timer,
        armed,
        prepared,
        issued,
        completed,
        calls: 0,
    }
}

/// 確保しうる操作か。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Alloc {
    /// 確保しうる。少なくとも一か所で確保を失敗させられなければならない。
    May,
    /// 表を伸ばすときだけ確保する。同じ操作を前もって 0 回から [`GROWS_WITHIN`] 回まで呼んだ状態の
    /// それぞれで試し、合わせて少なくとも一か所で確保を失敗させられなければならない。前もって呼ぶ
    /// 操作が拒まれた (上限に達した) ら、そこで止める。
    Grows,
    /// 確保しない (docs/memory.md の「確保しない」操作、または容量を先に取ってある操作)。
    Never,
}

type Op = fn(&mut World) -> Result<(), Error>;

/// 操作の名前 (kome の関数名で始める)、確保しうるか、呼び方。
const OPS: &[(&str, Alloc, Op)] = &[
    ("abandon_run", Alloc::Never, |w| {
        let run = w.permit.as_ref().unwrap().run();
        w.k.abandon_run(W1, run).map(|_| ())
    }),
    ("advance (期限と待機の期限を越える)", Alloc::Never, |w| w.keeper.advance(&mut w.k, Instant::from_nanos(200)).map(|_| ())),
    ("arm_timer", Alloc::Never, |w| w.k.arm_timer(w.timer, Instant::from_nanos(9), None)),
    ("cancel_io", Alloc::Never, |w| w.k.cancel_io(w.issued).map(|_| ())),
    ("code_pages", Alloc::Never, |w| w.k.code_pages(page()).map(|_| ())),
    ("complete", Alloc::Never, |w| w.k.complete(Completion::new(w.k.instance(), CompletionKind::Io { io: w.issued, outcome: DONE })).map(|_| ())),
    ("continue_thread", Alloc::Never, |w| w.k.continue_thread(w.serviced)),
    ("create_backing", Alloc::May, |w| w.k.create_backing(w.q, 0x1000).map(|_| ())),
    ("create_channel", Alloc::May, |w| w.k.create_channel(w.q, ChannelSpec::stream(64)).map(|_| ())),
    ("create_object", Alloc::May, |w| w.k.create_object(w.q, SignalSpec::new(SignalMode::Keep, 1)).map(|_| ())),
    ("create_process", Alloc::Grows, |w| w.k.create_process(AddrWidth::Bits32, page()).map(|_| ())),
    ("create_thread", Alloc::May, |w| w.k.create_thread(w.q, Start::Ready).map(|_| ())),
    ("create_timer", Alloc::Grows, |w| w.k.create_timer(w.p, w.objects[2]).map(|_| ())),
    ("disarm_timer", Alloc::Never, |w| w.k.disarm_timer(w.armed).map(|_| ())),
    ("drop_timer", Alloc::Never, |w| w.k.drop_timer(w.armed)),
    ("exit_process", Alloc::Never, |w| w.k.exit_process(w.p, ExitCode::new(1))),
    ("grant", Alloc::Never, |w| w.k.grant(W0).map(|_| ())),
    ("grant_thread", Alloc::Never, |w| w.k.grant_thread(W0, w.ready).map(|_| ())),
    ("interrupt_wait", Alloc::Never, |w| w.k.interrupt_wait(w.waiter)),
    ("issue_io", Alloc::Never, |w| w.k.issue_io(w.prepared)),
    ("poll_effect", Alloc::Never, |w| {
        w.k.poll_effect();
        Ok(())
    }),
    ("preempt_thread", Alloc::Never, |w| w.k.preempt_thread(w.running)),
    ("prepare_io", Alloc::Grows, |w| w.k.prepare_io(w.p, IoLinks::NONE.with_notify(w.objects[3])).map(|_| ())),
    ("publish_io", Alloc::Never, |w| w.k.publish_io(w.completed).map(|_| ())),
    ("receive (資源つき、別プロセスへ)", Alloc::May, |w| {
        let mut buffer = [0u8; 16];
        w.k.receive(w.q, w.channel.channel(), &mut buffer).map(|_| ())
    }),
    ("release_backing", Alloc::Never, |w| w.k.release_backing(w.p, w.backing)),
    ("release_channel", Alloc::Never, |w| w.k.release_channel(w.q, w.channel.channel(), End::Receive)),
    ("release_io", Alloc::Never, |w| w.k.release_io(w.prepared)),
    ("release_object", Alloc::Never, |w| w.k.release_object(w.p, w.objects[1])),
    ("relinquish", Alloc::Never, |w| {
        let permit = w.permit.take().unwrap();
        w.k.relinquish(permit, Stop::Yielded, Budget::new(0)).map(|_| ()).map_err(|refused| refused.error())
    }),
    ("retain_backing", Alloc::May, |w| w.k.retain_backing(w.q, w.backing)),
    ("retain_channel", Alloc::May, |w| w.k.retain_channel(w.q, w.channel.channel(), End::Send)),
    ("retain_object", Alloc::May, |w| w.k.retain_object(w.q, w.objects[1])),
    ("send (資源つき)", Alloc::Never, |w| w.k.send(w.p, w.channel.channel(), b"abc", Some(Parcel::Object(w.objects[2]))).map(|_| ())),
    ("set_priority", Alloc::Never, |w| w.k.set_priority(w.ready, Priority::new(7)).map(|_| ())),
    ("set_quota", Alloc::Never, |w| w.k.set_quota(w.q, Quota::UNLIMITED.with_threads(4)).map(|_| ())),
    ("signal (待機を起こす)", Alloc::Never, |w| w.k.signal(w.p, w.objects[5], SignalOp::Set(1)).map(|_| ())),
    ("suspend_thread", Alloc::Never, |w| w.k.suspend_thread(w.ready).map(|_| ())),
    ("terminate_thread", Alloc::Never, |w| w.k.terminate_thread(w.waiter, ExitCode::new(3))),
    ("unsuspend_thread (止めておいたスレッド)", Alloc::Never, |w| w.k.unsuspend_thread(w.ready).map(|_| ())),
    ("wait (5 対象、期限つき)", Alloc::May, |w| {
        let targets = [w.objects[0], w.objects[1], w.objects[2], w.objects[3], w.objects[5]];
        w.k.wait(w.serviced, &targets, WaitMode::All, Deadline::At(Instant::from_nanos(5)), Interruptible::Yes).map(|_| ())
    }),
    ("map", Alloc::Grows, |w| {
        let at = 0x100_0000 + w.next() * 0x2000;
        w.k.map(w.p, range(at, 0x1000), MapSource::Reserved, Prot::NONE).map(|_| ())
    }),
    ("unmap (分割)", Alloc::Grows, |w| {
        let at = MAP_AT + 0x1000 + w.next() * 0x2000;
        w.k.unmap(w.p, range(at, 0x1000)).map(|_| ())
    }),
    ("protect (分割)", Alloc::Grows, |w| {
        let at = MAP_AT + 0x1000 + w.next() * 0x2000;
        w.k.protect(w.p, range(at, 0x1000), Prot::READ).map(|_| ())
    }),
    ("snapshot", Alloc::May, |w| w.k.snapshot().map(|_| ())),
    ("restore (実行権を返した後)", Alloc::May, |w| w.k.snapshot().and_then(|snapshot| snapshot.restore(InstanceId::new(2))).map(|_| ())),
];

/// 操作の前に、確保を失敗させずに整える。名前で選ぶ (操作の表を関数の組にしないため)。
fn prepare(name: &str, w: &mut World) {
    if name.starts_with("restore") {
        // 写しから復元できるのは、実行権を貸しておらず、応答待ちの I/O が無いときである。
        let permit = w.permit.take().unwrap();
        w.k.relinquish(permit, Stop::Yielded, Budget::new(0)).unwrap();
        w.k.complete(Completion::new(w.k.instance(), CompletionKind::Io { io: w.issued, outcome: DONE })).unwrap();
        w.k.publish_io(w.issued).unwrap();
        w.k.publish_io(w.completed).unwrap();
    }
    if name.starts_with("unsuspend_thread") {
        w.k.suspend_thread(w.ready).unwrap();
    }
}

/// 一つの操作について、確保を失敗させる位置を前から順に全て試す。失敗させた位置の数と、見つけた誤り。
/// `before_calls` 回、同じ操作を失敗させずに呼んでから試す。前もって呼ぶ操作が拒まれれば `None`。
fn sweep(name: &str, op: Op, before_calls: u64) -> Option<(u32, Vec<String>)> {
    let mut problems = Vec::new();
    let mut injected = 0u32;
    for allowed in 0u64.. {
        let mut w = world();
        prepare(name, &mut w);
        for _ in 0..before_calls {
            op(&mut w).ok()?;
        }
        let before = w.k.snapshot().unwrap();
        let calls = w.calls;
        fail_after(allowed);
        let result = op(&mut w);
        let failed = stop_failing();
        if failed == 0 {
            // 前もって呼んだ分で上限に達した: 表を伸ばす位置はここまでで全て試した。
            if before_calls > 0 && matches!(result, Err(Error::Exhausted(resource)) if resource != Resource::HostMemory) {
                return None;
            }
            // `allowed` 回の確保で足りた: この操作の確保の位置は全て試した。
            if let Err(error) = result {
                problems.push(format!("{name}: 確保を失敗させずに {error:?} を返した (試験の状態が操作に合っていない)"));
            }
            break;
        }
        injected = injected.saturating_add(1);
        let same = w.k == before;
        match result {
            Err(Error::Exhausted(Resource::HostMemory)) if !same => {
                problems.push(format!("{name} ({calls} 回め): {allowed} 回めの確保の失敗で Exhausted(HostMemory) を返したが、状態が変わった"));
            }
            Err(Error::Exhausted(Resource::HostMemory)) | Ok(()) => {}
            Err(other) => problems.push(format!("{name} ({calls} 回め): {allowed} 回めの確保の失敗で {other:?} を返した (状態は{})", if same { "同じ" } else { "変わった" })),
        }
        if let Err(violation) = w.k.audit() {
            problems.push(format!("{name} ({calls} 回め): {allowed} 回めの確保の失敗の後、監査が {violation:?}"));
        }
    }
    Some((injected, problems))
}

#[test]
fn the_allocator_fails_exactly_after_the_allowed_count() {
    let (mut first, mut second, mut grown) = (Vec::<u8>::new(), Vec::<u8>::new(), vec![0u8; 1]);
    fail_after(1);
    let one = first.try_reserve(8);
    let two = second.try_reserve(8);
    let regrow = grown.try_reserve(64);
    let failed = stop_failing();
    assert!(one.is_ok(), "許した一回めの確保が失敗した");
    assert!(two.is_err() && regrow.is_err(), "許した回数の後の確保と再確保が成功した");
    assert_eq!(failed, 2);
    assert!(second.try_reserve(8).is_ok(), "失敗させるのをやめた後も失敗する");
}

#[test]
fn every_allocation_failure_is_reported_and_changes_nothing() {
    let mut all = Vec::new();
    for (name, alloc, op) in OPS {
        let rounds = if *alloc == Alloc::Grows { GROWS_WITHIN } else { 1 };
        let mut injected = 0u32;
        for before_calls in 0..rounds {
            let Some((found, problems)) = sweep(name, *op, before_calls) else {
                if before_calls == 0 {
                    all.push(format!("{name}: 整えた状態で呼べない"));
                }
                break;
            };
            injected = injected.saturating_add(found);
            all.extend(problems);
        }
        match alloc {
            Alloc::May | Alloc::Grows if injected == 0 => all.push(format!("{name}: 確保しうると分けたが、一度も確保しなかった")),
            Alloc::Never if injected > 0 => all.push(format!("{name}: 確保しないと分けたが、{injected} か所で確保した")),
            Alloc::May | Alloc::Grows | Alloc::Never => {}
        }
    }
    assert!(all.is_empty(), "{}", all.join("\n"));
}
