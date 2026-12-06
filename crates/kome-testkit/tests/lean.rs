//! Lean のモデル (lean/Kome/Tlb.lean) と、実際の `Kernel` と `SoftTlb` の突き合わせ。
//!
//! Lean では「操作をどんな順に何回行っても、表に当たるアクセスは今のアドレス空間で許されている」を
//! モデルについて証明している。その証明が実装について何かを言うのは、モデルが実装と同じ動きをする
//! ときだけである。ここでは、種から作った操作の列を両方に行い、操作のたびに次の `Line` が一致する
//! ことを確かめる。
//!
//! - 操作の結果の種類 (受理した、重なりで拒んだ、埋めた、基準の経路と同じ失敗、遅い経路、ほか)。
//! - 全てのプロセスの全ての頁が、読み出しと書き込みで表に当たるか。当たるなら、実体のどの頁か。
//!
//! モデルを実行するのは `mirror` (lean/Mirror.lean)。scripts/ci/lean.sh がビルドし、`KOME_LEAN_MIRROR`
//! でその場所を渡す。渡されなければ何も確かめない (lean.sh は、照合した行が出たことまで見る)。
#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Command;

use kome::{
    Access, AddrWidth, BackingId, BackingOffset, BackingPage, CodePages, Error, ExitCode, GuestAddr, GuestRange, InstanceId, Kernel, Limits,
    AccessError, Both, CodeCache, CodeWatch, LinearContents, LinearLayout, LinearOffset, MapChange, MapGen, MapSource, MemFault, NotFast, PageSize,
    ProcessId, Prot, Refusal, SoftTlb, SpaceObserver, Synced, TlbEntry, TlbWord, Translator, guest_read, guest_write, guest_write_watched,
    map_observed, protect_observed, unmap_observed,
};
use kome::{Input, Reply};
use kome_host_std::FlatStore;
use kome_trace::{Recording, Sealer, contents, replay};
use kome_testkit::noise;

const PAGE: u64 = 0x1000;
/// 表の項目の数。頁の数より少なくして、同じ項目を取り合う頁が出るようにする。
const SLOTS: usize = 4;
const PROCS: usize = 3;
/// 表の頁の大きさを、コードの粒度 (`PAGE`) の倍にするプロセス。モデルでは `wide`。どの頁も表に載らない。
/// 同じ実体を見せる他のプロセスがコードを変換しても、このプロセスから速い経路で書けない (レビュー K2)。
const WIDE: usize = 2;
/// 比べるゲストの頁の数。
const PAGES: u64 = 10;
/// 実体の頁の数。
const SPOTS: u64 = 12;

/// 全ての表へ、同じ変更を知らせる。
struct Tables<'a>(&'a mut [SoftTlb<u32>]);

impl SpaceObserver for Tables<'_> {
    fn changed(&mut self, process: ProcessId, generation: MapGen, change: MapChange) {
        for tlb in self.0.iter_mut() {
            tlb.changed(process, generation, change);
        }
    }

    fn cleared(&mut self, process: ProcessId) {
        for tlb in self.0.iter_mut() {
            tlb.cleared(process);
        }
    }
}

/// 知らされた変更を覚える受け取り手。
struct Told(Vec<(ProcessId, MapChange)>);

impl SpaceObserver for Told {
    fn changed(&mut self, process: ProcessId, _generation: MapGen, change: MapChange) {
        self.0.push((process, change));
    }

    fn cleared(&mut self, _process: ProcessId) {}
}

/// 捨てさせられたコードの範囲を覚えるもの。
#[derive(Default)]
struct Dropped(Vec<(ProcessId, GuestRange)>);

impl CodeCache for Dropped {
    fn invalidate(&mut self, process: ProcessId, range: GuestRange) {
        self.0.push((process, range));
    }

    fn forget(&mut self, _process: ProcessId) {}
}

