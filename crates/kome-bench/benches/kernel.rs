//! よく通る操作の一回あたりの時間。`cargo bench -p kome-bench`、絞り込みは `-- 名前の一部`。

use std::thread;

use kome::{
    Access, AddrWidth, BackingOffset, Budget, Contexts, Deadline, Effect, Error, Executor, ExitCode, GuestAddr,
    GuestRange, InstanceId, Instant, Interruptible, Kernel, Limits, LinearLayout, MapSource, ObjectId, PageSize, ProcessId, Prot, Ran,
    RunPermit, SignalMode, SignalOp, SignalSpec, SoftTlb, Start, Stop, Stopped, ThreadFate, ThreadId, Timekeeper, WaitMode, WaitStart,
    WorkerId, guest_read, guest_write_watched, run_once,
};
use kome_bench::{Allocations, Bench, must, some};
use kome_host_std::{Clock, FlatStore, Host, Personality};

const PAGE: u64 = 4096;
const W0: WorkerId = WorkerId::new(0);

fn kernel() -> (Kernel, Timekeeper, ProcessId) {
    let limits = Limits::DEFAULT.with_threads(2048).with_workers(4);
    let (mut kernel, keeper) = must(Kernel::new(InstanceId::new(1), limits));
    let (process, _) = must(kernel.create_process(AddrWidth::Bits64, some(PageSize::new(PAGE))));
    (kernel, keeper, process)
}

fn range(page: u64, pages: u64) -> GuestRange {
    some(GuestRange::new(GuestAddr::new(page.saturating_mul(PAGE)), pages.saturating_mul(PAGE)))
}

/// 何もせずに譲る実行器。
struct Yielder;

impl Executor for Yielder {
    type Context = u64;

    fn run(&mut self, permit: &RunPermit, context: &mut u64) -> Stopped {
        *context = context.wrapping_add(1);
        Stopped::new(Stop::Yielded, permit.budget())
    }
}

fn scheduling(bench: &Bench) {
    let (mut k, _, p) = kernel();
    must(k.create_thread(p, Start::Ready));
    bench.measure("実行権を借りて返す", || {
        let permit = some(must(k.grant(W0)));
        must(k.relinquish(permit, Stop::Yielded, Budget::new(0)).map_err(|refused| refused.error()))
    });
    // 実行待ちが多くても、貸す相手は列の先頭から選ぶ。
    for waiting in [16u64, 1024] {
        let (mut k, _, p) = kernel();
        for _ in 0..waiting {
            must(k.create_thread(p, Start::Ready));
        }
        bench.measure(&format!("実行権を借りて返す (実行待ち {waiting} 本)"), || {
            let permit = some(must(k.grant(W0)));
            must(k.relinquish(permit, Stop::Yielded, Budget::new(0)).map_err(|refused| refused.error()))
        });
    }
    for threads in [1u64, 64, 1024] {
        let (mut k, _, p) = kernel();
        let mut contexts = Contexts::new(&k);
        for _ in 0..threads {
            let (thread, _) = must(k.create_thread(p, Start::Ready));
            must(contexts.insert(&k, thread, 0));
        }
        bench.measure(&format!("文脈つきで一回実行する (スレッド {threads} 本)"), || {
            some(must(run_once(&mut k, W0, &mut Yielder, &mut contexts)))
        });
    }
}

fn waiting(bench: &Bench) {
    let (mut k, _, p) = kernel();
    let (thread, _) = must(k.create_thread(p, Start::Ready));
    let object = must(k.create_object(p, SignalSpec::new(SignalMode::Consume, 1)));
    let permit = some(must(k.grant(W0)));
    must(k.relinquish(permit, Stop::Trap, Budget::new(0)).map_err(|refused| refused.error()));
    bench.measure("待機を始めて通知で起こす", || {
        let started = must(k.wait(thread, &[object], WaitMode::Any, Deadline::Never, Interruptible::No));
        assert_eq!(started, WaitStart::Blocked);
        must(k.signal(p, object, SignalOp::Add(1)));
        some(k.poll_effect())
    });
}

