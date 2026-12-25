//! TLA+ のモデルと実装の突き合わせ。
//!
//! TLC が書き出したモデルの状態グラフ (全ての状態と遷移) を読み、実際の `Kernel` を同じ操作で
//! 動かして得た状態と遷移の集合が、それと一致することを確かめる。
//!
//! - 実装が行う遷移は、全てモデルにある (実装がモデルに無い動きをしない)。
//! - モデルの遷移は、全て実装が行う (モデルが実装に無い動きを仮定していない)。
//!
//! モデルの変数と実装の値の対応は、各モデルの `state` を作る所に書いてある。一覧は
//! docs/tla-conformance.md。確かめ方の限界もそこに書く: モデルの一つの状態につき、
//! 実装の状態は最初に辿り着いた一つだけを代表として調べる。
//!
//! 状態グラフは scripts/ci/tla.sh が作り、`KOME_TLA_DUMPS` でその場所を渡す。渡されなければ
//! 何も確かめない (tla.sh は、確かめた行が出たことまで見る)。

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Debug;
use std::{eprintln, format, println};

use crate::kernel::{Due, DueEntry};
use crate::thread::Run;
use crate::*;

/// モデルの状態グラフ。状態は、変数ごとの行を名前順に並べた文章で表す。
struct Graph {
    initial: String,
    ids: BTreeMap<String, u32>,
    edges: BTreeSet<(u32, u32)>,
}

/// TLC の `-dump dot` の出力を読む。同じ状態への遷移 (何も変えない歩み) は捨てる。
fn read_graph(text: &str) -> Graph {
    let mut by_hash: BTreeMap<&str, u32> = BTreeMap::new();
    let mut ids = BTreeMap::new();
    let mut initial = None;
    let mut raw_edges = Vec::new();
    for line in text.lines() {
        let Some((head, rest)) = line.split_once(' ') else { continue };
        if !head.trim_start_matches('-').bytes().all(|b| b.is_ascii_digit()) || head.is_empty() {
            continue;
        }
        if let Some(rest) = rest.strip_prefix("-> ") {
            let (to, _) = rest.split_once(' ').unwrap();
            raw_edges.push((head, to));
        } else if let Some(rest) = rest.strip_prefix("[label=\"") {
            let (label, tail) = rest.rsplit_once('"').unwrap();
            let state = normalize(label);
            let id = u32::try_from(ids.len()).unwrap();
            assert!(ids.insert(state.clone(), id).is_none(), "同じ状態が二度ある: {state}");
            by_hash.insert(head, id);
            if tail.contains("style = filled") {
                assert!(initial.replace(state).is_none(), "初期状態が二つある");
            }
        }
    }
    let edges = raw_edges.iter().map(|(from, to)| (by_hash[from], by_hash[to])).filter(|(from, to)| from != to).collect();
    Graph { initial: initial.expect("初期状態が無い"), ids, edges }
}

/// dot のラベルを、変数ごとの行を名前順に並べた文章へ直す。
fn normalize(label: &str) -> String {
    let mut plain = String::new();
    let mut chars = label.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            plain.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => plain.push('\n'),
            Some(other) => plain.push(other),
            None => panic!("ラベルが \\ で終わっている: {label}"),
        }
    }
    // 長い値は、TLC が字下げして複数の行に折る。変数の区切りは行頭の `/\`。
    let mut lines: Vec<String> = plain.split("\n/\\ ").map(|line| squeeze(line.strip_prefix("/\\ ").unwrap_or(line))).collect();
    lines.sort_unstable();
    lines.join("\n")
}

/// 空白を全て取る。値の折り方と詰め方の違いを消す (文字列の値に空白は無い)。
fn squeeze(line: &str) -> String {
    line.chars().filter(|c| !c.is_whitespace()).collect()
}

/// 変数ごとの行から、状態を表す文章を作る。
fn state_text(lines: Vec<String>) -> String {
    let mut lines: Vec<String> = lines.iter().map(|line| squeeze(line)).collect();
    lines.sort_unstable();
    lines.join("\n")
}

/// モデル値 t1, t2, ... を定義域とする関数の、TLC の書き方。
fn per_thread<T>(values: &[T], show: impl Fn(&T) -> String) -> String {
    let cells: Vec<String> = values.iter().zip(1..).map(|(value, n)| format!("t{n} :> {}", show(value))).collect();
    format!("({})", cells.join(" @@ "))
}

fn truth(value: bool) -> &'static str {
    if value { "TRUE" } else { "FALSE" }
}

fn quoted(name: &str) -> String {
    format!("\"{name}\"")
}

/// 実装を、モデルと同じ操作で動かすもの。
trait Driven {
    type Op: Copy + Debug;
    /// モデルの名前 (状態グラフのファイル名)。
    const NAME: &'static str;
    /// 試す操作の全て。
    fn ops() -> Vec<Self::Op>;
    /// 初期状態から `path` を順に行い、最後の状態を返す。最後の操作を実装が受け付けなければ `None`。
    /// 途中の操作は、前に受け付けた操作の列なので、必ず受け付ける。
    fn run(path: &[Self::Op]) -> Option<String>;
}

/// 実装を初期状態から幅優先で動かして、状態と遷移を集める。モデルに無い状態や遷移に
/// 出会ったら、そこまでの操作の列を添えて止まる。
fn explore<D: Driven>(model: &Graph) -> Result<BTreeSet<(u32, u32)>, String> {
    let start = D::run(&[]).ok_or("初期状態を作れない")?;
    if start != model.initial {
        return Err(format!("初期状態が違う\n実装:\n{start}\nモデル:\n{}", model.initial));
    }
    let ops = D::ops();
    let mut seen = BTreeSet::new();
    let mut edges = BTreeSet::new();
    let mut queue = VecDeque::new();
    let first = model.ids[&start];
    seen.insert(first);
    queue.push_back((first, Vec::new()));
    while let Some((from, path)) = queue.pop_front() {
        for op in &ops {
            let mut longer = path.clone();
            longer.push(*op);
            let Some(next) = D::run(&longer) else { continue };
            let Some(to) = model.ids.get(&next).copied() else {
                return Err(format!("実装が、モデルに無い状態へ進んだ\n操作: {longer:?}\n状態:\n{next}"));
            };
            if to == from {
                continue;
            }
            if !model.edges.contains(&(from, to)) {
                return Err(format!("実装が、モデルに無い遷移をした\n操作: {longer:?}\n行き先:\n{next}"));
            }
            edges.insert((from, to));
            if seen.insert(to) {
                queue.push_back((to, longer));
            }
        }
    }
    Ok(edges)
}

/// モデルの遷移で、実装が行わなかったもの。
fn never_taken(model: &Graph, taken: &BTreeSet<(u32, u32)>) -> Result<(), String> {
    let missing: Vec<&(u32, u32)> = model.edges.difference(taken).collect();
    let Some((from, to)) = missing.first() else { return Ok(()) };
    let name = |id: u32| model.ids.iter().find(|(_, at)| **at == id).map(|(state, _)| state.as_str()).unwrap_or("?");
    Err(format!(
        "モデルの遷移のうち {} 個を、実装が行わない。最初の一つ:\n{}\n  から\n{}",
        missing.len(),
        name(*from),
        name(*to)
    ))
}

/// 一つのモデルを突き合わせる。状態グラフの場所が渡されていなければ何もしない。
fn conform<D: Driven>() {
    let Some(dir) = std::env::var_os("KOME_TLA_DUMPS") else {
        eprintln!("KOME_TLA_DUMPS が無いので、{} の突き合わせは走らせない (scripts/ci/tla.sh が走らせる)", D::NAME);
        return;
    };
    let path = std::path::Path::new(&dir).join(format!("{}.dot", D::NAME));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let model = read_graph(&text);
    let taken = explore::<D>(&model).unwrap_or_else(|why| panic!("{}: {why}", D::NAME));
    never_taken(&model, &taken).unwrap_or_else(|why| panic!("{}: {why}", D::NAME));
    assert_eq!(taken, model.edges);
    // この突き合わせが違いを見分けることの確認: モデルの遷移を一つ足しても、一つ抜いても、
    // 行き先を一つ変えても、一致しなくなる。
    let (from, to) = *model.edges.iter().next().expect("遷移が一つも無い");
    let mut fewer = read_graph(&text);
    fewer.edges.remove(&(from, to));
    assert!(explore::<D>(&fewer).is_err(), "モデルから遷移を一つ抜いても通った");
    let mut more = read_graph(&text);
    let absent = (0..u32::try_from(model.ids.len()).unwrap())
        .map(|other| (from, other))
        .find(|edge| edge.0 != edge.1 && !model.edges.contains(edge))
        .expect("最初の状態が全ての状態へ進む");
    more.edges.insert(absent);
    assert!(never_taken(&more, &taken).is_err(), "モデルに遷移を一つ足しても通った");
    println!("conform {}: 状態 {} 個、遷移 {} 個が一致した", D::NAME, model.ids.len(), model.edges.len());
}

const PAGE: u64 = 0x1000;
const CODE: ExitCode = ExitCode::new(7);
const DONE: IoOutcome = IoOutcome::Done { transferred: 12 };

fn kernel(workers: u32) -> Kernel {
    Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(workers)).unwrap().0
}

fn process(k: &mut Kernel) -> ProcessId {
    k.create_process(AddrWidth::Bits32, PageSize::new(PAGE).unwrap()).unwrap().0
}

/// スレッドを `N` 個作る。
fn threads<const N: usize>(k: &mut Kernel, p: ProcessId) -> [ThreadId; N] {
    [(); N].map(|()| k.create_thread(p, Start::Ready).unwrap().0)
}

/// 実行待ちの先頭のスレッドを一度実行させ、サービス中にする。
fn trap(k: &mut Kernel) -> ThreadId {
    let permit = k.grant(WorkerId::new(0)).unwrap().unwrap();
    let thread = permit.thread();
    assert_eq!(k.relinquish(permit, Stop::Trap, Budget::new(1)).unwrap(), ThreadFate::Servicing);
    thread
}

fn drain(k: &mut Kernel) -> Vec<Effect> {
    // 覗いた先頭と取り出したものは同じで、取り出すたびに残りの数が一つ減る。
    core::iter::from_fn(|| {
        let (pending, head) = (k.pending_effects(), k.peek_effect(0));
        let polled = k.poll_effect();
        assert_eq!(head, polled, "覗いた先頭と取り出した Effect が違う");
        assert_eq!(k.pending_effects(), pending.saturating_sub(1), "取り出しても残りの数が一つ減らない");
        polled
    })
    .collect()
}

/// 数え直して確かめ (audit)、公開の照会を内部の表と照らし、写しを取って別の実行インスタンスへ戻せることを確かめる。
/// どの突き合わせも、実装の状態をモデルの状態へ写す前に、全ての状態でこれを通す。
fn audited(k: &Kernel) {
    k.audit().unwrap();
    let census: Census = k.census();
    let counted = [census.processes(), census.threads(), census.objects(), census.backings(), census.timers(), census.ios(), census.channels()];
    let tables = [k.processes.len(), k.threads.len(), k.objects.len(), k.backings.len(), k.timers.len(), k.ios.len(), k.channels.len()];
    assert_eq!(counted, tables, "資源の数え (census) が表の数と違う");
    assert_eq!(k.now(), k.now);
    assert_eq!(k.next_deadline(), k.due.iter().map(|entry| entry.at).min(), "最も近い期限が、期限の列の最小と違う");
    // 列の先頭は (時刻, 登録順) が最も小さい項目で、どの項目もそれより先ではない。
    let first: Option<DueEntry> = k.due_first();
    assert_eq!(first.map(|entry| (entry.at, entry.seq)), k.due.iter().map(|entry| (entry.at, entry.seq)).min(), "期限の列の先頭が、最も早い期限でない");
    if let Some(first) = first {
        assert!(k.due.iter().all(|entry| !entry.before(&first)), "期限の列の先頭より先の項目がある");
    }
    assert_eq!(*k.limits(), k.limits);
    survives_a_save(k);
    let snapshot: Snapshot = k.snapshot().unwrap();
    assert_eq!(snapshot.instance(), k.instance());
    assert!(k.changed_fields(&snapshot).iter().all(|(_, changed)| !changed), "写しを取っただけで、写しと違う欄がある");
    let other = InstanceId::new(k.instance().get().checked_add(1).unwrap());
    match snapshot.restore(other) {
        Ok(restored) => {
            let (mut copy, keeper) = restored;
            let mut keeper: Timekeeper = keeper;
            assert_eq!((copy.instance(), keeper.instance()), (other, other));
            assert_eq!((copy.census(), copy.now(), copy.next_deadline()), (census, k.now(), k.next_deadline()));
            copy.audit().unwrap();
            // 戻した状態を、その権利で今の時刻へ進める。今の時刻以前の期限が無ければ何も起きない。
            let due = k.due.iter().any(|entry| entry.at <= k.now);
            let now = copy.now();
            let first: Advanced = keeper.advance(&mut copy, now).unwrap();
            assert!(due || (first.fired() == 0 && first.taken() == 0 && !first.more()), "期限の無い状態を進めて何かが起きた: {first:?}");
            let mut last = first;
            while last.more() {
                last = keeper.advance(&mut copy, now).unwrap();
            }
            assert_eq!((last.reached(), copy.now()), (now, now), "残りの無くなるまで進めても、今の時刻に着かない: {last:?}");
            copy.audit().unwrap();
            once_matches_grant(&snapshot, other);
        }
        Err(Error::Refused(Refusal::PermitsLent)) => assert_ne!(k.running_count(), 0, "実行権を貸していないのに、貸していると断った"),
        Err(Error::Refused(Refusal::IoInFlight)) => assert!(k.ios.iter().any(|(_, io)| io.state.awaits_host()), "応答待ちの I/O が無いのに、あると断った"),
        Err(other) => panic!("写しを戻すのが {other:?} で失敗した"),
    }
}