/// 実装の側の世界。プロセスは番号で呼び、実体は一つ (その頁の番号が、モデルの `spot`)。
struct World {
    kernel: Kernel,
    keeper: ProcessId,
    backing: BackingId,
    layout: LinearLayout,
    code: CodePages,
    translated: BTreeMap<u64, BackingPage>,
    processes: Vec<ProcessId>,
    tlbs: Vec<SoftTlb<u32>>,
    /// 合わせた結果の種類 (突き合わせが空回りしていないことを見る)。
    synced: BTreeSet<String>,
    /// 線形領域の内容 (基準の経路で読み書きする)。
    bytes: Vec<u8>,
    /// 同じ実体の内容を、実体ごとの置き場 (参照ホストの FlatStore) にも持つ。二つの置き場は同じ答えを出す。
    store: FlatStore,
    /// 基準の経路で読み書きした数と、コードを捨てさせた数 (空回りしていないことを見る)。
    accessed: [u64; 3],
    /// 同じ操作を、`Kernel` の入力 ([`Input`]) として記録する。最後に再生して、同じ状態へ着くことを確かめる。
    recording: Recording,
}

fn page_size() -> PageSize {
    PageSize::new(PAGE).unwrap()
}

fn pages(first: u64, count: u64) -> GuestRange {
    GuestRange::new(GuestAddr::new(first * PAGE), count * PAGE).unwrap()
}

impl World {
    fn new() -> World {
        let (mut kernel, _) = Kernel::new(InstanceId::new(1), Limits::DEFAULT).unwrap();
        let (mut recording, _) = Recording::new(InstanceId::new(1), Limits::DEFAULT).unwrap();
        // 実体は、終了しないプロセスが作って持ち続ける。
        let (keeper, exited) = kernel.create_process(AddrWidth::Bits32, page_size()).unwrap();
        assert_eq!(recording.apply(Input::CreateProcess(AddrWidth::Bits32, page_size())), Ok(Reply::Process(keeper, exited)));
        let backing = kernel.create_backing(keeper, SPOTS * PAGE).unwrap();
        assert_eq!(recording.apply(Input::CreateBacking(keeper, SPOTS * PAGE)), Ok(Reply::Backing(backing)));
        let mut layout: LinearLayout = LinearLayout::new(SPOTS * PAGE, page_size());
        assert!(layout.is_empty());
        let placed = layout.place(backing, SPOTS * PAGE).unwrap();
        assert_eq!((layout.capacity(), layout.len(), layout.is_empty()), (SPOTS * PAGE, 1, false));
        assert_eq!(layout.locate(backing), Some((placed, SPOTS * PAGE)), "置いた実体の位置と長さが返らない");
        // 線形領域の上の実体の中身は、零にすると実体の範囲の全てが 0 になる。
        let mut bytes = vec![0xA5u8; usize::try_from(layout.capacity()).unwrap()];
        LinearContents::new(&layout, &mut bytes).zero(backing).unwrap();
        assert!(bytes.iter().all(|byte| *byte == 0), "実体を零にしても 0 でないバイトが残る");
        let accessed = [0; 3];
        let mut store: FlatStore = FlatStore::new();
        assert!(store.is_empty());
        store.create(backing, SPOTS * PAGE).unwrap();
        assert_eq!((store.len(), store.is_empty()), (1, false));
        let code = kernel.code_pages(page_size()).unwrap();
        assert!(matches!(recording.apply(Input::CodePages(page_size())), Ok(Reply::CodePages(_))));
        let mut world =
            World { kernel, keeper, backing, layout, code, translated: BTreeMap::new(), processes: Vec::new(), tlbs: Vec::new(), synced: BTreeSet::new(), bytes, store, accessed, recording };
        for at in 0..PROCS {
            let (process, tlb) = world.fresh(at);
            world.processes.push(process);
            world.tlbs.push(tlb);
        }
        world
    }

    /// `at` 番めの新しいプロセスと、その表。
    fn fresh(&mut self, at: usize) -> (ProcessId, SoftTlb<u32>) {
        let (process, exited) = self.kernel.create_process(AddrWidth::Bits32, page_size()).unwrap();
        self.recorded(Input::CreateProcess(AddrWidth::Bits32, page_size()), Ok(Reply::Process(process, exited)));
        self.kernel.retain_backing(process, self.backing).unwrap();
        self.recorded(Input::RetainBacking(process, self.backing), Ok(Reply::Done));
        let table = if at == WIDE { PageSize::new(2 * PAGE).unwrap() } else { page_size() };
        (process, SoftTlb::new(process, table, SLOTS).unwrap())
    }