/// 一つの資源を待つスレッドが多いとき。通知一回で全員が起きる手数は、待機者の数に比例しなければならない
/// (二乗にならない)。一回の測定で、全員が待機を始め、通知一回で起き、数を戻す。
fn crowded_wait(bench: &Bench) {
    const WAITERS: usize = 1024;
    let (mut k, _, p) = kernel();
    let gate = must(k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)));
    let waiters: Vec<ThreadId> = (0..WAITERS).map(|_| parked(&mut k, p)).collect();
    bench.measure("待機者 1024 本を通知一回で起こす", || wake_all(&mut k, p, &[gate], &waiters));
}

/// 「すべて」で 64 個の資源を待つスレッドが 255 本いて、最後の資源だけが数 0 のまま残るとき (自前レビュー
/// e1d5472 §P2)。先頭の資源の数を 1 と 0 で切り替えるたびに、待機ごとに 64 個の対象を見直すと、手数が
/// 待機者の数と対象の数の積になる。一回の測定で、先頭の資源の数を 1 にして 0 に戻す (誰も起きない)。
fn waiting_for_all(bench: &Bench) {
    const WAITERS: usize = 255;
    const TARGETS: usize = 64;
    let (mut k, _, p) = kernel();
    let targets: Vec<ObjectId> = (0..TARGETS)
        .map(|at| {
            let object = must(k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)));
            if at != 0 && at != TARGETS - 1 {
                must(k.signal(p, object, SignalOp::Set(1)));
            }
            object
        })
        .collect();
    for _ in 0..WAITERS {
        let thread = parked(&mut k, p);
        assert_eq!(must(k.wait(thread, &targets, WaitMode::All, Deadline::Never, Interruptible::No)), WaitStart::Blocked);
    }
    let first = some(targets.first().copied());
    bench.measure("「すべて」で 64 個を待つ 255 本がいる資源の数を 1 にして 0 に戻す", || {
        must(k.signal(p, first, SignalOp::Set(1)));
        must(k.signal(p, first, SignalOp::Set(0)));
        assert!(k.poll_effect().is_none(), "最後の資源が数 0 のままなのに待機が成立した");
    });
}

/// 待機を始めずに実行権を返したスレッドを一本作る。
fn parked(k: &mut Kernel, p: ProcessId) -> ThreadId {
    let (thread, _) = must(k.create_thread(p, Start::Ready));
    let permit = some(must(k.grant(W0)));
    must(k.relinquish(permit, Stop::Trap, Budget::new(0)).map_err(|refused| refused.error()));
    thread
}

/// `waiters` の全員が `targets` (先頭は `gate`) を「どれか」で待ち、`gate` の通知一回で全員が起き、数を 0 に戻す。
fn wake_all(k: &mut Kernel, p: ProcessId, targets: &[ObjectId], waiters: &[ThreadId]) {
    let gate = some(targets.first().copied());
    for thread in waiters {
        let started = must(k.wait(*thread, targets, WaitMode::Any, Deadline::Never, Interruptible::No));
        assert_eq!(started, WaitStart::Blocked);
    }
    must(k.signal(p, gate, SignalOp::Set(1)));
    let mut woken = 0usize;
    while k.poll_effect().is_some() {
        woken = woken.saturating_add(1);
    }
    assert_eq!(woken, waiters.len());
    must(k.signal(p, gate, SignalOp::Set(0)));
}

/// 成立しない「すべて」の待機が先頭に残り、その後ろの「どれか」の待機だけが通知一回で起きるとき
/// (レビュー 40582d5 §4)。先頭の待機を残したまま後ろを起こすたびに先頭から探し直すと、手数が待機者の数の
/// 二乗になる。一回の測定で、後ろの 1024 本が待機を始め、通知一回で起き、数を戻す。先頭の 1024 本は
/// 測定の前に登録したまま残る。
fn mixed_wait(bench: &Bench) {
    blocked_ahead(bench, "待機者 2048 本の前半が成立しないまま後半を通知一回で起こす", [0, 1], &[0]);
}