/// 実行権を貸していない状態は、書き出して読み込むと、発行元の識別の他は全ての欄が同じ状態になる。
/// 応答待ちの I/O があってもよい。
fn survives_a_save(k: &Kernel) {
    match k.save() {
        Ok(saved) => {
            let saved: Saved = saved;
            let other = InstanceId::new(k.instance().get().checked_add(1).unwrap());
            let (loaded, keeper) = Kernel::load(saved.as_bytes(), other).unwrap();
            assert_eq!(keeper.instance(), other);
            assert_eq!(loaded, k.duplicate(k.lineage.succeeded_by(other).unwrap()).unwrap(), "読み込んだ状態が、保存した状態と違う");
        }
        Err(Error::Refused(Refusal::PermitsLent)) => assert_ne!(k.running_count(), 0, "実行権を貸していないのに、貸していると断った"),
        Err(other) => panic!("書き出しが {other:?} で失敗した"),
    }
}

/// 譲って止まる実行器。渡された文脈がそのスレッドのものであることを確かめる。
struct Yield;

impl Executor for Yield {
    type Context = u32;

    fn run(&mut self, permit: &RunPermit, context: &mut u32) -> Stopped {
        assert_eq!(*context, permit.thread().slot(), "実行器に渡された文脈が、そのスレッドのものでない");
        stopped_for(permit, Back::Yielded)
    }
}

/// 一度に実行する口 (`run_once`) は、貸して (`grant`) 譲りで返す (`relinquish`) のと同じ状態へ着く。同じ写しから
/// 戻した二つの `Kernel` で比べる。文脈は置き場へ戻る。
fn once_matches_grant(snapshot: &Snapshot, instance: InstanceId) {
    let (mut once, _) = snapshot.restore(instance).unwrap();
    let (mut raw, _) = snapshot.restore(instance).unwrap();
    let mut contexts: Contexts<u32> = Contexts::new(&once);
    let threads: Vec<ThreadId> = once.threads.iter().map(|(thread, _)| thread).collect();
    for thread in &threads {
        assert_eq!(contexts.insert(&once, *thread, thread.slot()), Ok(None));
    }
    let worker = WorkerId::new(0);
    let ran: Option<Ran> = run_once(&mut once, worker, &mut Yield, &mut contexts).unwrap();
    match (ran, raw.grant(worker).unwrap()) {
        (None, None) => {}
        (Some(ran), Some(permit)) => {
            assert_eq!(ran.thread(), permit.thread(), "一度に実行した口と、貸す口で、選んだスレッドが違う");
            let stopped = stopped_for(&permit, Back::Yielded);
            raw.relinquish(permit, stopped.stop(), stopped.consumed()).unwrap();
        }
        (ran, granted) => panic!("一度に実行した口は {ran:?}、貸す口は {granted:?}"),
    }
    assert_eq!(contexts.len(), threads.len(), "譲って止まったのに、文脈が置き場へ戻らない");
    let reached = raw.snapshot().unwrap();
    assert!(once.changed_fields(&reached).iter().all(|(_, changed)| !changed), "一度に実行した口と、貸して返す口で、着いた状態が違う");
    once.audit().unwrap();
}

/// 操作を受け付けたか。拒否と、もう無い相手への操作は「その動きは無い」で、他の失敗は試験の誤りである。
fn taken(result: Result<(), Error>) -> bool {
    match result {
        Ok(()) => true,
        Err(Error::Refused(_) | Error::Stale(_)) => false,
        Err(other) => panic!("操作が {other:?} で失敗した"),
    }
}

/// 実行権を返す理由。
#[derive(Clone, Copy, Debug)]
enum Back {
    Yielded,
    BudgetExhausted,
    Interrupted,
    Trap,
    Exited,
}

/// 終了しない筋書きで試す、返す理由の全て。
const BACKS: [Back; 4] = [Back::Yielded, Back::BudgetExhausted, Back::Interrupted, Back::Trap];

/// 実行権を返す理由 `back` で止まった実行の結果。
fn stopped_for(permit: &RunPermit, back: Back) -> Stopped {
    match back {
        Back::Yielded => Stopped::new(Stop::Yielded, Budget::new(1)),
        Back::BudgetExhausted => Stopped::new(Stop::BudgetExhausted, permit.budget()),
        Back::Interrupted => Stopped::new(Stop::Interrupted, Budget::new(1)),
        Back::Trap => Stopped::new(Stop::Trap, Budget::new(1)),
        Back::Exited => Stopped::new(Stop::Exited(CODE), Budget::new(1)),
    }
}

/// 実行権を、この理由で返す。受理したかを返す。拒否されるのは、要求していない中断に応じたと
/// 言ったときだけである。
fn give_back(k: &mut Kernel, permit: RunPermit, back: Back) -> bool {
    let stopped = stopped_for(&permit, back);
    let thread = permit.thread();
    match k.relinquish(permit, stopped.stop(), stopped.consumed()) {
        Ok(_) => true,
        Err(refused) => {
            let refused: NotRelinquished = refused;
            assert_eq!(refused.error(), Error::Refused(Refusal::NotInterrupted), "実行権を返すのが失敗した");
            // 拒んだときは、受け取った実行権をそのまま返す。
            assert_eq!(refused.into_permit().map(|permit| permit.thread()), Some(thread), "拒んだ実行権が返らない");
            false
        }
    }
}

// ---- WaitRace ----

const OBJECTS: [&str; 2] = ["a", "b"];
const ORDERS: [&[usize]; 4] = [&[0], &[1], &[0, 1], &[1, 0]];
/// tla/WaitRace.cfg の MaxSignals。モデルが探索を有限にするための上限で、実装の上限ではない。
const MAX_SIGNALS: u64 = 2;

#[derive(Clone, Copy, Debug)]
enum WaitOp {
    /// スレッドが、`ORDERS` の一つを対象の列として待機を始める。
    Wait(usize, usize, WaitMode),
    /// 資源の数を一つ増やす。
    Signal(usize),
    /// スレッドの待機の期限が来る。
    Timeout(usize),
}

struct WaitRace;

impl Driven for WaitRace {
    type Op = WaitOp;
    const NAME: &'static str = "WaitRace";

    fn ops() -> Vec<WaitOp> {
        let mut ops = Vec::new();
        for thread in 0..3 {
            for order in 0..ORDERS.len() {
                ops.push(WaitOp::Wait(thread, order, WaitMode::Any));
                ops.push(WaitOp::Wait(thread, order, WaitMode::All));
            }
            ops.push(WaitOp::Timeout(thread));
        }
        ops.extend([WaitOp::Signal(0), WaitOp::Signal(1)]);
        ops
    }

    fn run(path: &[WaitOp]) -> Option<String> {
        let mut k = kernel(1);
        let p = process(&mut k);
        let made: [ThreadId; 3] = threads(&mut k, p);
        for thread in made {
            assert_eq!(trap(&mut k), thread);
        }
        let objects = [(); 2].map(|()| k.create_object(p, SignalSpec::new(SignalMode::Consume, 2)).unwrap());
        // 期限は待機を始めるときに決まる。どの待機の期限も、どの順でも来られるように、この列の中で
        // k 番目に期限が来るスレッドの期限を時刻 k にしておく。時刻は期限が来るときにだけ進める。
        let mut deadline = [None; 3];
        for (op, nth) in path.iter().filter(|op| matches!(op, WaitOp::Timeout(_))).zip(1u64..) {
            if let WaitOp::Timeout(thread) = op {
                deadline[*thread].get_or_insert(nth);
            }
        }
        let mut sent = [0u64; 2];
        let mut want: [Option<(usize, WaitMode)>; 3] = [None; 3];
        let mut queue: Vec<usize> = Vec::new();
        let mut outcomes = [0u32; 3];
        let mut took = [[false; 2]; 3];
        let mut timeouts = 0u64;
        let mut settle = |at: usize, outcome: WaitOutcome, want: &[Option<(usize, WaitMode)>; 3], queue: &mut Vec<usize>| {
            let (order, _) = want[at].unwrap();
            outcomes[at] = outcomes[at].checked_add(1).unwrap();
            queue.retain(|waiting| *waiting != at);
            match outcome {
                WaitOutcome::Signaled { index } => took[at][ORDERS[order][usize::try_from(index).unwrap()]] = true,
                WaitOutcome::AllSignaled => ORDERS[order].iter().for_each(|object| took[at][*object] = true),
                WaitOutcome::TimedOut => {}
                WaitOutcome::Interrupted => panic!("中断していない待機が中断で終わった"),
            }
        };
        for (op, last) in path.iter().zip((1..=path.len()).rev().map(|left| left == 1)) {
            let accepted = match *op {
                WaitOp::Wait(at, order, mode) => {
                    if want[at].is_some() {
                        false
                    } else {
                        want[at] = Some((order, mode));
                        let targets: Vec<ObjectId> = ORDERS[order].iter().map(|object| objects[*object]).collect();
                        let until = deadline[at].map_or(Deadline::Never, |nth| Deadline::At(Instant::from_nanos(nth)));
                        match k.wait(made[at], &targets, mode, until, Interruptible::No).unwrap() {
                            WaitStart::Done(outcome) => settle(at, outcome, &want, &mut queue),
                            WaitStart::Blocked => queue.push(at),
                        }
                        true
                    }
                }
                WaitOp::Signal(object) => {
                    sent[object] < MAX_SIGNALS && {
                        match k.signal(p, objects[object], SignalOp::Add(1)) {
                            Ok(_) => {
                                sent[object] = sent[object].checked_add(1).unwrap();
                                true
                            }
                            Err(Error::Refused(_)) => false,
                            Err(other) => panic!("通知が {other:?} で失敗した"),
                        }
                    }
                }
                WaitOp::Timeout(at) => {
                    want[at].is_some() && {
                        timeouts = timeouts.checked_add(1).unwrap();
                        assert!(!k.advance(Instant::from_nanos(timeouts)).unwrap().more());
                        true
                    }
                }
            };
            if !accepted {
                assert!(last, "受け付けたはずの操作を、やり直したら受け付けなかった: {path:?}");
                return None;
            }
            for effect in drain(&mut k) {
                let Effect::WaitDone { thread, outcome } = effect else { panic!("待機の結果ではない Effect: {effect:?}") };
                let at = made.iter().position(|known| *known == thread).unwrap();
                settle(at, outcome, &want, &mut queue);
            }
        }
        audited(&k);
        // モデルの queue と want は、実装の待機列と待機の内容そのものである。
        for (object, id) in objects.iter().enumerate() {
            let waiters: Vec<usize> = queue
                .iter()
                .copied()
                .filter(|at| want[*at].is_some_and(|(order, _)| ORDERS[order].contains(&object)))
                .collect();
            let listed: Vec<usize> = k.objects.get(*id).unwrap().waiters.iter().map(|w| made.iter().position(|t| t == w).unwrap()).collect();
            assert_eq!(listed, waiters, "資源 {} の待機列が、登録順と違う", OBJECTS[object]);
        }
        let phase: Vec<&str> = (0..3)
            .map(|at| match &k.threads.get(made[at]).unwrap().run {
                Run::Blocked(wait) => {
                    let (order, mode) = want[at].unwrap();
                    let targets: Vec<ObjectId> = ORDERS[order].iter().map(|object| objects[*object]).collect();
                    assert_eq!((wait.targets.as_slice(), wait.mode), (targets.as_slice(), mode));
                    assert!(queue.contains(&at));
                    "waiting"
                }
                Run::Servicing => {
                    assert!(!queue.contains(&at));
                    if want[at].is_some() { "done" } else { "idle" }
                }
                Run::Ready | Run::Running { .. } => panic!("待機の筋書きに無い状態"),
            })
            .collect();
        let counts = objects.map(|object| k.observe().signal_count(object).unwrap());
        let names = |picked: &[usize]| picked.iter().map(|object| quoted(OBJECTS[*object])).collect::<Vec<_>>().join(", ");
        Some(state_text(vec![
            format!("count = [a |-> {}, b |-> {}]", counts[0], counts[1]),
            format!("sent = [a |-> {}, b |-> {}]", sent[0], sent[1]),
            format!("phase = {}", per_thread(&phase, |name| quoted(name))),
            format!(
                "want = {}",
                per_thread(&want, |want| match want {
                    None => "<<<<>>, \"Any\">>".to_owned(),
                    Some((order, mode)) => format!("<<<<{}>>, \"{mode:?}\">>", names(ORDERS[*order])),
                })
            ),
            format!("queue = <<{}>>", queue.iter().map(|at| format!("t{}", at.checked_add(1).unwrap())).collect::<Vec<_>>().join(", ")),
            format!("outcomes = {}", per_thread(&outcomes, |count| format!("{count}"))),
            format!(
                "took = {}",
                per_thread(&took, |took| {
                    let picked: Vec<usize> = (0..2).filter(|object| took[*object]).collect();
                    format!("{{{}}}", names(&picked))
                })
            ),
        ]))
    }
}

/// tla/WaitRace.tla の状態と遷移は、`Kernel` の待機と通知と期限の動きそのものである。
#[test]
fn the_wait_model_and_the_kernel_take_the_same_steps() {
    conform::<WaitRace>();
}

// ---- IoLifecycle ----

#[derive(Clone, Copy, Debug)]
enum IoOp {
    Issue,
    Cancel,
    WriteOutput,
    Publish,
    Release,
    HostTake,
    HostSeeCancel,
    HostAnswer,
    HostResend,
    Deliver,
    OwnerExit,
}

struct IoLifecycle;

impl Driven for IoLifecycle {
    type Op = IoOp;
    const NAME: &'static str = "IoLifecycle";

    fn ops() -> Vec<IoOp> {
        use IoOp::*;
        vec![Issue, Cancel, WriteOutput, Publish, Release, HostTake, HostSeeCancel, HostAnswer, HostResend, Deliver, OwnerExit]
    }