    /// 表と、変更を覚える受け取り手と、コードを捨てさせる受け取り手 (`Both` で一つにする) へ知らせながら `act` を行う。
    /// プロセス `p` の範囲 `range` の変更を高々一度知らせ、コードを捨てさせるのは外す変更と権限の変更だけで、
    /// その範囲を捨てさせる。
    fn observed<T>(&mut self, p: usize, range: GuestRange, act: impl FnOnce(&mut Kernel, &mut dyn SpaceObserver) -> T) -> T {
        let mut told = Told(Vec::new());
        let mut watch = CodeWatch::new(Dropped::default());
        let out = {
            let mut both = Both::new(Tables(&mut self.tlbs), Both::new(&mut told, &mut watch));
            act(&mut self.kernel, &mut both)
        };
        assert!(told.0.len() <= 1, "一つの操作で二度知らせた: {:?}", told.0);
        let mut expected = Vec::new();
        for (process, change) in &told.0 {
            let change: &MapChange = change;
            assert_eq!((*process, change.range()), (self.processes[p], range), "知らせた変更の範囲が、操作の範囲と違う");
            assert_eq!(change.invalidates_code(), !matches!(change, MapChange::Mapped { .. }), "コードを捨てるのは、外す変更と権限の変更だけ");
            if change.invalidates_code() {
                expected.push((*process, change.range()));
            }
        }
        assert_eq!(watch.cache().0, expected, "コードを捨てさせた範囲が、知らせた変更と違う");
        out
    }

    /// 基準の経路 (guest_read・guest_write・guest_write_watched) が、表と同じ答えを出す。表が当たる頁は基準の経路でも
    /// 読み書きでき、同じ位置へ届く。当たらない頁への書き込みは、許すマッピングがあるときだけ成功する。
    /// 書いた実体を実行できる権限で見せているマッピングがあれば、そのコードを捨てさせる。
    fn reference_path(&mut self, step: usize) {
        for at in 0..self.tlbs.len() {
            let process = self.processes[at];
            for page in 0..PAGES {
                let addr = GuestAddr::new(page * PAGE + 5);
                let mut one = [0u8];
                let read = guest_read(&self.kernel, &LinearContents::new(&self.layout, &mut self.bytes), process, addr, &mut one);
                let mut kept = [0u8];
                assert_eq!(guest_read(&self.kernel, &self.store, process, addr, &mut kept), read, "二つの置き場で、読めるかが違う");
                assert_eq!(kept, one, "二つの置き場で、読んだ内容が違う");
                if let Some(position) = self.tlbs[at].probe(addr, Access::Read) {
                    assert_eq!(read, Ok(()), "表が当たる頁を、基準の経路で読めない");
                    assert_eq!(one[0], self.bytes[usize::try_from(position.get()).unwrap()], "表と基準の経路で、読んだ内容が違う");
                    self.accessed[0] += 1;
                }
                let value = u8::try_from((step + at + usize::try_from(page).unwrap()) % 251).unwrap();
                let shown = self.kernel.mapping_at(process, addr).unwrap();
                match self.tlbs[at].probe(addr, Access::Write) {
                    Some(position) => {
                        let mut dropped = Dropped::default();
                        let written = guest_write_watched(&self.kernel, &mut LinearContents::new(&self.layout, &mut self.bytes), &mut dropped, process, addr, &[value]);
                        assert_eq!(guest_write(&self.kernel, &mut self.store, process, addr, &[value]), written, "二つの置き場で、書けるかが違う");
                        assert_eq!(written, Ok(()), "表が書き込みで当たる頁へ、基準の経路で書けない");
                        assert_eq!(self.bytes[usize::try_from(position.get()).unwrap()], value, "表と基準の経路で、書いた位置が違う");
                        // 捨てさせたのは、実行できる権限で見せているマッピングのコードだけ。
                        for (shown_in, range) in &dropped.0 {
                            let view = self.kernel.mapping_at(*shown_in, range.start()).unwrap().unwrap();
                            assert!(view.prot().allows(Access::Execute), "実行できないマッピングのコードを捨てさせた");
                        }
                        self.accessed[2] += u64::try_from(dropped.0.len()).unwrap();
                    }
                    None => {
                        let written = guest_write(&self.kernel, &mut LinearContents::new(&self.layout, &mut self.bytes), process, addr, &[value]);
                        assert_eq!(guest_write(&self.kernel, &mut self.store, process, addr, &[value]), written, "二つの置き場で、書けるかが違う");
                        let writable = shown.is_some_and(|info| info.prot().allows(Access::Write) && matches!(info.source(), MapSource::Backing { .. }));
                        match written {
                            Ok(()) => assert!(writable, "書けないはずの頁へ、基準の経路で書けた"),
                            Err(AccessError::Fault(fault)) => {
                                let fault: MemFault = fault;
                                assert!(!writable && fault.addr() == addr, "書ける頁への書き込みが、{fault:?} で失敗した");
                            }
                            Err(other) => panic!("基準の経路の書き込みが {other:?}"),
                        }
                    }
                }
                self.accessed[1] += 1;
            }
        }
    }