/// 成立しない「すべて」の待機 WaitAll([z, y]) が z の待機列の先頭に残り、後ろの WaitAny([x, z]) が x の
/// 通知一回で起きるとき (レビュー 3d324ba §3)。起きた待機を z の列から一本ずつ探して外すと、毎回先頭の
/// 成立しない待機を通り、手数が待機者の数の二乗になる。
fn shared_wait(bench: &Bench) {
    blocked_ahead(bench, "待機者 2048 本の前半が成立しないまま、同じ資源も待つ後半を通知一回で起こす", [2, 1], &[0, 2]);
}

/// 資源 x・y・z (番号 0・1・2) を作り、前半の 1024 本が `ahead` を「すべて」で待って残る。一回の測定で、後半の
/// 1024 本が `behind` (先頭は x) を「どれか」で待ち始め、x の通知一回で起き、数を戻す。
fn blocked_ahead(bench: &Bench, name: &str, ahead: [usize; 2], behind: &[usize]) {
    const HALF: usize = 1024;
    let (mut k, _, p) = kernel();
    let objects = [0; 3].map(|_| must(k.create_object(p, SignalSpec::new(SignalMode::Keep, 1))));
    let blocked: Vec<ThreadId> = (0..HALF).map(|_| parked(&mut k, p)).collect();
    let woken: Vec<ThreadId> = (0..HALF).map(|_| parked(&mut k, p)).collect();
    let ahead = ahead.map(|at| objects[at]);
    for thread in &blocked {
        assert_eq!(must(k.wait(*thread, &ahead, WaitMode::All, Deadline::Never, Interruptible::No)), WaitStart::Blocked);
    }
    let behind: Vec<ObjectId> = behind.iter().map(|at| objects[*at]).collect();
    bench.measure(name, || wake_all(&mut k, p, &behind, &woken));
}

fn channels(bench: &Bench) {
    let (mut k, _, p) = kernel();
    let made = must(k.create_channel(p, kome::ChannelSpec::messages(16).each_up_to(256)));
    let (message, mut buffer) = ([7u8; 64], [0u8; 256]);
    bench.measure("64 バイトのメッセージを送って受け取る", || {
        must(k.send(p, made.channel(), &message, None));
        let received = must(k.receive(p, made.channel(), &mut buffer));
        while k.poll_effect().is_some() {}
        received
    });
}