    fn run(path: &[IoOp]) -> Option<String> {
        let mut k = kernel(1);
        let p = process(&mut k);
        let [waiter]: [ThreadId; 1] = threads(&mut k, p);
        let notify = k.create_object(p, SignalSpec::new(SignalMode::Keep, 1)).unwrap();
        let io = k.prepare_io(p, IoLinks::NONE.with_notify(notify)).unwrap();
        assert_eq!(trap(&mut k), waiter);
        let started = k.wait(waiter, &[notify], WaitMode::Any, Deadline::Never, Interruptible::No);
        assert_eq!(started, Ok(WaitStart::Blocked));
        // カーネルの外の世界 (ホストと Personality) の状態。モデルの同じ名前の変数である。
        let (mut submit, mut cancel) = (false, false);
        let mut host = "idle";
        let mut msgs = 0u32;
        let (mut resent, mut written, mut woken) = (false, false, false);
        let mut settled = 0u32;
        for (op, last) in path.iter().zip((1..=path.len()).rev().map(|left| left == 1)) {
            let accepted = match op {
                IoOp::Issue => taken(k.issue_io(io)),
                IoOp::Cancel => taken(k.cancel_io(io).map(|reply| match reply {
                    CancelReply::Withdrawn => settled = settled.checked_add(1).unwrap(),
                    CancelReply::Requested | CancelReply::AlreadyRequested => {}
                })),
                // 確定した結果の出力を書くのは Personality。確定していて、持ち主が生きている間だけ書く。
                IoOp::WriteOutput => {
                    let can = !written && k.io_phase(io) == Ok(IoPhase::Settled);
                    written |= can;
                    can
                }
                // 出力を書く前に公開しないのは、Personality の規則。
                IoOp::Publish => written && taken(k.publish_io(io).map(|_| ())),
                IoOp::Release => taken(k.release_io(io)),
                IoOp::HostTake => {
                    let can = submit && host == "idle";
                    if can {
                        (submit, host) = (false, "working");
                    }
                    can
                }
                IoOp::HostSeeCancel => core::mem::take(&mut cancel),
                IoOp::HostAnswer => {
                    let can = host == "working";
                    if can {
                        (host, msgs) = ("answered", msgs.checked_add(1).unwrap());
                    }
                    can
                }
                IoOp::HostResend => {
                    let can = host == "answered" && !resent;
                    if can {
                        (resent, msgs) = (true, msgs.checked_add(1).unwrap());
                    }
                    can
                }
                IoOp::Deliver => {
                    msgs > 0 && {
                        msgs = msgs.checked_sub(1).unwrap();
                        let completion = Completion::new(k.instance(), CompletionKind::Io { io, outcome: DONE });
                        if taken(k.complete(completion).map(|_| ())) {
                            settled = settled.checked_add(1).unwrap();
                        }
                        true
                    }
                }
                IoOp::OwnerExit => taken(k.exit_process(p, CODE)),
            };
            if !accepted {
                assert!(last, "受け付けたはずの操作を、やり直したら受け付けなかった: {path:?}");
                return None;
            }
            for effect in drain(&mut k) {
                match effect {
                    Effect::IoSubmit { io: which } => {
                        assert_eq!(which, io);
                        assert!(!core::mem::replace(&mut submit, true), "発行を二度ホストへ出した");
                    }
                    Effect::IoCancel { io: which } => {
                        assert_eq!(which, io);
                        cancel = true;
                    }
                    Effect::WaitDone { thread, outcome } => {
                        assert_eq!((thread, outcome), (waiter, WaitOutcome::Signaled { index: 0 }));
                        assert!(!core::mem::replace(&mut woken, true), "待機を二度解除した");
                    }
                    Effect::ThreadExited { .. }
                    | Effect::ProcessExited { .. }
                    | Effect::ProcessReclaimed { .. }
                    | Effect::ObjectReclaimed { .. } => {}
                    Effect::Interrupt { .. } | Effect::BackingReclaimed { .. } => panic!("筋書きに無い Effect: {effect:?}"),
                }
            }
        }
        audited(&k);
        let state = match k.ios.get(io).map(|entry| k.io_phase(io).unwrap_or_else(|error| panic!("{error:?} {:?}", entry.process))) {
            Some(IoPhase::Prepared) => "Prepared",
            Some(IoPhase::Issued) => "Issued",
            Some(IoPhase::CancelRequested) => "CancelRequested",
            Some(IoPhase::Settled) => "Settled",
            Some(IoPhase::Published) => "Published",
            None => "Gone",
        };
        // Effect は全て取り出してある。応答待ちの一覧は、発行してから確定するまでの要求そのもの。
        let unanswered: Vec<IoId> = k.unanswered_ios().collect();
        assert_eq!(!unanswered.is_empty(), matches!(state, "Issued" | "CancelRequested"), "{state} のときの応答待ちが {unanswered:?}");
        // 確定した結果が見えるのは、確定してから回収されるまでだけ。
        match (state, k.io_outcome(io)) {
            ("Settled" | "Published", Ok(Some(_))) | ("Prepared" | "Issued" | "CancelRequested", Ok(None)) | ("Gone", Err(Error::Stale(Tag::Io))) => {}
            (state, outcome) => panic!("要求が {state} のときの確定した結果が {outcome:?}"),
        }
        let owner = if k.process_phase(p) == Ok(ProcessPhase::Alive) { "alive" } else { "exited" };
        let effects: Vec<String> = [(cancel, "Cancel"), (submit, "Submit")].iter().filter(|(on, _)| *on).map(|(_, name)| quoted(name)).collect();
        Some(state_text(vec![
            format!("state = {}", quoted(state)),
            format!("settled = {settled}"),
            format!("effects = {{{}}}", effects.join(", ")),
            format!("host = {}", quoted(host)),
            format!("msgs = {msgs}"),
            format!("resent = {}", truth(resent)),
            format!("written = {}", truth(written)),
            format!("woken = {}", truth(woken)),
            format!("owner = {}", quoted(owner)),
        ]))
    }
}

/// 通信路の公開の照会が、外から見る口 (`Observe`) とプロセスとして見る口で同じ答えを出し、通信路の表と合う。
/// 端を一つ増やして減らすと、元の状態へ戻る (写しから戻した `Kernel` で確かめる)。
fn channel_queries(k: &Kernel, p: ProcessId, c: ChannelId, ends: [ObjectId; 2]) {
    let view: Observe = k.observe();
    for end in ends {
        assert_eq!(view.signal_count(end), k.signal_count(p, end), "通知の数が、見る口によって違う");
    }
    match k.channels.get(c) {
        Some(entry) => {
            let queued = view.channel_queued(c).unwrap();
            let next = view.next_message_len(c).unwrap();
            // 流れでは、次に受け取る長さは溜まった量そのもの。
            assert_eq!(next, (queued > 0).then_some(queued), "次に受け取る長さ {next:?} が、溜まった量 {queued} と合わない");
            // プロセスとして見るには、溜まった量はどちらかの端を、次の長さは受ける端を保持していなければならない。
            let refused = Err(Error::Refused(Refusal::NotHeld));
            let either = if entry.senders > 0 || entry.receivers > 0 { Ok(queued) } else { refused };
            let receiving = if entry.receivers > 0 { Ok(next) } else { Err(Error::Refused(Refusal::NotHeld)) };
            assert_eq!((k.channel_queued(p, c), k.next_message_len(p, c)), (either, receiving), "溜まった量が、見る口によって違う");
        }
        None => {
            assert_eq!((view.channel_queued(c), view.next_message_len(c)), (Err(Error::Stale(Tag::Channel)), Err(Error::Stale(Tag::Channel))));
        }
    }
    let snapshot = k.snapshot().unwrap();
    let Ok((mut copy, _)) = snapshot.restore(k.instance()) else { return };
    for end in [End::Send, End::Receive] {
        match copy.retain_channel(p, c, end) {
            Ok(()) => {
                assert!(copy.changed_fields(&snapshot).iter().any(|(_, changed)| *changed), "端を増やしても何も変わらない");
                copy.release_channel(p, c, end).unwrap();
            }
            Err(Error::Stale(Tag::Channel) | Error::Refused(Refusal::NotHeld)) => {}
            Err(other) => panic!("端を増やすのが {other:?} で失敗した"),
        }
        assert!(copy.changed_fields(&snapshot).iter().all(|(_, changed)| !changed), "端を増やして減らしても、元の状態へ戻らない");
    }
}

/// tla/IoLifecycle.tla の状態と遷移は、`Kernel` の I/O 要求の動きそのものである。
#[test]
fn the_io_model_and_the_kernel_take_the_same_steps() {
    conform::<IoLifecycle>();
}

// ---- ProcessExit ----

#[derive(Clone, Copy, Debug)]
enum ExitOp {
    Grant(usize),
    /// 実行権を、この理由で返す。
    Return(usize, Back),
    Continue(usize),
    Block(usize),
    Wake(usize),
    Terminate(usize),
    IoPrepare,
    IoIssue,
    IoCancel,
    IoPublish,
    IoRelease,
    ExitProcess,
    HostComplete,
}

struct ProcessExit;

impl Driven for ProcessExit {
    type Op = ExitOp;
    const NAME: &'static str = "ProcessExit";

    fn ops() -> Vec<ExitOp> {
        use ExitOp::*;
        let mut ops = vec![IoPrepare, IoIssue, IoCancel, IoPublish, IoRelease, ExitProcess, HostComplete];
        for thread in 0..3 {
            ops.extend([Grant(thread), Continue(thread), Block(thread), Wake(thread), Terminate(thread)]);
            for back in [Back::Yielded, Back::BudgetExhausted, Back::Interrupted, Back::Trap, Back::Exited] {
                ops.push(Return(thread, back));
            }
        }
        ops
    }

    fn run(path: &[ExitOp]) -> Option<String> {
        let mut k = kernel(3);
        let p = process(&mut k);
        let made: [ThreadId; 3] = threads(&mut k, p);
        // スレッドごとの、待つ相手。プロセスが持つ参照でもある。
        let gates = [(); 3].map(|()| k.create_object(p, SignalSpec::new(SignalMode::Consume, 1)).unwrap());
        drain(&mut k);
        let mut permits: [Option<RunPermit>; 3] = [None, None, None];
        let mut io: Option<IoId> = None;
        let mut exits = 0u32;
        let (mut late_grant, mut drained) = (false, false);
        for (op, last) in path.iter().zip((1..=path.len()).rev().map(|left| left == 1)) {
            // Personality が I/O を扱うのは、サービス中のスレッドがあるときだけ。
            let serviced = made.iter().any(|thread| k.thread_phase(*thread) == Ok(ThreadPhase::Servicing));
            let accepted = match *op {
                ExitOp::Grant(at) => {
                    let alive = k.process_phase(p) == Ok(ProcessPhase::Alive);
                    match k.grant_thread(WorkerId::new(u32::try_from(at).unwrap()), made[at]) {
                        Ok(permit) => {
                            permits[at] = Some(permit);
                            late_grant |= !alive;
                            true
                        }
                        Err(Error::Refused(_) | Error::Stale(_)) => false,
                        Err(other) => panic!("実行権を貸すのが {other:?} で失敗した"),
                    }
                }
                ExitOp::Return(at, back) => permits[at].take().is_some_and(|permit| give_back(&mut k, permit, back)),
                ExitOp::Continue(at) => taken(k.continue_thread(made[at])),
                ExitOp::Block(at) => taken(
                    k.wait(made[at], &[gates[at]], WaitMode::Any, Deadline::Never, Interruptible::No)
                        .map(|started| assert_eq!(started, WaitStart::Blocked)),
                ),
                // 待機中のスレッドだけを起こす。待っていない相手への通知は、この筋書きでは行わない。
                ExitOp::Wake(at) => {
                    k.thread_phase(made[at]) == Ok(ThreadPhase::Blocked) && taken(k.signal(p, gates[at], SignalOp::Add(1)).map(|_| ()))
                }
                ExitOp::Terminate(at) => taken(k.terminate_thread(made[at], CODE)),
                ExitOp::IoPrepare => {
                    serviced && io.is_none() && {
                        match k.prepare_io(p, IoLinks::NONE) {
                            Ok(made) => {
                                io = Some(made);
                                true
                            }
                            Err(Error::Refused(_)) => false,
                            Err(other) => panic!("I/O の準備が {other:?} で失敗した"),
                        }
                    }
                }
                ExitOp::IoIssue => serviced && io.is_some_and(|io| taken(k.issue_io(io))),
                ExitOp::IoCancel => serviced && io.is_some_and(|io| taken(k.cancel_io(io).map(|_| ()))),
                ExitOp::IoPublish => serviced && io.is_some_and(|io| taken(k.publish_io(io).map(|_| ()))),
                ExitOp::IoRelease => {
                    let released = serviced && io.is_some_and(|io| taken(k.release_io(io)));
                    if released {
                        io = None;
                    }
                    released
                }
                ExitOp::ExitProcess => taken(k.exit_process(p, CODE)),
                ExitOp::HostComplete => io.is_some_and(|io| {
                    let completion = Completion::new(k.instance(), CompletionKind::Io { io, outcome: DONE });
                    taken(k.complete(completion).map(|settled| match settled {
                        IoSettled::Held(_) => {}
                        IoSettled::Orphaned(_) => drained = true,
                    }))
                }),
            };
            if !accepted {
                assert!(last, "受け付けたはずの操作を、やり直したら受け付けなかった: {path:?}");
                return None;
            }
            for effect in drain(&mut k) {
                if matches!(effect, Effect::ProcessExited { .. }) {
                    exits = exits.checked_add(1).unwrap();
                }
            }
        }
        audited(&k);
        let entry = |at: usize| k.threads.get(made[at]);
        let run: Vec<&str> = (0..3)
            .map(|at| match entry(at).map(|thread| &thread.run) {
                None => "Gone",
                Some(Run::Ready) => "Ready",
                Some(Run::Running { .. }) => "Running",
                Some(Run::Servicing) => "Servicing",
                Some(Run::Blocked(_)) => "Blocked",
            })
            .collect();
        let kill: Vec<bool> = (0..3).map(|at| entry(at).is_some_and(|thread| thread.kill.is_some())).collect();
        let asked: Vec<bool> =
            (0..3).map(|at| entry(at).is_some_and(|thread| matches!(thread.run, Run::Running { interrupted: true, .. }))).collect();
        let owner = k.processes.get(p);
        let life = match owner.map(|owner| owner.life) {
            Some(process::Life::Alive) => "Alive",
            Some(process::Life::Exiting(_)) => "Exiting",
            Some(process::Life::Draining(_)) => "Draining",
            None => "Reclaimed",
        };
        let handles = u32::from(owner.is_some_and(|owner| !owner.objects.is_empty() || !owner.backings.is_empty()));
        let io_state = match io.map(|io| k.ios.get(io).map(|_| k.io_phase(io).unwrap())) {
            None => "None",
            Some(None) => "Gone",
            Some(Some(IoPhase::Prepared)) => "Prepared",
            Some(Some(IoPhase::Issued)) => "Issued",
            Some(Some(IoPhase::CancelRequested)) => "CancelRequested",
            Some(Some(IoPhase::Settled)) => "Settled",
            Some(Some(IoPhase::Published)) => "Published",
        };
        Some(state_text(vec![
            format!("run = {}", per_thread(&run, |name| quoted(name))),
            format!("kill = {}", per_thread(&kill, |on| truth(*on).to_owned())),
            format!("asked = {}", per_thread(&asked, |on| truth(*on).to_owned())),
            format!("life = {}", quoted(life)),
            format!("io = {}", quoted(io_state)),
            format!("handles = {handles}"),
            format!("exits = {exits}"),
            format!("lateGrant = {}", truth(late_grant)),
            format!("drained = {}", truth(drained)),
        ]))
    }
}