    /// 同じ入力を記録にも適用し、返答が実装の側の結果と同じであることを確かめる。
    fn recorded(&mut self, input: Input<'_>, expected: Result<Reply, Error>) {
        let shown = format!("{input:?}");
        let recording: &mut Recording = &mut self.recording;
        assert_eq!(recording.apply(input), expected, "記録した {shown} の返答が、実装の側と違う");
    }

    /// 記録を取り出して再生すると、実装の側と同じ状態へ着く。照合値は、記録の内容だけから作り直せる。
    fn replays(&mut self) {
        let text = self.recording.take_text();
        let lines = contents(&text).unwrap();
        let mut sealer: Sealer = Sealer::default();
        for line in &lines {
            sealer.line(line);
        }
        assert_eq!(sealer.take(), text, "記録の内容から作り直した照合値が、記録と違う");
        let replayed = replay(&text).unwrap();
        assert!(replayed.unanswered.is_none() && replayed.steps > 0);
        let reached = self.kernel.snapshot().unwrap();
        for kernel in [&replayed.kernel, self.recording.kernel()] {
            let moved: Vec<&str> = kernel.changed_fields(&reached).iter().filter(|(_, changed)| *changed).map(|(name, _)| *name).collect();
            assert!(moved.is_empty(), "記録を再生した状態が、実装の側と違う: {moved:?}");
        }
    }

    /// 照会を、操作の前に覚えたものと比べるための写し。
    fn seen(&self) -> Seen {
        Seen { entries: self.tlbs.iter().map(|tlb| tlb.entries().to_vec()).collect(), edits: self.tlbs.iter().map(SoftTlb::edits).collect(), changes: self.code.changes() }
    }

    /// 表とコードの頁の集まりの照会が、世界と操作の前の写し `before` と食い違わない。`fresh` は表を作り直した
    /// プロセスの番号、`renewed` はコードの頁の集まりを作り直したか。
    fn queries(&self, before: &Seen, fresh: Option<usize>, renewed: bool) {
        for (at, tlb) in self.tlbs.iter().enumerate() {
            assert_eq!(tlb.process(), self.processes[at], "表のプロセスが違う");
            assert_eq!(tlb.page().bytes(), if at == WIDE { 2 * PAGE } else { PAGE }, "表の頁の大きさが違う");
            let entries: Vec<TlbEntry<u32>> = tlb.entries().to_vec();
            assert_eq!(entries.len(), SLOTS);
            if fresh == Some(at) {
                assert_eq!((tlb.edits(), entries.iter().all(|entry| *entry == TlbEntry::EMPTY)), (0, true), "作ったばかりの表が空でない");
            } else {
                // 回数は戻らず、同じ回数なら項目は一つも変わっていない (変えうる操作は、変えなくても進めてよい)。
                assert!(tlb.edits() >= before.edits[at], "項目を変えた回数が戻った");
                assert!(tlb.edits() != before.edits[at] || entries == before.entries[at], "回数が同じなのに項目が変わった");
            }
            // 当たる側の項目は、その頁の先頭の番地で、番地に addend を足した位置へ当たる。
            for entry in &entries {
                for (tag, access) in [(entry.read(), Access::Read), (entry.write(), Access::Write)] {
                    if tag != <u32 as TlbWord>::NEVER {
                        let landed = tlb.probe(GuestAddr::new(u64::from(tag)), access).map(LinearOffset::get);
                        assert_eq!(landed, Some(u64::from(tag.wrapping_add(entry.addend()))), "項目の番地で引いた位置が、番地と addend の和でない");
                    }
                }
            }
        }
        let code: &CodePages = &self.code;
        assert_eq!(code.granule(), page_size());
        assert_eq!((code.len(), code.is_empty()), (self.translated.len(), self.translated.is_empty()), "コードの頁の数が、変換した頁の数と違う");
        if !renewed {
            assert!(code.changes() >= before.changes, "コードの頁の変更の番号が戻った");
        }
        for (spot, page) in &self.translated {
            let page: &BackingPage = page;
            assert!(code.holds(*page), "変換した頁 {spot} を集まりが持たない");
            assert_eq!((page.backing(), page.offset().get() / PAGE, page.granule()), (self.backing, *spot, page_size()));
            for (other, beside) in &self.translated {
                assert_eq!(page.overlaps(beside), spot == other, "頁 {spot} と {other} の重なりが違う");
            }
        }
    }