fn memory(bench: &Bench) {
    let (mut k, _, p) = kernel();
    let backing = must(k.create_backing(p, 256 * PAGE));
    // 隣り合う範囲がまとまらないように、権限を交互に変える。
    for page in 0..128u64 {
        let prot = if page % 2 == 0 { Prot::READ } else { Prot::READ_WRITE };
        let source = MapSource::Backing { backing, offset: BackingOffset::new(page.saturating_mul(PAGE)) };
        must(k.map(p, range(page.saturating_add(16), 1), source, prot));
    }
    let wanted = range(16 + 77, 1);
    bench.measure("アドレスを引く (マッピング 128 個)", || must(must(k.translate(p, wanted, Access::Read))));
    let source = MapSource::Backing { backing, offset: BackingOffset::new(0) };
    let fresh = range(1024, 4);
    bench.measure("マッピングを置いて外す (マッピング 128 個)", || {
        must(k.map(p, fresh, source, Prot::READ_WRITE));
        must(k.unmap(p, fresh))
    });
    let mut store = FlatStore::new();
    must(store.create(backing, 256 * PAGE));
    // 写し先を 64 バイトずつ 64 通りにずらしながら読む。写し元と写し先の番地の差の 4096 での余りが小さいと、
    // CPU によって写しが二倍ほど遅い (4K の別名)。写し先が一か所だと、その差がプロセスごとの番地の配置で決まり、
    // CI の時間の判定がまれに落ちた (2026-12-04、AMD EPYC 9V74 の 9 回のうち 1 回が記録の 2.2 倍)。64 通りを巡ると、
    // どの配置でも遅い位置にちょうど 1 回当たり、測る時間が配置によらない。
    let mut buffer = vec![0u8; 2 * 4096];
    let mut shift = 0usize;
    let start = GuestAddr::new((16 + 76) * PAGE + 100);
    bench.measure("ゲストのアドレスで 4096 バイト読む (二つのマッピングをまたぐ)", || {
        shift = shift.wrapping_add(64) % 4096;
        must(guest_read(&k, &store, p, start, some(buffer.get_mut(shift..shift.saturating_add(4096)))))
    });
    // 速い経路: 同じアドレス空間の一バイトを、表に当てて読む。外れた項目を埋める。
    let mut layout = LinearLayout::new(1024 * PAGE, some(PageSize::new(PAGE)));
    must(layout.place(backing, 256 * PAGE));
    let code = must(k.code_pages(some(PageSize::new(PAGE))));
    let mut tlb: SoftTlb<u32> = must(SoftTlb::new(p, some(PageSize::new(PAGE)), 1024));
    // 一回の照合は 1 ns ほどで、単独では測定の粒度に近い。別々の頁の 64 バイトをまとめて測る。
    let hits: Vec<GuestAddr> = (0..64u64).map(|page| GuestAddr::new((16 + page) * PAGE + 100 + page)).collect();
    for hit in &hits {
        must(tlb.fill(&k, &layout, &code, *hit, Access::Read));
    }
    bench.measure("表に当たる 64 バイトの位置を得る (速い経路)", || {
        let mut sum = 0u64;
        for hit in &hits {
            sum = sum.wrapping_add(some(tlb.probe(std::hint::black_box(*hit), Access::Read)).get());
        }
        sum
    });
    let miss = GuestAddr::new((16 + 77) * PAGE + 100);
    bench.measure("表の項目を埋める (マッピング 128 個)", || must(tlb.fill(&k, &layout, &code, miss, Access::Read)));
    // 台帳に実体が多いとき。表を埋めるたびに実体の置き場所を引くので、実体の数に比例してはならない。
    let mut crowded = LinearLayout::new(2048 * PAGE, some(PageSize::new(PAGE)));
    for _ in 0..1023 {
        let other = must(k.create_backing(p, PAGE));
        must(crowded.place(other, PAGE));
    }
    must(crowded.place(backing, 256 * PAGE));
    bench.measure("表の項目を埋める (台帳に実体 1024 個)", || must(tlb.fill(&k, &crowded, &code, miss, Access::Read)));
}

/// `timer` を次の時刻に仕掛け、そこまで進めて一度だけ通知させ、通知先の数を戻す。
fn fire_next(k: &mut Kernel, keeper: &mut Timekeeper, p: ProcessId, timer: kome::TimerId, object: ObjectId, now: &mut u64) {
    *now = now.saturating_add(1);
    must(k.arm_timer(timer, Instant::from_nanos(*now), None));
    let advanced = must(keeper.advance(k, Instant::from_nanos(*now)));
    assert!(!advanced.more() && advanced.fired() == 1);
    while k.poll_effect().is_some() {}
    must(k.signal(p, object, SignalOp::Set(0)));
}

fn timers(bench: &Bench) {
    let (mut k, mut keeper, p) = kernel();
    let object = must(k.create_object(p, SignalSpec::new(SignalMode::Keep, u64::MAX)));
    let timer = must(k.create_timer(p, object));
    let mut now = 0u64;
    bench.measure("タイマを仕掛けて期限まで進める", || fire_next(&mut k, &mut keeper, p, timer, object, &mut now));
}