/// tla/ProcessExit.tla の状態と遷移は、`Kernel` のプロセスの終了処理の動きそのものである。
#[test]
fn the_exit_model_and_the_kernel_take_the_same_steps() {
    conform::<ProcessExit>();
}

// ---- RunPermits ----

/// tla/RunPermits.cfg の MaxSuspend。モデルが探索を有限にするための上限で、実装の上限ではない。
const MAX_SUSPEND: u32 = 2;
/// tla/RunPermits.cfg の Limit。同時に貸せる実行権の数。
const LIMIT: u32 = 2;
/// tla/RunPermits.tla の Top に入るスレッドの優先度。
const HIGH: Priority = Priority::new(200);

#[derive(Clone, Copy, Debug)]
enum PermitOp {
    /// 順序に従って、この worker へ貸す。
    Grant(u32),
    /// 名指しして、この worker へ貸す。
    GrantThread(u32, usize),
    /// 実行権を、この理由で返す。
    Return(usize, Back),
    Continue(usize),
    Preempt(usize),
    Suspend(usize),
    Unsuspend(usize),
    /// 実行器が実行権を失う (落とす)。
    Lose(usize),
    /// 失った実行権の実行を、貸した側が取り戻す (`Kernel::abandon_run`)。
    Abandon(usize),
}

struct RunPermits;

/// 席 `a` を席 `b` より先に貸すか。モデルの `Ahead` と同じ規則を、実装の比較 (`lent_before`) を
/// 使わずに書く: 優先度が高い方、同じなら先に実行待ちになった方。
fn goes_first(a: &runq::Waiting, b: &runq::Waiting) -> bool {
    (core::cmp::Reverse(a.priority), a.turn) < (core::cmp::Reverse(b.priority), b.turn)
}

impl Driven for RunPermits {
    type Op = PermitOp;
    const NAME: &'static str = "RunPermits";

    fn ops() -> Vec<PermitOp> {
        use PermitOp::*;
        let mut ops = Vec::new();
        for worker in 0..3 {
            ops.push(Grant(worker));
            ops.extend((0..3).map(|thread| GrantThread(worker, thread)));
        }
        for thread in 0..3 {
            ops.extend([Continue(thread), Preempt(thread), Suspend(thread), Unsuspend(thread), Lose(thread), Abandon(thread)]);
            ops.extend(BACKS.map(|back| Return(thread, back)));
        }
        ops
    }

    /// 実行権を直に貸し借りする層 (`grant`・`relinquish`)、実行を始めて終える層 (`start_run`・`finish_run`)、
    /// 貸した実行権で一度に実行する層 (`run_permit`) の三つで行う。どの層でも受け付ける操作と行き着く状態が同じで、
    /// それがモデルの状態である。
    fn run(path: &[PermitOp]) -> Option<String> {
        let raw = RunPermits::run_with(path, Layer::Raw);
        for layer in [Layer::Started, Layer::Whole] {
            assert_eq!(RunPermits::run_with(path, layer), raw, "{layer:?} の層の結果が、実行権を直に貸し借りしたときと違う: {path:?}");
        }
        raw
    }
}

/// 実行権の貸し借りを、どの公開の口で行うか。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layer {
    /// `Kernel::grant`・`Kernel::relinquish`。
    Raw,
    /// `start_run`・`finish_run` (文脈を置き場から出し入れする)。
    Started,
    /// `run_permit` (返すときに、始めて実行して終えるまでを一度に)。
    Whole,
}

/// 決めた結果で止まる実行器。
struct Fixed(Stopped);

impl Executor for Fixed {
    type Context = u32;

    fn run(&mut self, permit: &RunPermit, context: &mut u32) -> Stopped {
        assert_eq!(*context, permit.thread().slot(), "実行器に渡された文脈が、そのスレッドのものでない");
        self.0
    }
}

/// 貸した実行権 (層 Started では、始めた実行)。
enum Out {
    Permit(RunPermit),
    Started(StartedRun<u32>),
}

impl Out {
    fn permit(&self) -> &RunPermit {
        match self {
            Out::Permit(permit) => permit,
            Out::Started(run) => run.permit(),
        }
    }
}

impl RunPermits {
    fn run_with(path: &[PermitOp], layer: Layer) -> Option<String> {
        let mut k = kernel(LIMIT);
        let p = process(&mut k);
        let made: [ThreadId; 3] = threads(&mut k, p);
        // 先に作ったスレッドが、後から作った二つに譲る。
        for thread in &made[1..] {
            k.set_priority(*thread, HIGH).unwrap();
        }
        drain(&mut k);
        let index = |thread: ThreadId| made.iter().position(|other| *other == thread).unwrap();
        let mut permits: [Option<Out>; 3] = [None, None, None];
        // 文脈はスレッドの番号 (slot)。層 Raw は文脈を使わない。
        let mut contexts: Contexts<u32> = Contexts::new(&k);
        assert_eq!(contexts.instance(), k.instance());
        for thread in made {
            assert_eq!(contexts.insert(&k, thread, thread.slot()), Ok(None));
        }
        // 層 Started で落とした実行の文脈 (取り戻した後で置き場へ戻す)。
        let mut dropped: [Option<u32>; 3] = [None; 3];
        // 実行した量の累計 (`Kernel::executed`)。
        let mut executed = [0u64; 3];
        // 失った実行権の worker と実行の番号。実行権そのものは捨ててあり、もう誰も返せない。
        let mut lost: [Option<(WorkerId, RunGen)>; 3] = [None; 3];
        let mut sent = [0u32; 3];
        let (mut lent_suspended, mut overtaken) = (false, false);
        for (op, last) in path.iter().zip((1..=path.len()).rev().map(|left| left == 1)) {
            let accepted = match *op {
                PermitOp::Grant(worker) => {
                    let waiting: Vec<runq::Waiting> = k.ready.iter().copied().collect();
                    match k.grant(WorkerId::new(worker)) {
                        Ok(Some(permit)) => {
                            let chosen = waiting.iter().find(|seat| seat.thread == permit.thread()).unwrap();
                            overtaken |= waiting.iter().any(|other| other.thread != chosen.thread && goes_first(other, chosen));
                            let at = index(permit.thread());
                            lent_suspended |= k.suspend_count(made[at]).unwrap() != 0;
                            permits[at] = Some(lend(&mut k, permit, &mut contexts, layer, p));
                            true
                        }
                        Ok(None) | Err(Error::Refused(Refusal::WorkerBusy) | Error::Exhausted(Resource::Workers)) => false,
                        Err(other) => panic!("実行権を貸すのが {other:?} で失敗した"),
                    }
                }
                PermitOp::GrantThread(worker, at) => match k.grant_thread(WorkerId::new(worker), made[at]) {
                    Ok(permit) => {
                        assert_eq!(permit.thread(), made[at]);
                        lent_suspended |= k.suspend_count(made[at]).unwrap() != 0;
                        permits[at] = Some(lend(&mut k, permit, &mut contexts, layer, p));
                        true
                    }
                    Err(Error::Refused(Refusal::WorkerBusy | Refusal::NotReady) | Error::Exhausted(Resource::Workers)) => false,
                    Err(other) => panic!("実行権を名指しで貸すのが {other:?} で失敗した"),
                },
                PermitOp::Return(at, back) => permits[at].take().is_some_and(|out| {
                    let stopped = stopped_for(out.permit(), back);
                    let accepted = finish(&mut k, out, back, &mut contexts, layer);
                    if accepted {
                        executed[at] = executed[at].checked_add(stopped.consumed().get()).unwrap();
                    }
                    // 中断に応じたと言えるのは、中断を要求した実行だけである。
                    assert!(!matches!(back, Back::Interrupted) || accepted == (sent[at] != 0), "中断に応じた返却の受理が、要求の有無と合わない");
                    if accepted {
                        sent[at] = 0;
                    }
                    accepted
                }),
                PermitOp::Continue(at) => taken(k.continue_thread(made[at])),
                PermitOp::Preempt(at) => taken(k.preempt_thread(made[at])),
                PermitOp::Suspend(at) => {
                    k.suspend_count(made[at]).unwrap() < MAX_SUSPEND && taken(k.suspend_thread(made[at]).map(|_| ()))
                }
                PermitOp::Unsuspend(at) => taken(k.unsuspend_thread(made[at]).map(|_| ())),
                PermitOp::Lose(at) => permits[at].take().is_some_and(|out| {
                    lost[at] = Some((out.permit().worker(), out.permit().run()));
                    if let Out::Started(mut run) = out {
                        dropped[at] = Some(*run.context());
                        drop(run);
                    }
                    true
                }),
                PermitOp::Abandon(at) => lost[at].take().is_some_and(|(worker, run)| {
                    // 別の worker の名でも、別の実行の番号でも取り戻せない。
                    let other = WorkerId::new(worker.get().wrapping_add(1) % 3);
                    assert!(matches!(k.abandon_run(other, run), Err(Error::Refused(Refusal::NotRunning | Refusal::StalePermit))));
                    assert_eq!(k.abandon_run(worker, run), Ok(ThreadFate::Servicing), "失った実行権の実行を取り戻せない");
                    assert_eq!(k.abandon_run(worker, run), Err(Error::Refused(Refusal::NotRunning)), "取り戻した実行を、もう一度取り戻せた");
                    // 落とした実行の文脈は置き場に無い。持ち主が置き場へ戻す。
                    if let Some(context) = dropped[at].take() {
                        assert_eq!(contexts.remove(made[at]), Ok(None), "落とした実行の文脈が置き場に残っている");
                        assert_eq!(contexts.insert(&k, made[at], context), Ok(None));
                    }
                    sent[at] = 0;
                    true
                }),
            };
            if !accepted {
                assert!(last, "受け付けたはずの操作を、やり直したら受け付けなかった: {path:?}");
                return None;
            }
            for effect in drain(&mut k) {
                let Effect::Interrupt { worker, thread, run } = effect else {
                    panic!("この筋書きで出るはずのない出力: {effect:?}");
                };
                let at = index(thread);
                let current = permits[at].as_ref().map(|out| (out.permit().worker(), out.permit().run())).or(lost[at]);
                assert_eq!(current, Some((worker, run)), "中断の要求が、いまの実行を指していない");
                sent[at] = sent[at].checked_add(1).unwrap();
            }
        }
        audited(&k);
        let out = permits.iter().flatten().count().checked_add(lost.iter().flatten().count()).unwrap();
        assert_eq!(k.running_count(), out, "貸した数と、返っていない実行権 (失ったものを含む) の数が違う");
        // 公開の照会: 貸している実行権は lent が認め、どのスレッドもこのプロセスに属し、優先度は設定したもの、
        // 実行した量は受理した返却の量の和。
        for (at, out) in permits.iter().enumerate() {
            if let Some(out) = out {
                assert_eq!(k.lent(out.permit()), Ok(()));
                assert_eq!(out.permit().process(), p);
            }
            assert_eq!(k.process_of(made[at]), Ok(p));
            assert_eq!(k.priority(made[at]), Ok(if at == 0 { Priority::DEFAULT } else { HIGH }));
            assert_eq!(k.executed(made[at]), Ok(executed[at]));
        }
        assert_eq!(k.thread_count(p), Ok(3));
        // 置き場は、文脈を出している (始めた・落とした実行の) スレッドも、持っているスレッドに数える。
        assert_eq!((contexts.len(), contexts.is_empty()), (3, false));
        let entry = |at: usize| k.threads.get(made[at]).unwrap();
        let run: Vec<&str> = (0..3)
            .map(|at| match entry(at).run {
                Run::Ready => "Ready",
                Run::Running { interrupted, .. } => {
                    assert_eq!(interrupted, sent[at] != 0, "中断を要求した印と、出した要求の数が合わない");
                    "Running"
                }
                Run::Servicing => "Servicing",
                Run::Blocked(_) => panic!("この筋書きでは、スレッドは待たない"),
            })
            .collect();
        let on: Vec<String> = (0..3)
            .map(|at| match entry(at).run {
                Run::Running { worker, .. } => format!("w{}", worker.get().checked_add(1).unwrap()),
                Run::Ready | Run::Servicing | Run::Blocked(_) => "None".to_owned(),
            })
            .collect();
        let suspend: Vec<u32> = (0..3).map(|at| entry(at).suspend).collect();
        // 列の席を、実行待ちになった順に並べる。席は、スレッドが持つ位置と合っている。
        let mut seats: Vec<(u64, usize)> = k.ready.iter().map(|seat| (seat.turn, index(seat.thread))).collect();
        seats.sort_unstable();
        for (place, seat) in k.ready.iter().enumerate() {
            assert_eq!(entry(index(seat.thread)).queued, Some(place), "スレッドが持つ位置が、列の席と合わない");
        }
        if let Some(first) = k.ready_thread(0) {
            let head = k.ready.iter().find(|seat| seat.thread == first).unwrap();
            assert!(k.ready.iter().all(|other| other.thread == first || goes_first(head, other)), "列の先頭が、最も先に貸すスレッドでない");
        }
        let queue: Vec<String> = seats.iter().map(|(_, at)| format!("t{}", at.checked_add(1).unwrap())).collect();
        Some(state_text(vec![
            format!("run = {}", per_thread(&run, |name| quoted(name))),
            format!("on = {}", per_thread(&on, Clone::clone)),
            format!("sent = {}", per_thread(&sent, u32::to_string)),
            format!("suspend = {}", per_thread(&suspend, u32::to_string)),
            format!("queue = <<{}>>", queue.join(", ")),
            format!("lost = {}", per_thread(&lost, |held| truth(held.is_some()).to_owned())),
            format!("lentSuspended = {}", truth(lent_suspended)),
            format!("overtaken = {}", truth(overtaken)),
        ]))
    }
}