    /// 全てのプロセスの全ての頁の、読み出しと書き込みの当たり方。
    fn hits(&self) -> String {
        let cell = |tlb: &SoftTlb<u32>, page: u64, access| {
            tlb.probe(GuestAddr::new(page * PAGE + 5), access).map_or("-".to_owned(), |position| (position.get() / PAGE).to_string())
        };
        let per_process = self.tlbs.iter().map(|tlb| {
            let cells: Vec<String> = (0..PAGES).map(|page| format!("{}:{}", cell(tlb, page, Access::Read), cell(tlb, page, Access::Write))).collect();
            cells.join(" ")
        });
        per_process.collect::<Vec<String>>().join(" | ")
    }

    /// 一つの操作を行い、結果の種類を返す。
    fn apply(&mut self, op: &Op) -> String {
        match *op {
            Op::Map { p, first, count, spot, prot: (r, w, x) } => {
                let source = MapSource::Backing { backing: self.backing, offset: BackingOffset::new(spot * PAGE) };
                let process = self.processes[p];
                let prot = Prot::NONE.with_if(Access::Read, r).with_if(Access::Write, w).with_if(Access::Execute, x);
                let done = self.observed(p, pages(first, count), |kernel, told| map_observed(kernel, told, process, pages(first, count), source, prot));
                self.recorded(Input::Map(process, pages(first, count), source, prot), done.map(Reply::Generation));
                match done {
                    Ok(_) => "mapped".to_owned(),
                    Err(Error::Refused(Refusal::Overlap)) => "overlap".to_owned(),
                    Err(other) => panic!("map が {other:?}"),
                }
            }
            Op::Unmap { p, first, count } => {
                let process = self.processes[p];
                let removed = self.observed(p, pages(first, count), |kernel, told| unmap_observed(kernel, told, process, pages(first, count)));
                self.recorded(Input::Unmap(process, pages(first, count)), removed.map(Reply::Count));
                removed.unwrap();
                "done".to_owned()
            }
            Op::Protect { p, first, count, prot: (r, w, x) } => {
                let process = self.processes[p];
                let prot = Prot::NONE.with_if(Access::Read, r).with_if(Access::Write, w).with_if(Access::Execute, x);
                let done = self.observed(p, pages(first, count), |kernel, told| protect_observed(kernel, told, process, pages(first, count), prot));
                self.recorded(Input::Protect(process, pages(first, count), prot), done.map(Reply::Generation));
                match done {
                    Ok(_) => "protected".to_owned(),
                    Err(Error::Refused(Refusal::NotMapped | Refusal::NotBacked)) => "uncovered".to_owned(),
                    Err(other) => panic!("protect が {other:?}"),
                }
            }
            Op::Fill { p, page, write } => {
                let access = if write { Access::Write } else { Access::Read };
                // 偶数の頁では、先に今のアドレス空間とコードの頁の集まりに合わせる (fill も合わせるので、結果は変わらない)。
                if page % 2 == 0 {
                    let before = self.tlbs[p].entries().to_vec();
                    let synced: Synced = self.tlbs[p].sync(&self.kernel, &self.code);
                    let after = self.tlbs[p].entries();
                    self.synced.insert(format!("{synced:?}"));
                    match synced {
                        Synced::Unchanged => assert_eq!(after, before.as_slice(), "合わせて何も変えないと言ったのに項目が変わった"),
                        Synced::WritesBarred => assert!(after.iter().zip(&before).all(|(now, was)| now.write() == <u32 as TlbWord>::NEVER && (now.read(), now.addend()) == (was.read(), was.addend())), "書き込みの側だけを空けていない"),
                        Synced::Flushed => assert!(after.iter().all(|entry| *entry == TlbEntry::EMPTY), "空にしたと言ったのに項目が残る"),
                    }
                }
                match self.tlbs[p].fill(&self.kernel, &self.layout, &self.code, GuestAddr::new(page * PAGE + 9), access) {
                    Ok(_) => "filled".to_owned(),
                    Err(NotFast::Fault(_)) => "fault".to_owned(),
                    Err(NotFast::Slow) => "slow".to_owned(),
                    Err(NotFast::Kernel(error)) => panic!("fill が {error:?}"),
                }
            }
            Op::Translate { p, page, tell } => match self.tlbs[p].protect_code(&self.kernel, &mut self.code, GuestAddr::new(page * PAGE + 1), Translator::Idle) {
                Ok(code_page) => {
                    // 知らせない表は、次の fill (合わせる) で気づく。
                    if tell {
                        for tlb in &mut self.tlbs {
                            tlb.bar_writes(code_page);
                        }
                    }
                    self.translated.insert(code_page.offset().get() / PAGE, code_page);
                    "translated".to_owned()
                }
                Err(NotFast::Fault(_)) => "fault".to_owned(),
                Err(other) => panic!("protect_code が {other:?}"),
            },
            Op::Release { spot } => {
                if let Some(code_page) = self.translated.remove(&spot) {
                    assert!(self.code.release(code_page));
                }
                "done".to_owned()
            }
            Op::ClearCode => {
                // 実体は一つなので、その実体の頁を忘れると全てが無くなる。
                self.code.forget(self.backing);
                assert!(self.code.is_empty(), "実体の頁を忘れても集まりが空でない");
                self.code.clear();
                self.translated.clear();
                "done".to_owned()
            }
            Op::ReplaceCode => {
                self.code = self.kernel.code_pages(page_size()).unwrap();
                assert!(matches!(self.recording.apply(Input::CodePages(page_size())), Ok(Reply::CodePages(_))));
                self.translated.clear();
                "done".to_owned()
            }
            Op::Take { p } => {
                let mut spots = BTreeSet::new();
                self.tlbs[p].take_dirty(|page| {
                    spots.insert(page.offset().get() / PAGE);
                });
                let listed: Vec<String> = spots.iter().map(u64::to_string).collect();
                format!("dirty {}", listed.join(" "))
            }
            Op::Flush { p } => {
                self.tlbs[p].flush();
                "done".to_owned()
            }
            Op::Cleared { p } => {
                // プロセスを終了させ、同じ番号に新しいプロセスを置く。
                let old = self.processes[p];
                self.kernel.exit_process(old, ExitCode::new(0)).unwrap();
                self.recorded(Input::ExitProcess(old, ExitCode::new(0)), Ok(Reply::Done));
                loop {
                    let effect = self.kernel.poll_effect();
                    let none = effect.is_none();
                    self.recorded(Input::PollEffect, Ok(Reply::Effect(effect)));
                    if none {
                        break;
                    }
                }
                Tables(&mut self.tlbs).cleared(old);
                let (process, tlb) = self.fresh(p);
                self.processes[p] = process;
                self.tlbs[p] = tlb;
                "done".to_owned()
            }
        }
    }
}