/// 同じ時刻・同じ周期の周期タイマ 2 つを、百万周期先まで一度に進める。誰も起こさないタイマはまとめて
/// 進むので、列から取り出すのは 2 つだけで、手数は過ぎた周期の数によらない (レビュー 3d324ba §4。まとめないと、
/// 互いが次の境界になって百万回ずつ取り出した)。
fn shared_period_timers(bench: &Bench) {
    let limits = Limits::DEFAULT.with_min_period(kome::Period::MIN);
    let (mut k, mut keeper) = must(Kernel::new(InstanceId::new(1), limits));
    let (p, _) = must(k.create_process(AddrWidth::Bits64, some(PageSize::new(PAGE))));
    let objects = [0, 1].map(|_| must(k.create_object(p, SignalSpec::new(SignalMode::Keep, u64::MAX))));
    let timers = objects.map(|object| must(k.create_timer(p, object)));
    const PERIODS: u64 = 1_000_000;
    let mut now = 0u64;
    bench.measure("同じ時刻・同じ周期のタイマ 2 つを百万周期先まで一度に進める", || {
        let start = now.saturating_add(1);
        for timer in timers {
            must(k.arm_timer(timer, Instant::from_nanos(start), Some(kome::Period::MIN)));
        }
        now = start.saturating_add(PERIODS);
        let advanced = must(keeper.advance(&mut k, Instant::from_nanos(now)));
        assert!(!advanced.more() && advanced.taken() == 2, "過ぎた周期の数だけ取り出した: {advanced:?}");
    });
    // 位相が半周期ずれていても、取り出すのは 2 つだけである (自前レビュー e1d5472 §P1。互いの次の期限が境界に
    // なって、百万回ずつ取り出していた)。
    let two = kome::Period::new(kome::Duration::from_nanos(2));
    bench.measure("位相のずれた周期タイマ 2 つを百万周期先まで一度に進める", || {
        let start = now.saturating_add(2);
        for (timer, shift) in timers.into_iter().zip([0u64, 1]) {
            must(k.arm_timer(timer, Instant::from_nanos(start.saturating_add(shift)), two));
        }
        now = start.saturating_add(PERIODS.saturating_mul(2));
        let advanced = must(keeper.advance(&mut k, Instant::from_nanos(now)));
        assert!(!advanced.more() && advanced.taken() == 2, "過ぎた周期の数だけ取り出した: {advanced:?}");
    });
}

/// 上限の近くまで使ったときの大きさ。小さな表だけを測ると、大きさに比例して遅くなる退行が判定に
/// 掛からない (自前レビュー 538391c P1・P3・P4、T4)。
const CROWD: u64 = 4096;

/// 上限を `CROWD` の倍まで広げたカーネル。
fn roomy() -> (Kernel, Timekeeper, ProcessId) {
    let room = some(u32::try_from(CROWD.saturating_mul(2)).ok());
    let limits = Limits::DEFAULT.with_timers(room).with_mappings(room).with_objects(room);
    let (mut kernel, keeper) = must(Kernel::new(InstanceId::new(1), limits));
    let (process, _) = must(kernel.create_process(AddrWidth::Bits64, some(PageSize::new(PAGE))));
    (kernel, keeper, process)
}

/// 期限の列に遠い期限が `CROWD` 個あるとき。仕掛けて進める手数も、仕掛け直す手数も、列の長さの対数で
/// なければならない (整列済みの列では、入れるたびの詰め直しと外すたびの探索が比例していた)。
fn crowded_timers(bench: &Bench) {
    let (mut k, mut keeper, p) = roomy();
    let object = must(k.create_object(p, SignalSpec::new(SignalMode::Keep, u64::MAX)));
    let far = Instant::from_nanos(u64::MAX / 2);
    let parked: Vec<_> = (0..CROWD).map(|_| must(k.create_timer(p, object))).collect();
    for (nth, timer) in (0u64..).zip(&parked) {
        must(k.arm_timer(*timer, some(far.checked_add(kome::Duration::from_nanos(nth))), None));
    }
    let timer = must(k.create_timer(p, object));
    let mut now = 0u64;
    bench.measure("タイマを仕掛けて期限まで進める (遠い期限 4096 個)", || fire_next(&mut k, &mut keeper, p, timer, object, &mut now));
    let middle = parked[parked.len() / 2];
    let mut flip = 0u64;
    bench.measure("列の中ほどのタイマを仕掛け直す (遠い期限 4096 個)", || {
        flip ^= 1;
        must(k.arm_timer(middle, some(far.checked_add(kome::Duration::from_nanos(CROWD / 2 + flip * CROWD))), None))
    });
    // 最後に測る: まとめて進めると列の全体を並べ直すので、先に測ると、上の「列の中ほど」の測定の列の形が変わる
    // (CI で、一つ前のコミットとの比が 1.5 倍になった)。
    // 遅れた周期タイマが 2 つあると、まとめて進めるために列の全体を一度見る。その手数は列の長さに比例し、
    // 過ぎた周期の数によらない (自前レビュー e1d5472 §P1)。
    let lagging = [0, 1].map(|_| must(k.create_timer(p, object)));
    let period = Limits::DEFAULT.min_period();
    let step = period.get().nanos();
    bench.measure("遅れた周期タイマ 2 つを千周期ぶん追いつかせる (遠い期限 4096 個)", || {
        let start = now.saturating_add(1);
        for (timer, shift) in lagging.into_iter().zip([0u64, step / 2]) {
            must(k.arm_timer(timer, Instant::from_nanos(start.saturating_add(shift)), Some(period)));
        }
        now = start.saturating_add(step.saturating_mul(1_000));
        let advanced = must(keeper.advance(&mut k, Instant::from_nanos(now)));
        assert!(!advanced.more(), "一度で追いつかなかった: {advanced:?}");
        for timer in lagging {
            must(k.disarm_timer(timer));
        }
    });
}