/// 貸した実行権を、層ごとの形で持つ。層 Started は実行を始める (文脈を置き場から出す)。
fn lend(k: &mut Kernel, permit: RunPermit, contexts: &mut Contexts<u32>, layer: Layer, process: ProcessId) -> Out {
    assert_eq!(permit.process(), process);
    match layer {
        Layer::Raw | Layer::Whole => Out::Permit(permit),
        Layer::Started => {
            let thread = permit.thread();
            // 置き場から文脈を出して戻せる (始める口が中で行うこと)。出した文脈は、そのスレッドのもの。
            let mut loaded: Loaded<u32> = contexts.load(&permit).unwrap();
            assert_eq!((loaded.thread(), *loaded.context()), (thread, thread.slot()), "置き場から出した文脈が、そのスレッドのものでない");
            contexts.save(loaded).unwrap();
            // 別の実行インスタンスの置き場では始めず、何も変えずに同じ実行権を返す。
            let elsewhere = Kernel::new(InstanceId::new(2), Limits::DEFAULT).unwrap().0;
            let mut foreign: Contexts<u32> = Contexts::new(&elsewhere);
            let Err(refused) = start_run(k, permit, &mut foreign) else { panic!("別の実行インスタンスの置き場で実行を始めた") };
            let refused: NotStarted = refused;
            assert_eq!(refused.error(), Error::Foreign);
            let permit = refused.into_permit().unwrap();
            assert_eq!(permit.thread(), thread, "拒んだ実行権が、渡したものと違う");
            let mut run: StartedRun<u32> = start_run(k, permit, contexts).unwrap_or_else(|refused| panic!("貸したばかりの実行を始められない: {:?}", refused.error()));
            assert_eq!(run.permit().thread(), thread);
            assert_eq!(*run.context(), thread.slot(), "始めた実行の文脈が、そのスレッドのものでない");
            let (permit, context) = run.parts();
            assert_eq!(*context, permit.thread().slot(), "始めた実行の文脈が、そのスレッドのものでない");
            Out::Started(run)
        }
    }
}

/// 貸した実行権を、理由 `back` で返す。受理したかを返す。拒否されるのは、要求していない中断に応じたと言ったときだけ。
fn finish(k: &mut Kernel, out: Out, back: Back, contexts: &mut Contexts<u32>, layer: Layer) -> bool {
    let stopped = stopped_for(out.permit(), back);
    let thread = out.permit().thread();
    let ran: Ran = match out {
        Out::Permit(permit) if layer == Layer::Raw => return give_back(k, permit, back),
        Out::Permit(permit) => match run_permit(k, permit, &mut Fixed(stopped), contexts) {
            Ok(ran) => ran,
            Err(refused) => {
                let refused: NotRun<u32> = refused;
                assert_eq!(refused.error(), Error::Refused(Refusal::NotInterrupted), "実行権で一度に実行するのが失敗した");
                return false;
            }
        },
        Out::Started(run) => match finish_run(k, run, stopped, contexts) {
            Ok(ran) => ran,
            Err(refused) => {
                let refused: NotFinished<u32> = refused;
                assert_eq!(refused.error(), Error::Refused(Refusal::NotInterrupted), "始めた実行を終えるのが失敗した");
                // 受理せずに実行権を返している (文脈は置き場へ戻り、スレッドはサービス中) ので、取り戻す実行は無い。
                assert!(refused.into_run().is_none(), "拒んだ実行を取り戻せるのに、実行権を返していた");
                return false;
            }
        },
    };
    let stopped_back: Stopped = ran.stopped();
    assert_eq!((ran.thread(), stopped_back.stop(), stopped_back.consumed()), (thread, stopped.stop(), stopped.consumed()));
    let state = k.threads.get(thread).map(|entry| &entry.run);
    let fits = match ran.fate() {
        ThreadFate::Ready => matches!(state, Some(Run::Ready)),
        ThreadFate::Servicing => matches!(state, Some(Run::Servicing)),
        ThreadFate::Exited(_) => state.is_none(),
    };
    assert!(fits, "返した実行の行き先 {:?} が、スレッドの状態と合わない", ran.fate());
    true
}

/// tla/RunPermits.tla の状態と遷移は、`Kernel` の実行権の貸し出しと返却の動きそのものである。
#[test]
fn the_permit_model_and_the_kernel_take_the_same_steps() {
    conform::<RunPermits>();
}

// ---- MemBarrier ----

#[derive(Clone, Copy, Debug)]
enum BarrierOp {
    Grant(usize),
    /// 実行権を、この理由で返す。
    Return(usize, Back),
    Continue(usize),
    Unmap,
    Narrow,
    Widen,
    Map,
    Release,
}

struct MemBarrier;

impl Driven for MemBarrier {
    type Op = BarrierOp;
    const NAME: &'static str = "MemBarrier";

    fn ops() -> Vec<BarrierOp> {
        use BarrierOp::*;
        let mut ops = vec![Unmap, Narrow, Widen, Map, Release];
        for thread in 0..3 {
            ops.extend([Grant(thread), Continue(thread)]);
            ops.extend(BACKS.map(|back| Return(thread, back)));
        }
        ops
    }

    fn run(path: &[BarrierOp]) -> Option<String> {
        let mut k = kernel(3);
        // スレッド二つのプロセス P と、一つのプロセス Q。
        let p = process(&mut k);
        let q = process(&mut k);
        let [first, second]: [ThreadId; 2] = threads(&mut k, p);
        let [other]: [ThreadId; 1] = threads(&mut k, q);
        let made = [first, second, other];
        let place = GuestRange::new(GuestAddr::new(PAGE.checked_mul(16).unwrap()), PAGE.checked_mul(4).unwrap()).unwrap();
        let backing = k.create_backing(p, PAGE.checked_mul(4).unwrap()).unwrap();
        let source = MapSource::Backing { backing, offset: BackingOffset::new(0) };
        k.map(p, place, source, Prot::READ_WRITE).unwrap();
        drain(&mut k);
        let mut permits: [Option<RunPermit>; 3] = [None, None, None];
        let mut lent_behind = false;
        let mut reclaimed = 0u32;
        for (op, last) in path.iter().zip((1..=path.len()).rev().map(|left| left == 1)) {
            let accepted = match *op {
                BarrierOp::Grant(at) => {
                    let barred = at < 2 && k.processes.get(p).unwrap().stale_runners != 0;
                    match k.grant_thread(WorkerId::new(u32::try_from(at).unwrap()), made[at]) {
                        Ok(permit) => {
                            lent_behind |= barred;
                            permits[at] = Some(permit);
                            true
                        }
                        // worker はスレッドごとに決めてあるので、塞がっているのは、そのスレッドが実行中のときである。
                        Err(Error::Refused(Refusal::NotReady | Refusal::Barrier | Refusal::WorkerBusy)) => false,
                        Err(other) => panic!("実行権を貸すのが {other:?} で失敗した"),
                    }
                }
                BarrierOp::Return(at, back) => permits[at].take().is_some_and(|permit| give_back(&mut k, permit, back)),
                BarrierOp::Continue(at) => taken(k.continue_thread(made[at])),
                // 何も外さなかった解除は、モデルの動きではない。
                BarrierOp::Unmap => match k.unmap(p, place) {
                    Ok(bytes) => bytes != 0,
                    Err(other) => panic!("解除が {other:?} で失敗した"),
                },
                BarrierOp::Narrow => taken(k.protect(p, place, Prot::READ).map(|_| ())),
                BarrierOp::Widen => taken(k.protect(p, place, Prot::READ_WRITE).map(|_| ())),
                BarrierOp::Map => taken(k.map(p, place, source, Prot::READ_WRITE).map(|_| ())),
                BarrierOp::Release => taken(k.release_backing(p, backing)),
            };
            if !accepted {
                assert!(last, "受け付けたはずの操作を、やり直したら受け付けなかった: {path:?}");
                return None;
            }
            for effect in drain(&mut k) {
                match effect {
                    Effect::Interrupt { thread, .. } => {
                        assert!(thread == first || thread == second, "別のプロセスのスレッドへ中断を要求した");
                    }
                    Effect::BackingReclaimed { backing: gone } => {
                        assert_eq!(gone, backing);
                        reclaimed = reclaimed.checked_add(1).unwrap();
                    }
                    Effect::WaitDone { .. }
                    | Effect::ThreadExited { .. }
                    | Effect::ProcessExited { .. }
                    | Effect::ProcessReclaimed { .. }
                    | Effect::ObjectReclaimed { .. }
                    | Effect::IoSubmit { .. }
                    | Effect::IoCancel { .. } => panic!("この筋書きで出るはずのない出力: {effect:?}"),
                }
            }
        }
        audited(&k);
        let entry = |at: usize| k.threads.get(made[at]).unwrap();
        let run: Vec<&str> = (0..3)
            .map(|at| match entry(at).run {
                Run::Ready => "Ready",
                Run::Running { .. } => "Running",
                Run::Servicing => "Servicing",
                Run::Blocked(_) => panic!("この筋書きでは、スレッドは待たない"),
            })
            .collect();
        let stale: Vec<bool> = (0..3).map(|at| matches!(entry(at).run, Run::Running { stale: true, .. })).collect();
        let asked: Vec<bool> = (0..3).map(|at| matches!(entry(at).run, Run::Running { interrupted: true, .. })).collect();
        let owner = k.processes.get(p).unwrap();
        assert_eq!(usize::try_from(owner.stale_runners).unwrap(), stale.iter().filter(|old| **old).count(), "古い世代の実行の数が合わない");
        let map = match k.mapping_at(p, place.start()).unwrap().map(|mapping| mapping.prot()) {
            None => "Off",
            Some(Prot::READ_WRITE) => "ReadWrite",
            Some(Prot::READ) => "Read",
            Some(other) => panic!("この筋書きに無い権限: {other:?}"),
        };
        let live = k.backings.get(backing).is_some();
        assert_eq!(k.backings().any(|(listed, _)| listed == backing), live, "生きている実体の一覧が表と合わない");
        assert_eq!(reclaimed, u32::from(!live), "回収の通知の数が、実体の有無と合わない");
        // P が持つ実体はこの一つだけである。
        let hold = !owner.backings.is_empty();
        Some(state_text(vec![
            format!("run = {}", per_thread(&run, |name| quoted(name))),
            format!("stale = {}", per_thread(&stale, |on| truth(*on).to_owned())),
            format!("asked = {}", per_thread(&asked, |on| truth(*on).to_owned())),
            format!("map = {}", quoted(map)),
            format!("hold = {}", truth(hold)),
            format!("limbo = {}", truth(!owner.space.limbo.is_empty())),
            format!("backing = {}", quoted(if live { "Live" } else { "Gone" })),
            format!("lentBehind = {}", truth(lent_behind)),
        ]))
    }
}

/// tla/MemBarrier.tla の状態と遷移は、`Kernel` の、権限を減らす変更と実行中のスレッドの扱いそのものである。
#[test]
fn the_barrier_model_and_the_kernel_take_the_same_steps() {
    conform::<MemBarrier>();
}

// ---- ObjectLife ----

/// tla/ObjectLife.cfg の MaxHolds。モデルが探索を有限にするための上限で、実装の上限ではない。
const MAX_HOLDS: u32 = 2;

#[derive(Clone, Copy, Debug)]
enum LifeOp {
    /// プロセス (0 は P、1 は Q) の保持を一つ増やす。
    Retain(usize),
    Release(usize),
    Exit(usize),
    Wait,
    /// プロセス (0 は P、1 は Q) が数を一つ増やす。
    Signal(usize),
    IoPrepare,
    IoRelease,
}

struct ObjectLife;

impl Driven for ObjectLife {
    type Op = LifeOp;
    const NAME: &'static str = "ObjectLife";

    fn ops() -> Vec<LifeOp> {
        use LifeOp::*;
        vec![Retain(0), Retain(1), Release(0), Release(1), Exit(0), Exit(1), Wait, Signal(0), Signal(1), IoPrepare, IoRelease]
    }

    fn run(path: &[LifeOp]) -> Option<String> {
        let direct = ObjectLife::run_with(path, Via::Methods);
        assert_eq!(ObjectLife::run_with(path, Via::Input), direct, "操作を Input として適用したときの結果が、メソッドを呼んだときと違う: {path:?}");
        direct
    }
}

/// 操作を、メソッドを直に呼んで行うか、[`Input`] として [`Kernel::apply`] で行うか。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Via {
    Methods,
    Input,
}

/// 返す値の無い操作の結果。`Input` で適用したときは、返答が `Done` であることも確かめる。
fn done(via: Via, k: &mut Kernel, input: Input<'_>, direct: impl FnOnce(&mut Kernel) -> Result<(), Error>) -> Result<(), Error> {
    match via {
        Via::Methods => direct(k),
        Via::Input => k.apply(input).map(|reply: Reply| assert_eq!(reply, Reply::Done, "返す値の無い操作の返答が Done でない")),
    }
}