/// 操作の前の照会の写し ([`World::seen`])。
struct Seen {
    entries: Vec<Vec<TlbEntry<u32>>>,
    edits: Vec<u64>,
    changes: u64,
}

type Flags = (bool, bool, bool);

/// 一つの操作。`mirror` へ渡す行は [`Op::line`]。
#[derive(Clone, Copy, Debug)]
enum Op {
    Map { p: usize, first: u64, count: u64, spot: u64, prot: Flags },
    Unmap { p: usize, first: u64, count: u64 },
    Protect { p: usize, first: u64, count: u64, prot: Flags },
    Fill { p: usize, page: u64, write: bool },
    Translate { p: usize, page: u64, tell: bool },
    Release { spot: u64 },
    ClearCode,
    ReplaceCode,
    Take { p: usize },
    Flush { p: usize },
    Cleared { p: usize },
}

impl Op {
    fn line(&self) -> String {
        let bit = u8::from;
        match *self {
            Op::Map { p, first, count, spot, prot: (r, w, x) } => format!("map {p} {first} {count} {spot} {} {} {}", bit(r), bit(w), bit(x)),
            Op::Unmap { p, first, count } => format!("unmap {p} {first} {count}"),
            Op::Protect { p, first, count, prot: (r, w, x) } => format!("protect {p} {first} {count} {} {} {}", bit(r), bit(w), bit(x)),
            Op::Fill { p, page, write } => format!("fill {p} {page} {}", bit(write)),
            Op::Translate { p, page, tell } => format!("translate {p} {page} {}", bit(tell)),
            Op::Release { spot } => format!("release {spot}"),
            Op::ClearCode => "clear-code".to_owned(),
            Op::ReplaceCode => "replace-code".to_owned(),
            Op::Take { p } => format!("take {p}"),
            Op::Flush { p } => format!("flush {p}"),
            Op::Cleared { p } => format!("cleared {p}"),
        }
    }
}