/// 実体を `CROWD` 個のマッピングで、権限を交互に変えて見せる (隣り合う範囲がまとまらないように)。
fn crowded_space(k: &mut Kernel, p: ProcessId) -> kome::BackingId {
    let backing = must(k.create_backing(p, (CROWD + 16) * PAGE));
    for page in 0..CROWD {
        let prot = if page % 2 == 0 { Prot::READ } else { Prot::READ_WRITE };
        let source = MapSource::Backing { backing, offset: BackingOffset::new(page.saturating_mul(PAGE)) };
        must(k.map(p, range(page.saturating_add(16), 1), source, prot));
    }
    backing
}

/// 捨てさせた範囲を数えるだけのコードの置き場 (数えるのは、捨てさせる呼び出しを最適化で消させないため)。
#[derive(Default)]
struct Dropped(u64);

impl kome::CodeCache for Dropped {
    fn invalidate(&mut self, _process: ProcessId, _range: GuestRange) {
        self.0 = self.0.wrapping_add(1);
    }

    fn forget(&mut self, _process: ProcessId) {
        self.0 = self.0.wrapping_add(1);
    }
}

/// マッピングが `CROWD` 個あるとき。先頭へ置いて外すのは、整列済みの表の後ろをずらす分だけ表の大きさに
/// 比例する (確保に失敗しうる表で、上限が 4096 なので受け入れている。比例の傾きが変われば判定が落ちる)。
/// ずらす写しは一度に 1 KiB まで (一度の大きな写しは、CPU によって十倍遅い。docs/bench.md)。
/// 監視つきの書き込みは、実行できる見え方が無ければ表を探さない。
fn crowded_memory(bench: &Bench) {
    let (mut k, _, p) = roomy();
    let backing = crowded_space(&mut k, p);
    let source = MapSource::Backing { backing, offset: BackingOffset::new(0) };
    let head = range(0, 4);
    bench.measure("マッピングを置いて外す (先頭へ、マッピング 4096 個)", || {
        must(k.map(p, head, source, Prot::READ_WRITE));
        must(k.unmap(p, head))
    });
    let mut store = FlatStore::new();
    must(store.create(backing, (CROWD + 16) * PAGE));
    let data = [5u8; 2048];
    let start = GuestAddr::new((16 + 77) * PAGE + 100);
    let mut code = Dropped::default();
    bench.measure("監視つきで一つのマッピングへ 2048 バイト書く (実行できる見え方なし、マッピング 4096 個)", || {
        must(guest_write_watched(&k, &mut store, &mut code, p, start, &data))
    });
    // 同じ実体を一か所だけ実行できる権限で別名に見せる。書くたびに、その見え方を探してコードを捨てさせる。
    let alias = MapSource::Backing { backing, offset: BackingOffset::new(77 * PAGE) };
    must(k.map(p, range(CROWD + 64, 2), alias, Prot::READ_EXECUTE));
    bench.measure("監視つきで一つのマッピングへ 2048 バイト書く (実行できる別名 1 個、マッピング 4097 個)", || {
        must(guest_write_watched(&k, &mut store, &mut code, p, start, &data))
    });
}