impl ObjectLife {
    fn run_with(path: &[LifeOp], via: Via) -> Option<String> {
        let mut k = kernel(1);
        // 資源を作る P (スレッドは無い) と、サービス中のスレッドを一つ持つ Q。
        let owners = [process(&mut k), process(&mut k)];
        let [waiter]: [ThreadId; 1] = threads(&mut k, owners[1]);
        assert_eq!(trap(&mut k), waiter);
        let object = k.create_object(owners[0], SignalSpec::new(SignalMode::Consume, 1)).unwrap();
        drain(&mut k);
        let mut io: Option<IoId> = None;
        let mut count = 0u64;
        let mut reclaims = 0u32;
        for (op, last) in path.iter().zip((1..=path.len()).rev().map(|left| left == 1)) {
            let holds = |k: &Kernel, at: usize| k.processes.get(owners[at]).map_or(0, |owner| owner.objects.count_of(object));
            let accepted = match *op {
                LifeOp::Retain(at) => holds(&k, at) < MAX_HOLDS && taken(done(via, &mut k, Input::RetainObject(owners[at], object), |k| k.retain_object(owners[at], object))),
                LifeOp::Release(at) => taken(done(via, &mut k, Input::ReleaseObject(owners[at], object), |k| k.release_object(owners[at], object))),
                LifeOp::Exit(at) => taken(done(via, &mut k, Input::ExitProcess(owners[at], CODE), |k| k.exit_process(owners[at], CODE))),
                LifeOp::Wait => {
                    let targets = [object];
                    taken(match via {
                        Via::Methods => k.wait(waiter, &targets, WaitMode::Any, Deadline::Never, Interruptible::No).map(|_| ()),
                        Via::Input => k.apply(Input::Wait(waiter, &targets, WaitMode::Any, Deadline::Never, Interruptible::No)).map(|reply| assert!(matches!(reply, Reply::Wait(_)), "待機の返答が {reply:?}")),
                    })
                }
                LifeOp::Signal(at) => taken(match via {
                    Via::Methods => k.signal(owners[at], object, SignalOp::Add(1)).map(|_| ()),
                    Via::Input => k.apply(Input::Signal(owners[at], object, SignalOp::Add(1))).map(|reply| assert!(matches!(reply, Reply::Count(_)), "信号の返答が {reply:?}")),
                }),
                LifeOp::IoPrepare => {
                    io.is_none() && {
                        let links = IoLinks::NONE.with_notify(object);
                        let prepared = match via {
                            Via::Methods => k.prepare_io(owners[1], links),
                            Via::Input => k.apply(Input::PrepareIo(owners[1], links)).map(|reply| {
                                let Reply::Io(made) = reply else { panic!("I/O の準備の返答が {reply:?}") };
                                made
                            }),
                        };
                        match prepared {
                            Ok(made) => {
                                io = Some(made);
                                true
                            }
                            Err(Error::Refused(_) | Error::Stale(_)) => false,
                            Err(other) => panic!("I/O の準備が {other:?} で失敗した"),
                        }
                    }
                }
                LifeOp::IoRelease => {
                    let released = io.is_some_and(|io| taken(done(via, &mut k, Input::ReleaseIo(io), |k| k.release_io(io))));
                    if released {
                        io = None;
                    }
                    released
                }
            };
            if !accepted {
                assert!(last, "受け付けたはずの操作を、やり直したら受け付けなかった: {path:?}");
                return None;
            }
            for effect in drain(&mut k) {
                if effect == (Effect::ObjectReclaimed { object }) {
                    reclaims = reclaims.checked_add(1).unwrap();
                }
            }
            // 資源が無くなった後は、最後に見た数を持ち続ける。
            count = k.observe().signal_count(object).unwrap_or(count);
        }
        audited(&k);
        let holds: Vec<u32> = owners.iter().map(|owner| k.processes.get(*owner).map_or(0, |owner| owner.objects.count_of(object))).collect();
        let alive: Vec<bool> = owners.iter().map(|owner| k.processes.get(*owner).is_some()).collect();
        // 公開の照会 object_holds は、プロセスが持つ数を返す (持たなければ 0)。オブジェクトが無ければ、次にプロセスが
        // 無ければ古い ID。
        let present = k.objects.get(object).is_some();
        for ((owner, count), on) in owners.iter().zip(&holds).zip(&alive) {
            match (k.object_holds(*owner, object), *count, *on) {
                (Ok(seen), count, true) if seen == count && present => {}
                (Err(Error::Stale(Tag::Object)), 0, _) if !present => {}
                (Err(Error::Stale(Tag::Process)), 0, false) if present => {}
                (seen, count, on) => panic!("object_holds が {seen:?} (持つ数は {count}、プロセスが生きているか {on})"),
            }
        }
        let waiting = k.threads.get(waiter).is_some_and(|thread| matches!(thread.run, Run::Blocked(_)));
        let entry = k.objects.get(object);
        let per_process = |cells: Vec<String>| format!("(P :> {} @@ Q :> {})", cells[0], cells[1]);
        Some(state_text(vec![
            format!("holds = {}", per_process(holds.iter().map(u32::to_string).collect())),
            format!("alive = {}", per_process(alive.iter().map(|on| truth(*on).to_owned()).collect())),
            format!("waiting = {}", truth(waiting)),
            format!("io = {}", truth(io.is_some_and(|io| k.ios.get(io).is_some()))),
            format!("count = {count}"),
            format!("handles = {}", entry.map_or(0, |object| object.handles)),
            format!("pins = {}", entry.map_or(0, |object| object.pins)),
            format!("object = {}", quoted(if entry.is_some() { "Live" } else { "Gone" })),
            format!("reclaims = {reclaims}"),
            // 実装は保持していないプロセスの名指しを受け付けない。受け付ければ、モデルに無い遷移として突き合わせで落ちる。
            format!("trespass = {}", truth(false)),
        ]))
    }
}

/// tla/ObjectLife.tla の状態と遷移は、`Kernel` の資源の保持・固定・破棄の動きそのものである。
#[test]
fn the_object_model_and_the_kernel_take_the_same_steps() {
    conform::<ObjectLife>();
}

// ---- ChannelWait ----

/// tla/ChannelWait.cfg の Cap (バイト)。
const CAP: u32 = 2;
const ENDS: [&str; 2] = ["r", "w"];

#[derive(Clone, Copy, Debug)]
enum ChannelOp {
    /// スレッドが、`ORDERS` の一つ (0 は読める通知、1 は書ける通知) を対象の列として待機を始める。
    Wait(usize, usize, WaitMode),
    /// 1 か 2 バイトを送る。
    Send(usize),
    /// 1 か 2 バイトを受け取る。
    Receive(usize),
    /// 端の保持を外す (`release_channel`)。
    Close(End),
}

struct ChannelWait;

impl Driven for ChannelWait {
    type Op = ChannelOp;
    const NAME: &'static str = "ChannelWait";

    fn ops() -> Vec<ChannelOp> {
        let mut ops = Vec::new();
        for thread in 0..2 {
            for order in 0..ORDERS.len() {
                ops.push(ChannelOp::Wait(thread, order, WaitMode::Any));
                ops.push(ChannelOp::Wait(thread, order, WaitMode::All));
            }
        }
        ops.extend([ChannelOp::Send(1), ChannelOp::Send(2), ChannelOp::Receive(1), ChannelOp::Receive(2)]);
        ops.extend([ChannelOp::Close(End::Send), ChannelOp::Close(End::Receive)]);
        ops
    }

    fn run(path: &[ChannelOp]) -> Option<String> {
        let mut k = kernel(1);
        let p = process(&mut k);
        let ts: [ThreadId; 2] = threads(&mut k, p);
        for thread in ts {
            assert_eq!(trap(&mut k), thread);
        }
        let made: ChannelCreated = k.create_channel(p, ChannelSpec::stream(CAP)).unwrap();
        let (c, ends) = (made.channel(), [made.readable(), made.writable()]);
        // 通知は通信路より長く保持する (モデルの通知の寿命は通信路の寿命と別)。
        for end in ends {
            k.retain_object(p, end).unwrap();
        }
        let levels = |k: &Kernel| ends.map(|end| k.observe().signal_count(end).unwrap());
        let mut want: [Option<(usize, WaitMode)>; 2] = [None; 2];
        let mut result: [Option<(WaitOutcome, [u64; 2])>; 2] = [None; 2];
        for (op, last) in path.iter().zip((1..=path.len()).rev().map(|left| left == 1)) {
            let accepted = match *op {
                ChannelOp::Wait(at, order, mode) => {
                    let targets: Vec<ObjectId> = ORDERS[order].iter().map(|end| ends[*end]).collect();
                    let idle = !matches!(k.threads.get(ts[at]).map(|thread| &thread.run), Some(Run::Blocked(_)));
                    idle && match k.wait(ts[at], &targets, mode, Deadline::Never, Interruptible::No) {
                        Ok(started) => {
                            want[at] = Some((order, mode));
                            result[at] = match started {
                                WaitStart::Done(outcome) => Some((outcome, levels(&k))),
                                WaitStart::Blocked => None,
                            };
                            true
                        }
                        Err(Error::Refused(_) | Error::Stale(_)) => false,
                        Err(other) => panic!("待機が {other:?} で失敗した"),
                    }
                }
                ChannelOp::Send(bytes) => match k.send(p, c, &b"xy"[..bytes], None) {
                    Ok(Sent::Accepted(_)) => true,
                    Ok(Sent::Full | Sent::NoReceiver) | Err(Error::Stale(Tag::Channel) | Error::Refused(Refusal::NotHeld)) => false,
                    other => panic!("送信が {other:?} になった"),
                },
                ChannelOp::Receive(room) => match k.receive(p, c, &mut [0u8; 2][..room]) {
                    Ok(Received::Data { .. }) => true,
                    Ok(Received::Empty | Received::Ended) | Err(Error::Stale(Tag::Channel) | Error::Refused(Refusal::NotHeld)) => false,
                    other => panic!("受信が {other:?} になった"),
                },
                ChannelOp::Close(end) => match k.release_channel(p, c, end) {
                    Ok(()) => true,
                    Err(Error::Stale(Tag::Channel) | Error::Refused(Refusal::NotHeld)) => false,
                    Err(other) => panic!("端を閉じるのが {other:?} で失敗した"),
                },
            };
            if !accepted {
                assert!(last, "受け付けたはずの操作を、やり直したら受け付けなかった: {path:?}");
                return None;
            }
            let after = levels(&k);
            for effect in drain(&mut k) {
                let Effect::WaitDone { thread, outcome } = effect else { panic!("思いがけない Effect: {effect:?}") };
                let at = ts.iter().position(|t| *t == thread).unwrap();
                result[at] = Some((outcome, after));
            }
        }
        audited(&k);
        let [readable, writable] = levels(&k);
        let phase: Vec<bool> = ts.iter().map(|t| matches!(k.threads.get(*t).map(|thread| &thread.run), Some(Run::Blocked(_)))).collect();
        let show_want = |want: &Option<(usize, WaitMode)>| match want {
            None => "<<<<>>, \"Any\">>".to_owned(),
            Some((order, mode)) => {
                let list: Vec<String> = ORDERS[*order].iter().map(|end| quoted(ENDS[*end])).collect();
                let mode = match mode {
                    WaitMode::Any => "Any",
                    WaitMode::All => "All",
                };
                format!("<<<<{}>>, {}>>", list.join(", "), quoted(mode))
            }
        };
        let show_result = |result: &Option<(WaitOutcome, [u64; 2])>| {
            quoted(match result {
                None => "none",
                Some((WaitOutcome::Signaled { index: 0 }, _)) => "s0",
                Some((WaitOutcome::Signaled { index: 1 }, _)) => "s1",
                Some((WaitOutcome::AllSignaled, _)) => "all",
                Some((other, _)) => panic!("思いがけない結果: {other:?}"),
            })
        };
        let show_seen = |result: &Option<(WaitOutcome, [u64; 2])>| match result {
            None => "<<>>".to_owned(),
            Some((_, [r, w])) => format!("<<{r}, {w}>>"),
        };
        channel_queries(&k, p, c, ends);
        // 回収した通信路は、中身も端も 0 として見る。
        let (queued, senders, receivers) = match k.channels.get(c) {
            Some(entry) => (k.observe().channel_queued(c).unwrap(), entry.senders, entry.receivers),
            None => (0, 0, 0),
        };
        Some(state_text(vec![
            format!("queued = {queued}"),
            format!("senders = {senders}"),
            format!("receivers = {receivers}"),
            format!("readable = {readable}"),
            format!("writable = {writable}"),
            format!("phase = {}", per_thread(&phase, |waiting| quoted(if *waiting { "waiting" } else { "idle" }))),
            format!("want = {}", per_thread(&want, show_want)),
            format!("result = {}", per_thread(&result, show_result)),
            format!("seen = {}", per_thread(&result, show_seen)),
        ]))
    }
}

/// tla/ChannelWait.tla の状態と遷移は、`Kernel` の通信路の通知と待機の動きそのものである。
#[test]
fn the_channel_model_and_the_kernel_take_the_same_steps() {
    conform::<ChannelWait>();
}

// ---- Timers ----

/// tla/Timers.cfg の MaxTime と MaxCount。
const MAX_TIME: u64 = 3;
const MAX_COUNT: u64 = 2;
/// タイマごとの、モデルが選ぶ周期 (0 は一度だけ)。tla/Timers.tla の `Periods`。
const PERIODS: [&[u64]; 2] = [&[0, 1], &[1, 2]];

/// モデルの時刻。モデルの 1 は、周期の下限と同じ長さである。
fn tick(time: u64) -> Instant {
    Instant::from_nanos(time.checked_mul(Limits::DEFAULT.min_period().get().nanos()).unwrap())
}

/// 実装の時刻を、モデルの時刻へ直す。
fn ticks(at: Instant) -> u64 {
    let unit = Limits::DEFAULT.min_period().get().nanos();
    assert_eq!(at.nanos().checked_rem(unit), Some(0), "モデルの時刻の刻みに乗っていない: {at:?}");
    at.nanos().checked_div(unit).unwrap()
}

#[derive(Clone, Copy, Debug)]
enum TimerOp {
    /// タイマ (0 は T1、1 は T2) を、時刻と周期 (0 は一度だけ) で設定する。
    Arm(usize, u64, u64),
    Disarm(usize),
    /// 資源 a を待つ。0 は期限なし、他は期限の時刻。
    Wait(u64),
    Advance(u64),
}