/// バイト列から、操作の列を作る。権限は、読める・書ける・実行できるものに寄せる。
fn ops(bytes: &[u8]) -> Vec<Op> {
    let mut feed = bytes.iter().copied();
    let mut next = move |bound: u64| u64::from(feed.next().unwrap_or(0)) % bound;
    let mut out = Vec::new();
    // 一つの操作は、多くて 6 バイト使う。
    for _ in 0..bytes.len() / 6 {
        let kind = next(23);
        let p = usize::try_from(next(u64::try_from(PROCS).unwrap())).unwrap();
        let prot = |next: &mut dyn FnMut(u64) -> u64| {
            let bits = next(16);
            // 16 通りのうち 8 通りは全ての権限。残りは 3 ビットの全ての組。
            if bits >= 8 { (true, true, true) } else { (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0) }
        };
        out.push(match kind {
            0..=3 => {
                let count = next(3) + 1;
                Op::Map { p, first: next(PAGES - count + 1), count, spot: next(SPOTS - count + 1), prot: prot(&mut next) }
            }
            4 => {
                let count = next(3) + 1;
                Op::Unmap { p, first: next(PAGES - count + 1), count }
            }
            5 | 6 => {
                let count = next(2) + 1;
                Op::Protect { p, first: next(PAGES - count + 1), count, prot: prot(&mut next) }
            }
            7..=13 => Op::Fill { p, page: next(PAGES), write: next(2) == 1 },
            14 | 15 => Op::Translate { p, page: next(PAGES), tell: next(4) != 0 },
            16 => Op::Release { spot: next(SPOTS) },
            17 => Op::Take { p },
            18 => Op::Flush { p },
            20 => Op::ClearCode,
            21 => Op::ReplaceCode,
            _ if next(3) == 0 => Op::Cleared { p },
            _ => Op::Fill { p, page: next(PAGES), write: true },
        });
    }
    out
}

/// 終了しないプロセスは、比べる対象に入らない。使われていることだけ確かめる。
fn keeper_lives(world: &World) {
    assert!(world.kernel.observe().backing_len(world.backing).is_ok());
    assert!(world.kernel.mapping_count(world.keeper).is_ok());
}