fn snapshots(bench: &Bench) {
    let (mut k, _, p) = kernel();
    for _ in 0..64 {
        must(k.create_thread(p, Start::Ready));
    }
    let mut instance = 1u64;
    bench.measure("写しを取って復元する (スレッド 64 本)", || {
        instance = instance.saturating_add(1);
        must(must(k.snapshot()).restore(InstanceId::new(instance))).0
    });
}

/// あと何回譲るかを数える実行器。使い切ったら終了する。
struct Countdown;

impl Executor for Countdown {
    type Context = u64;

    fn run(&mut self, permit: &RunPermit, left: &mut u64) -> Stopped {
        match left.checked_sub(1) {
            Some(rest) => {
                *left = rest;
                Stopped::new(Stop::Yielded, permit.budget())
            }
            None => Stopped::new(Stop::Exited(ExitCode::new(0)), permit.budget()),
        }
    }
}

/// プロセスの終了だけを見る Personality。
#[derive(Default)]
struct Quiet {
    done: bool,
}

impl Personality<u64> for Quiet {
    fn stopped(&mut self, kernel: &mut Kernel, _contexts: &mut Contexts<u64>, ran: &Ran) -> Result<(), Error> {
        match ran.fate() {
            ThreadFate::Servicing => kernel.continue_thread(ran.thread()),
            ThreadFate::Ready | ThreadFate::Exited(_) => Ok(()),
        }
    }

    fn effect(&mut self, _kernel: &mut Kernel, effect: Effect) -> Result<(), Error> {
        if let Effect::ProcessExited { .. } = effect {
            self.done = true;
        }
        Ok(())
    }

    fn finished(&self) -> bool {
        self.done
    }
}

/// `workers` 個の worker が、`threads` 本のスレッドを合わせて `yields` 回譲らせて終了させる。
fn host_run(workers: u32, threads: u64, yields: u64) {
    let (mut k, keeper, p) = kernel();
    let made: Vec<ThreadId> = (0..threads).map(|_| must(k.create_thread(p, Start::Ready)).0).collect();
    let host: Host<u64, Quiet> = Host::new(k, keeper, Quiet::default(), Clock::manual(Instant::from_nanos(0)));
    must(host.with(|state| {
        for thread in &made {
            must(state.contexts.insert(&state.kernel, *thread, yields / threads));
        }
    }));
    thread::scope(|scope| {
        for worker in 0..workers {
            let host = host.clone();
            scope.spawn(move || must(host.work(WorkerId::new(worker), &mut Countdown)));
        }
    });
    must(host.with(|state| assert!(state.personality().done && state.contexts.is_empty())));
}

fn hosts(bench: &Bench) {
    for (workers, threads) in [(1u32, 1u64), (4, 4), (4, 64)] {
        let name = format!("参照ホストで一回譲る (worker {workers} 個、スレッド {threads} 本)");
        bench.measure_whole(&name, 200_000, |yields| host_run(workers, threads, yields.max(threads)));
    }
}

/// 確保を数える (`--counts`)。数えていない間は、システムのアロケータへ渡すだけである。
#[global_allocator]
static COUNTING: kome_noalloc::Counting = kome_noalloc::Counting;

fn main() {
    let bench = Bench::from_args(Allocations { enter: kome_noalloc::enter, leave: kome_noalloc::leave, count: kome_noalloc::count });
    scheduling(&bench);
    waiting(&bench);
    crowded_wait(&bench);
    waiting_for_all(&bench);
    channels(&bench);
    memory(&bench);
    timers(&bench);
    shared_period_timers(&bench);
    crowded_timers(&bench);
    crowded_memory(&bench);
    snapshots(&bench);
    hosts(&bench);
    // 2048 本の待機者の状態を作って捨てると、C ライブラリの確保器の状態が変わり、後の測定 (写しを取って
    // 復元する) の確保が二倍ほど遅くなる (2026-12-02 の CI で 50 倍の比が 165 倍。手元でも、この測定を後ろへ回すと戻ることを確かめた)。他の測定を乱さないよう最後に測る。
    mixed_wait(&bench);
    shared_wait(&bench);
    if let Err(why) = bench.finish() {
        eprintln!("kome-bench: {why}");
        std::process::exit(1);
    }
}