struct Timers;

impl Timers {
    /// 仕事の目安が `batch` の `Kernel` で `path` を行う。`advance` は、残りがある間、同じ時刻で呼び直す。
    fn run_with(path: &[TimerOp], batch: core::num::NonZeroU32) -> Option<String> {
        let mut k = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_advance_batch(batch)).unwrap().0;
        let p = process(&mut k);
        let [waiter]: [ThreadId; 1] = threads(&mut k, p);
        assert_eq!(trap(&mut k), waiter);
        let objects = [(); 2].map(|()| k.create_object(p, SignalSpec::new(SignalMode::Consume, MAX_COUNT)).unwrap());
        let timers = objects.map(|object| k.create_timer(p, object).unwrap());
        drain(&mut k);
        // 実装に無い、モデルの中だけの履歴: 設定した時刻、現在以前への設定か、そのときの登録順。
        let mut origin = [0u64; 2];
        let mut past = [false; 2];
        let mut booked: [Option<u64>; 2] = [None; 2];
        let mut outcome = "None";
        let mut fired = 0u32;
        let name = |outcome: WaitOutcome| match outcome {
            WaitOutcome::Signaled { index: 0 } => "Signaled",
            WaitOutcome::TimedOut => "TimedOut",
            WaitOutcome::Signaled { .. } | WaitOutcome::AllSignaled | WaitOutcome::Interrupted => panic!("筋書きに無い待機の結果 {outcome:?}"),
        };
        for (op, last) in path.iter().zip((1..=path.len()).rev().map(|left| left == 1)) {
            fired = 0;
            let accepted = match *op {
                TimerOp::Arm(at, time, period) => {
                    let every = (period != 0).then(|| Period::new(Duration::from_nanos(tick(period).nanos())).unwrap());
                    let now = ticks(k.now);
                    k.arm_timer(timers[at], tick(time), every).unwrap();
                    origin[at] = time;
                    past[at] = time <= now;
                    booked[at] = k.timers.get(timers[at]).unwrap().armed.map(|armed| armed.booking.seq);
                    true
                }
                TimerOp::Disarm(at) => k.disarm_timer(timers[at]).unwrap(),
                TimerOp::Wait(limit) => {
                    let idle = matches!(k.threads.get(waiter).unwrap().run, Run::Servicing);
                    idle && {
                        let until = if limit == 0 { Deadline::Never } else { Deadline::At(tick(limit)) };
                        outcome = match k.wait(waiter, &objects[..1], WaitMode::Any, until, Interruptible::No).unwrap() {
                            WaitStart::Done(done) => name(done),
                            WaitStart::Blocked => "None",
                        };
                        true
                    }
                }
                TimerOp::Advance(to) => match k.advance(tick(to)) {
                    Err(Error::Refused(Refusal::TimeReversed)) => false,
                    first => {
                        let mut step = first.unwrap();
                        loop {
                            fired = fired.checked_add(step.fired()).unwrap();
                            assert!(step.reached() <= tick(to));
                            if !step.more() {
                                break;
                            }
                            audited(&k);
                            step = k.advance(tick(to)).unwrap();
                        }
                        true
                    }
                },
            };
            if !accepted {
                assert!(last, "受け付けたはずの操作を、やり直したら受け付けなかった: {path:?}");
                return None;
            }
            for effect in drain(&mut k) {
                match effect {
                    Effect::WaitDone { thread, outcome: done } if thread == waiter => outcome = name(done),
                    other @ (Effect::WaitDone { .. }
                    | Effect::Interrupt { .. }
                    | Effect::ThreadExited { .. }
                    | Effect::ProcessExited { .. }
                    | Effect::ProcessReclaimed { .. }
                    | Effect::ObjectReclaimed { .. }
                    | Effect::BackingReclaimed { .. }
                    | Effect::IoSubmit { .. }
                    | Effect::IoCancel { .. }) => panic!("筋書きに無い Effect {other:?}"),
                }
            }
            // 起きたスレッドは、もう一度待てるように、サービス中へ戻す。
            if matches!(k.threads.get(waiter).unwrap().run, Run::Ready) {
                assert_eq!(trap(&mut k), waiter);
            }
            for at in 0..2 {
                let now = k.timers.get(timers[at]).unwrap().armed.map(|armed| armed.booking.seq);
                if now.is_none() {
                    origin[at] = 0;
                }
                // 登録順が変わっていれば、通知して次回を登録し直している。
                if now != booked[at] {
                    past[at] = false;
                    booked[at] = now;
                }
            }
        }
        audited(&k);
        let armed = timers.map(|timer| k.timers.get(timer).unwrap().armed);
        let period = armed.map(|armed| armed.and_then(|armed| armed.period).map_or(0, |period| ticks(Instant::from_nanos(period.get().nanos()))));
        let fires: Vec<u64> = (0..2)
            .map(|at| match (armed[at], period[at]) {
                (None, _) | (Some(_), 0) => 0,
                (Some(armed), period) => ticks(armed.booking.at).checked_sub(origin[at]).unwrap().checked_div(period).unwrap(),
            })
            .collect();
        // 期限の列を登録順に読む。
        let mut due: Vec<DueEntry> = k.due.iter().copied().collect();
        due.sort_unstable_by_key(|entry| entry.seq);
        let book: Vec<String> = due
            .iter()
            .map(|entry| {
                let who = match entry.what {
                    Due::Wait(thread) if thread == waiter => "W",
                    Due::Timer(timer) if timer == timers[0] => "T1",
                    Due::Timer(timer) if timer == timers[1] => "T2",
                    Due::Wait(_) | Due::Timer(_) => panic!("筋書きに無い期限 {entry:?}"),
                };
                format!("<<{who}, {}>>", ticks(entry.at))
            })
            .collect();
        let (waiting, limited) = match &k.threads.get(waiter).unwrap().run {
            Run::Blocked(wait) => (true, wait.due.is_some()),
            Run::Servicing => (false, false),
            Run::Ready | Run::Running { .. } => panic!("タイマの筋書きに無い状態"),
        };
        let per_timer = |cells: [String; 2]| format!("(T1 :> {} @@ T2 :> {})", cells[0], cells[1]);
        let counts = objects.map(|object| k.observe().signal_count(object).unwrap());
        Some(state_text(vec![
            format!("now = {}", ticks(k.now)),
            format!("book = <<{}>>", book.join(", ")),
            format!("on = {}", per_timer(armed.map(|armed| truth(armed.is_some()).to_owned()))),
            format!("per = {}", per_timer(period.map(|period| period.to_string()))),
            format!("origin = {}", per_timer(origin.map(|at| at.to_string()))),
            format!("fires = {}", per_timer([fires[0].to_string(), fires[1].to_string()])),
            format!("past = {}", per_timer(past.map(|past| truth(past).to_owned()))),
            format!("count = [a |-> {}, b |-> {}]", counts[0], counts[1]),
            format!("waiting = {}", truth(waiting)),
            format!("limited = {}", truth(limited)),
            format!("outcome = {}", quoted(outcome)),
            format!("fired = {fired}"),
            // 実装は登録順を飛ばさない。飛ばせば、期限の列か待機の結果がモデルと食い違い、突き合わせで落ちる。
            format!("overtook = {}", truth(false)),
        ]))
    }
}

impl Driven for Timers {
    type Op = TimerOp;
    const NAME: &'static str = "Timers";

    fn ops() -> Vec<TimerOp> {
        let mut ops = Vec::new();
        for (at, periods) in PERIODS.iter().enumerate() {
            for time in 0..=MAX_TIME {
                ops.extend(periods.iter().map(|period| TimerOp::Arm(at, time, *period)));
            }
            ops.push(TimerOp::Disarm(at));
        }
        ops.extend((0..=MAX_TIME).flat_map(|time| [TimerOp::Wait(time), TimerOp::Advance(time)]));
        ops
    }

    /// 仕事の目安が 1 の `Kernel` (期限の時刻が変わるたびに区切る) と、既定の `Kernel` (区切らない) の両方で行う。
    /// 区切り方で結果が変わってはならない。
    fn run(path: &[TimerOp]) -> Option<String> {
        let split = Timers::run_with(path, core::num::NonZeroU32::MIN);
        let whole = Timers::run_with(path, Limits::DEFAULT.advance_batch());
        assert_eq!(split, whole, "advance を区切ると結果が変わった: {path:?}");
        whole
    }
}

/// tla/Timers.tla の状態と遷移は、`Kernel` の期限の列とタイマの動きそのものである。モデルは期限を一つずつ
/// 処理し、実装はまとめて進める (`Kernel::coast`)。
#[test]
fn the_timer_model_and_the_kernel_take_the_same_steps() {
    conform::<Timers>();
}

// ---- Quota ----

/// tla/Quota.cfg の MaxCount と MaxQuota。モデルの MaxQuota は「割り当てなし」も表す (数が MaxCount を超えないので、
/// それ以上の割り当てと区別が付かない)。
const MAX_TIMERS: u32 = 3;
const MAX_QUOTA: u32 = 3;

#[derive(Clone, Copy, Debug)]
enum QuotaOp {
    /// プロセス (0 は P、1 は Q) がタイマを一つ作る。
    Create(usize),
    /// プロセスが最後に作ったタイマを破棄する。
    Drop(usize),
    /// プロセスのタイマの割り当てを設定する。
    Set(usize, u32),
}

struct Quotas;

impl Driven for Quotas {
    type Op = QuotaOp;
    const NAME: &'static str = "Quota";

    fn ops() -> Vec<QuotaOp> {
        (0..2).flat_map(|at| [QuotaOp::Create(at), QuotaOp::Drop(at)].into_iter().chain((0..=MAX_QUOTA).map(move |quota| QuotaOp::Set(at, quota)))).collect()
    }

    fn run(path: &[QuotaOp]) -> Option<String> {
        let mut k = kernel(1);
        let owners = [process(&mut k), process(&mut k)];
        let targets = owners.map(|owner| k.create_object(owner, SignalSpec::new(SignalMode::Consume, 1)).unwrap());
        drain(&mut k);
        let mut made: [Vec<TimerId>; 2] = [Vec::new(), Vec::new()];
        // 実装に無い、モデルの中だけの履歴: 割り当てを最後に設定したときの数。
        let mut floor = [0u32; 2];
        let charged = |k: &Kernel, at: usize| k.processes.get(owners[at]).unwrap().charged.timers;
        for (op, last) in path.iter().zip((1..=path.len()).rev().map(|left| left == 1)) {
            let accepted = match *op {
                QuotaOp::Create(at) => {
                    charged(&k, at) < MAX_TIMERS
                        && match k.create_timer(owners[at], targets[at]) {
                            Ok(timer) => {
                                made[at].push(timer);
                                true
                            }
                            Err(Error::Exhausted(Resource::Timers)) => false,
                            Err(other) => panic!("タイマを作る操作が {other:?} で失敗した"),
                        }
                }
                QuotaOp::Drop(at) => made[at].last().is_some_and(|timer| taken(k.drop_timer(*timer))) && made[at].pop().is_some(),
                QuotaOp::Set(at, quota) => {
                    let now = k.quota(owners[at]).unwrap().with_timers(quota);
                    k.set_quota(owners[at], now).unwrap();
                    floor[at] = charged(&k, at);
                    true
                }
            };
            if !accepted {
                assert!(last, "受け付けたはずの操作を、やり直したら受け付けなかった: {path:?}");
                return None;
            }
            assert_eq!(drain(&mut k), [], "タイマを作り、破棄し、割り当てを変える操作は Effect を出さない");
        }
        audited(&k);
        let per_process = |cells: [String; 2]| format!("(P :> {} @@ Q :> {})", cells[0], cells[1]);
        let counts = [charged(&k, 0), charged(&k, 1)];
        assert_eq!(counts.map(|count| usize::try_from(count).unwrap()), [made[0].len(), made[1].len()]);
        let quotas = owners.map(|owner| k.quota(owner).unwrap().timers().min(MAX_QUOTA));
        Some(state_text(vec![
            format!("count = {}", per_process(counts.map(|count| count.to_string()))),
            format!("quota = {}", per_process(quotas.map(|quota| quota.to_string()))),
            format!("floor = {}", per_process(floor.map(|floor| floor.to_string()))),
            // 実装は割り当てを超えて増やさず、既にあるものを取り上げない。そうすれば、モデルに無い状態か遷移として落ちる。
            format!("overrun = {}", truth(false)),
            format!("taken = {}", truth(false)),
        ]))
    }
}

/// tla/Quota.tla の状態と遷移は、`Kernel` のタイマの割り当ての動きそのものである。
#[test]
fn the_quota_model_and_the_kernel_take_the_same_steps() {
    conform::<Quotas>();
}

// ---- Mappings ----

/// tla/Mappings.cfg の Pages と MaxQuota。モデルの MaxQuota は「割り当てなし」も表す (数が Pages を超えないので、
/// それ以上の割り当てと区別が付かない)。
const MAP_PAGES: u64 = 3;
const MAP_QUOTA: u32 = 3;

#[derive(Clone, Copy, Debug)]
enum MapOp {
    /// 頁 `.0` から `.1` までへ置く。見せ方 `.2` (0 は予約だけ、1 と 2 は実体の頁 = アドレスの頁 + 見せ方 - 1)、権限 `.3`。
    Map(u64, u64, u64, u8),
    /// 頁 `.0` から `.1` までを外す。
    Unmap(u64, u64),
    /// 頁 `.0` から `.1` までの権限を `.2` にする。
    Protect(u64, u64, u8),
    /// マッピングの数の割り当てを設定する。
    Set(u32),
    /// 頁 `.0` から `.1` までの書き込み時の複製を、自分だけの実体 (見せ方 3) へ差し替える。
    Privatize(u64, u64),
}

/// モデルの権限の番号 (0 なし、1 読む、2 読み書き、3 読むだけの書き込み時の複製)。
const MAP_PROTS: [Prot; 4] = [Prot::NONE, Prot::READ, Prot::READ_WRITE, Prot::READ.copy_on_write()];