#[test]
fn the_lean_model_of_the_table_moves_like_the_kernel() {
    let Some(mirror) = std::env::var_os("KOME_LEAN_MIRROR") else {
        eprintln!("KOME_LEAN_MIRROR が無いので、Lean のモデルとの突き合わせは走らせない (scripts/ci/lean.sh が走らせる)");
        return;
    };
    // 実装の側: 列ごとに新しい世界で操作を行い、行を作る。
    let mut script = String::new();
    let mut expected = Vec::new();
    let mut seen = BTreeSet::new();
    let mut synced = BTreeSet::new();
    let mut accessed = [0u64; 3];
    let (mut runs, mut steps) = (0u32, 0usize);
    for seed in 0..300u64 {
        let mut world = World::new();
        writeln!(script, "world {SLOTS} {PROCS} {PAGES} {SPOTS}").unwrap();
        expected.push("world".to_owned());
        writeln!(script, "wide {WIDE}").unwrap();
        expected.push(format!("done ; {}", world.hits()));
        for op in ops(&noise(seed, 240)) {
            writeln!(script, "{}", op.line()).unwrap();
            let before = world.seen();
            let told = world.apply(&op);
            world.queries(&before, if let Op::Cleared { p } = op { Some(p) } else { None }, matches!(op, Op::ReplaceCode));
            world.reference_path(steps);
            world.kernel.audit().unwrap();
            seen.insert(told.split(' ').next().unwrap().to_owned() + if told.starts_with("dirty ") && told.len() > 6 { "+" } else { "" });
            expected.push(format!("{told} ; {}", world.hits()));
            steps += 1;
        }
        keeper_lives(&world);
        world.replays();
        synced.extend(world.synced.iter().cloned());
        for (total, more) in accessed.iter_mut().zip(world.accessed) {
            *total += more;
        }
        // 実体を外すと、置いていた位置が返り、線形領域は空になる。
        assert_eq!(world.layout.release(world.backing), Some(LinearOffset::new(0)));
        assert!(world.layout.is_empty() && world.layout.locate(world.backing).is_none());
        assert!(world.store.retire(world.backing) && !world.store.retire(world.backing) && world.store.is_empty());
        runs += 1;
    }
    // 突き合わせが空回りしていないこと: 全ての種類の結果を通っている。
    let all = ["mapped", "overlap", "done", "protected", "uncovered", "filled", "fault", "slow", "translated", "dirty", "dirty+"];
    assert_eq!(seen, all.iter().map(|kind| (*kind).to_owned()).collect::<BTreeSet<String>>());
    assert_eq!(synced, ["Flushed", "Unchanged", "WritesBarred"].map(str::to_owned).into_iter().collect::<BTreeSet<String>>(), "合わせた結果の種類を全て通っていない");
    assert!(accessed.iter().all(|count| *count > 0), "基準の経路の読み書きか、コードを捨てさせることが一度も起きていない: {accessed:?}");
    let hits = expected.iter().filter(|line| line.split(" ; ").nth(1).is_some_and(|cells| cells.bytes().any(|b| b.is_ascii_digit()))).count();
    assert!(hits * 4 > steps, "表に当たる状態が少ない: {steps} 行のうち {hits} 行");

    // モデルの側。
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("lean-tlb-ops.txt");
    std::fs::write(&path, &script).unwrap();
    let output = Command::new(&mirror).arg(&path).output().unwrap_or_else(|error| panic!("{} を実行できない: {error}", mirror.to_string_lossy()));
    assert!(output.status.success(), "mirror が失敗した: {}", String::from_utf8_lossy(&output.stderr));
    let told = String::from_utf8(output.stdout).unwrap();
    let got: Vec<&str> = told.lines().collect();
    let sent: Vec<&str> = script.lines().collect();
    for (at, (model, real)) in got.iter().zip(&expected).enumerate() {
        if model != real {
            let from = sent[..=at].iter().rposition(|line| line.starts_with("world ")).unwrap();
            panic!("{} 行めの操作 `{}` の後が違う\nモデル: {model}\n実装:   {real}\nこの列の操作:\n{}", at + 1, sent[at], sent[from..=at].join("\n"));
        }
    }
    assert_eq!(got.len(), expected.len(), "行の数が違う");
    println!("lean: {runs} 本の列、{steps} 個の操作で、Lean のモデルと実装の動きを照合した");
}