fn map_prot(number: u8) -> Prot {
    *MAP_PROTS.get(usize::from(number)).unwrap_or_else(|| panic!("モデルに無い権限 {number}"))
}

fn map_prot_number(prot: Prot) -> u8 {
    MAP_PROTS.iter().position(|known| *known == prot).and_then(|at| u8::try_from(at).ok()).unwrap_or_else(|| panic!("モデルに無い権限 {prot:?}"))
}

fn page_range(first: u64, last: u64) -> GuestRange {
    let pages = last.checked_sub(first).and_then(|span| span.checked_add(1)).unwrap();
    GuestRange::new(GuestAddr::new(first.checked_mul(PAGE).unwrap()), pages.checked_mul(PAGE).unwrap()).unwrap()
}

struct Mappings;

impl Driven for Mappings {
    type Op = MapOp;
    const NAME: &'static str = "Mappings";

    fn ops() -> Vec<MapOp> {
        let ranges: Vec<(u64, u64)> = (0..MAP_PAGES).flat_map(|first| (first..MAP_PAGES).map(move |last| (first, last))).collect();
        let mut ops = Vec::new();
        for &(first, last) in &ranges {
            for source in 0..3 {
                ops.extend([1, 2, 3].map(|prot| MapOp::Map(first, last, source, prot)));
            }
            ops.push(MapOp::Unmap(first, last));
            ops.extend([1, 2, 3].map(|prot| MapOp::Protect(first, last, prot)));
            ops.push(MapOp::Privatize(first, last));
        }
        ops.extend((0..=MAP_QUOTA).map(MapOp::Set));
        ops
    }

    fn run(path: &[MapOp]) -> Option<String> {
        let mut k = kernel(1);
        let p = process(&mut k);
        // 実体は、見せ方 2 で最後の頁まで見せられる長さ。
        let backing = k.create_backing(p, (MAP_PAGES + 1) * PAGE).unwrap();
        // 書き込み時の複製を写す先 (見せ方 3)。実体の頁 = アドレスの頁。
        let private = k.create_backing(p, MAP_PAGES * PAGE).unwrap();
        drain(&mut k);
        // 最後に行った操作 (モデルの done)。
        let done = match path.last() {
            None => [0; 5],
            Some(MapOp::Map(first, end, source, prot)) => [1, *first, *end, *source, u64::from(*prot)],
            Some(MapOp::Unmap(first, end)) => [2, *first, *end, 0, 0],
            Some(MapOp::Protect(first, end, prot)) => [3, *first, *end, u64::from(*prot), 0],
            Some(MapOp::Set(quota)) => [4, u64::from(*quota), 0, 0, 0],
            Some(MapOp::Privatize(first, end)) => [5, *first, *end, 0, 0],
        };
        let mut generation: MapGen = k.map_generation(p).unwrap();
        for (op, last) in path.iter().zip((1..=path.len()).rev().map(|left| left == 1)) {
            let before = map_list(&k, p);
            let result = match *op {
                MapOp::Map(first, end, source, prot) => {
                    let source = match source {
                        0 => MapSource::Reserved,
                        shift => MapSource::Backing { backing, offset: BackingOffset::new(first.checked_add(shift).and_then(|page| page.checked_sub(1)).and_then(|page| page.checked_mul(PAGE)).unwrap()) },
                    };
                    k.map(p, page_range(first, end), source, map_prot(prot)).map(|_| ())
                }
                MapOp::Unmap(first, end) => k.unmap(p, page_range(first, end)).map(|_| ()),
                MapOp::Protect(first, end, prot) => k.protect(p, page_range(first, end), map_prot(prot)).map(|_| ()),
                MapOp::Set(quota) => {
                    let now = k.quota(p).unwrap().with_mappings(quota);
                    k.set_quota(p, now).map(|_| ())
                }
                MapOp::Privatize(first, end) => privatize_both_ways(&mut k, p, page_range(first, end), private, BackingOffset::new(first.checked_mul(PAGE).unwrap())),
            };
            let accepted = match result {
                Ok(()) => true,
                Err(Error::Exhausted(Resource::Mappings) | Error::Refused(Refusal::Overlap | Refusal::NotMapped | Refusal::NotBacked | Refusal::NotCopyOnWrite | Refusal::SameBacking)) => false,
                Err(other) => panic!("{op:?} が {other:?} で失敗した"),
            };
            if !accepted {
                assert!(last, "受け付けたはずの操作を、やり直したら受け付けなかった: {path:?}");
                return None;
            }
            assert_eq!(drain(&mut k), [], "スレッドの無いプロセスのマッピングの操作は Effect を出さない");
            // アドレス空間の世代は減らず、マッピングの列が変われば進む。
            let now: MapGen = k.map_generation(p).unwrap();
            let after = map_list(&k, p);
            assert!(now.get() >= generation.get() && (before == after || now.get() > generation.get()), "マッピングの列が変わったのに世代が進まない: {op:?}");
            generation = now;
        }
        audited(&k);
        mapping_queries(&k, p, backing);
        let space = &k.processes.get(p).unwrap().space;
        let maps: Vec<String> = space
            .maps
            .iter()
            .map(|mapping| {
                let (first, end) = (mapping.start / PAGE, mapping.last / PAGE);
                let source = match mapping.source {
                    MapSource::Reserved => 0,
                    MapSource::Backing { backing: shown, offset } if shown == private => {
                        assert_eq!(offset.get() / PAGE, first, "自分だけの実体は、アドレスの頁と同じ頁を見せる");
                        3
                    }
                    MapSource::Backing { offset, .. } => (offset.get() / PAGE).checked_add(1).and_then(|page| page.checked_sub(first)).unwrap(),
                };
                format!("<<{first}, {end}, {}, {source}>>", map_prot_number(mapping.prot))
            })
            .collect();
        let quota = k.quota(p).unwrap().mappings().min(MAP_QUOTA);
        Some(state_text(vec![
            format!("maps = <<{}>>", maps.join(", ")),
            format!("quota = {quota}"),
            // 実装は割り当てを超えて増やさず、範囲とその両隣の外をまとめない。そうすれば、モデルに無い状態か遷移として落ちる。
            format!("overrun = {}", truth(false)),
            format!("stray = {}", truth(false)),
            format!("done = <<{}>>", done.map(|value| value.to_string()).join(", ")),
        ]))
    }
}

/// 中身が全て 0 の内容の置き場 (書いたものは捨てる)。突き合わせは内容を見ない。
struct Zeros;

impl Contents for Zeros {
    fn read(&self, _: BackingId, _: BackingOffset, out: &mut [u8]) -> Result<(), HostError> {
        out.fill(0);
        Ok(())
    }

    fn write(&mut self, _: BackingId, _: BackingOffset, _: &[u8]) -> Result<(), HostError> {
        Ok(())
    }
}

/// 知らされた変更の数。
#[derive(Default)]
struct Told(usize);

impl SpaceObserver for Told {
    fn changed(&mut self, _: ProcessId, _: MapGen, _: MapChange) {
        self.0 = self.0.checked_add(1).unwrap();
    }

    fn cleared(&mut self, _: ProcessId) {
        panic!("マッピングの突き合わせでプロセスは消えない");
    }
}

/// 書き込み時の複製の差し替えを、準備の口 (`prepare_privatize`) と比べながら行う。範囲の先頭の頁が偶数なら
/// 内容を写して知らせる口 (`privatize_observed`) で、奇数なら `Kernel::privatize` で直に行い、両方の口が
/// モデルの同じ遷移を通る。準備が拒むものは差し替えも同じ理由で拒み、準備が通したものは差し替えも通る。
fn privatize_both_ways(k: &mut Kernel, p: ProcessId, range: GuestRange, private: BackingId, offset: BackingOffset) -> Result<(), Error> {
    let prepared = k.prepare_privatize(p, range, private, offset);
    let mut told = Told::default();
    let done = if (range.start().get() / PAGE).is_multiple_of(2) {
        privatize_observed(k, &mut Zeros, &mut told, p, range, private, offset).map_err(|error| match error {
            PrivatizeError::Kernel(error) => error,
            PrivatizeError::Host(error) => panic!("内容の置き場は失敗しない: {error:?}"),
        })
    } else {
        let done = k.privatize(p, range, private, offset);
        told.0 = usize::from(done.is_ok());
        done
    };
    assert_eq!(prepared.err(), done.as_ref().err().copied(), "準備と差し替えの答えが違う");
    assert_eq!(told.0, usize::from(done.is_ok()), "差し替えは、受け付けたときだけ一度知らせる");
    done.map(|_| ())
}

/// プロセスのマッピングの列を (先頭, 末尾, 許可, 元) の組で写す。操作の前後で世代が進んだかを比べるのに使う。
fn map_list(k: &Kernel, p: ProcessId) -> Vec<(u64, u64, Prot, MapSource)> {
    k.processes.get(p).unwrap().space.maps.iter().map(|m| (m.start, m.last, m.prot, m.source)).collect()
}

/// マッピングの公開の照会 (next_mapping・mapping_at・translate・mapped_bytes・find_free・backing_len・backing_holds・
/// executable_views) が、プロセスのマッピングの列 (モデルの maps に写すもの) から一つずつ数え直した答えと同じ。
fn mapping_queries(k: &Kernel, p: ProcessId, backing: BackingId) {
    let maps: Vec<(GuestRange, Prot, MapSource)> = k.processes.get(p).unwrap().space.maps.iter().map(|m| (page_range(m.start / PAGE, m.last / PAGE), m.prot, m.source)).collect();
    // 列を先頭から辿る。
    let mut listed = Vec::new();
    let mut from = GuestAddr::new(0);
    while let Some(info) = k.next_mapping(p, from).unwrap() {
        let info: MappingInfo = info;
        listed.push((info.range(), info.prot(), info.source()));
        let Some(next) = info.range().last().get().checked_add(1) else { break };
        from = GuestAddr::new(next);
    }
    assert_eq!(listed, maps, "next_mapping で辿った列が、マッピングの列と違う");
    let containing = |page: u64| maps.iter().copied().find(|(range, _, _)| range.contains(page_range(page, page).start()));
    let mut backed = 0u64;
    for (range, _, source) in &maps {
        if matches!(source, MapSource::Backing { .. }) {
            backed = backed.checked_add(range.byte_len().unwrap()).unwrap();
        }
    }
    assert_eq!(k.mapped_bytes(p), Ok(backed));
    for page in 0..MAP_PAGES {
        let at = page_range(page, page).start();
        let found = k.mapping_at(p, at).unwrap().map(|info: MappingInfo| (info.range(), info.prot(), info.source()));
        assert_eq!(found, containing(page), "mapping_at が頁 {page} を含むマッピングを返さない");
        let one = GuestRange::new(at, PAGE).unwrap();
        let translated: Result<Span, MemFault> = k.translate(p, one, Access::Read).unwrap();
        match (containing(page), translated) {
            (None, Err(fault)) => assert_eq!((fault.addr(), fault.kind()), (at, MemFaultKind::Unmapped)),
            (Some((_, _, MapSource::Reserved)), Err(fault)) => assert_eq!((fault.addr(), fault.kind()), (at, MemFaultKind::Reserved)),
            (Some((range, prot, MapSource::Backing { backing: from, offset })), Ok(span)) => {
                assert!(prot.allows(Access::Read));
                let span: Span = span;
                let within = at.get().checked_sub(range.start().get()).unwrap();
                assert_eq!((span.backing(), span.offset(), span.bytes()), (from, BackingOffset::new(offset.get().checked_add(within).unwrap()), PAGE));
            }
            (expected, got) => panic!("頁 {page} の translate が {got:?} (マッピングは {expected:?})"),
        }
    }
    // 最も低い空きの頁。
    let whole = page_range(0, MAP_PAGES - 1);
    let lowest = (0..MAP_PAGES).find(|page| containing(*page).is_none()).map(|page| page_range(page, page).start());
    assert_eq!(k.find_free(p, PAGE, PageSize::new(PAGE).unwrap(), whole), Ok(lowest));
    assert_eq!(k.backing_len(p, backing), Ok((MAP_PAGES + 1) * PAGE));
    let view: Observe = k.observe();
    assert_eq!(view.backing_len(backing), Ok((MAP_PAGES + 1) * PAGE), "外から見る口と、プロセスとして見る口で、実体の長さが違う");
    assert_eq!(k.backing_holds(p, backing), Ok(1), "マッピングは保持の数を変えない");
    // この筋書きの権限は実行を許さないので、実体のどこにも実行できる見え方は無い。
    let mut views = 0u32;
    k.executable_views(backing, BackingOffset::new(0), (MAP_PAGES + 1) * PAGE, |_, _| views = views.checked_add(1).unwrap()).unwrap();
    assert_eq!(views, 0);
}

/// tla/Mappings.tla の状態と遷移は、`Kernel` のマッピングの数と割り当ての動きそのものである (自前レビュー 282563c §R8)。
#[test]
fn the_mapping_model_and_the_kernel_take_the_same_steps() {
    conform::<Mappings>();
}

#[test]
fn a_dumped_graph_is_read_with_its_variables_in_name_order() {
    let text = "strict digraph DiskGraph {\n\
        nodesep=0.35;\n\
        -5 [label=\"/\\\\ b = ( t1 :> \\\"x\\\" @@\\n  t2 :> 0 )\\n/\\\\ a = 1\",style = filled]\n\
        -5 -> 7 [label=\"\",color=\"black\",fontcolor=\"black\"];\n\
        7 [label=\"/\\\\ b = \\\"y\\\"\\n/\\\\ a = 1\"];\n\
        7 -> 7 [label=\"\",color=\"black\",fontcolor=\"black\"];\n\
        {rank = same; -5;}\n}\n";
    let graph = read_graph(text);
    assert_eq!(graph.initial, "a=1\nb=(t1:>\"x\"@@t2:>0)", "折られた値は一行に詰める");
    assert_eq!(graph.ids.keys().map(String::as_str).collect::<Vec<_>>(), ["a=1\nb=\"y\"", "a=1\nb=(t1:>\"x\"@@t2:>0)"]);
    assert_eq!(graph.edges.len(), 1, "同じ状態への遷移は数えない");
}
