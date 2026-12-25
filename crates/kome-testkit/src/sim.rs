//! バイト列で駆動する決定的シミュレーションと、履歴の監視。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::num::NonZeroU32;

use kome::{
    Both,
    Access, AccessError, AddrWidth, BackingId, BackingOffset, Budget, CancelReply, ChannelId, ChannelSpec, Completion, CompletionKind,
    Deadline, Duration, Effect, End, Error, ExitCode, GuestAddr, GuestRange, HostError, InstanceId, Instant, Interruptible, IoId, IoLinks,
    IoOutcome, IoPhase, Kernel, Limits, LoadError, MapSource, MemFault, MemFaultKind, NotRelinquished, ObjectId, PageSize, Parcel, Period, Priority, ProcessId, ProcessPhase, Prot, Quota,
    Received, Refusal, Resource, RunPermit, Sent, SignalMode, SignalOp, SignalSpec, Start, Stop, Tag, ThreadId, ThreadPhase, ThreadFate, Timekeeper, TimerId, WaitMode, WaitOutcome,
    WaitStart, WorkerId, Input, guest_read, guest_write_watched, map_observed, privatize_observed, PrivatizeError, protect_observed, unmap_observed,
};
use kome_host_std::InterruptSlot;

use crate::fast::{Discard, Fast, Reached};
use crate::frame::{self, Verdict};
use crate::pages::{Expect, Page, Pages, Perm, Touch};
use crate::pipes::{Got, Pipe, Put, Shape};
use crate::shadow::{Dropped, Flaky, Shadow, Store};

/// シミュレーションのページの大きさ。
pub const PAGE: u64 = 0x1000;
/// モデルと比べるページ数。操作はこの範囲にだけマッピングを置く。
const PAGES: u64 = 24;
const WORKERS: u32 = 3;

/// 数を割り当てと比べる幅へ移す。
fn wide(count: usize) -> Result<u64, String> {
    u64::try_from(count).map_err(|error| error.to_string())
}

/// 上限に当たりやすい小さな構成。
#[must_use]
pub fn limits() -> Limits {
    Limits::DEFAULT
        .with_processes(3)
        .with_threads(6)
        .with_objects(24)
        .with_backings(5)
        .with_backing_bytes(12 * PAGE)
        .with_timers(4)
        .with_ios(6)
        .with_workers(2)
        .with_effects(48)
        .with_mappings(6)
        .with_wait_targets(3)
        // 送った資源を運んでいる間に種類数が上限に届くよう、小さくする (レビュー 538391c §T2)。
        .with_holdings(4)
        .with_channels(3)
        // メッセージ一通の記録 (ChannelSpec::FRAME_BYTES) も数える。小さなメッセージの列が三つほど入り、
        // 状態全体の上限にも届く大きさ。
        .with_channel_bytes(160)
        .with_quantum(Budget::new(10))
        // advance が途中で区切って返る経路を通すため、目安を小さくする。
        .with_advance_batch(NonZeroU32::MIN.saturating_add(1))
}

/// 確かめた性質が破れた。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// 何番目の操作で破れたか。
    pub step: usize,
    /// 何が破れたか。
    pub message: String,
}

/// 一回の実行の結果。同じバイト列からは同じ値になる。
#[derive(Debug, PartialEq, Eq)]
pub struct Summary {
    /// 解釈した操作の数。
    pub steps: usize,
    /// 受理された操作の数。
    pub accepted: usize,
    /// 拒否された操作の数。
    pub refused: usize,
    /// 出た `Effect` のすべて。
    pub effects: Vec<Effect>,
    /// 最後の状態。
    pub kernel: Kernel,
    /// 写しから別の実行インスタンスとして復元し、そちらへ乗り換えた回数。
    pub restores: u64,
    /// 通信路の操作が到達した結果の種類。操作列が空回りしていないことを試験が確かめる。
    pub reached: BTreeSet<&'static str>,
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl Reader<'_> {
    fn done(&self) -> bool {
        self.bytes.is_empty()
    }

    /// 次のバイト。尽きたら 0。
    fn byte(&mut self) -> u8 {
        match self.bytes.split_first() {
            Some((first, rest)) => {
                self.bytes = rest;
                *first
            }
            None => 0,
        }
    }

    fn below(&mut self, bound: u64) -> u64 {
        u64::from(self.byte()).checked_rem(bound).unwrap_or(0)
    }

    fn flag(&mut self) -> bool {
        self.byte() & 1 == 1
    }

    /// 最近作ったものを選びやすくして、一覧から一つ選ぶ。解放済みの ID も選ばれる。
    fn pick<T: Copy>(&mut self, pool: &[T]) -> Option<T> {
        let byte = self.byte();
        Reader::nth_recent(pool, byte)
    }

    /// 8 回に 7 回は条件に合うものから選ぶ (操作が受理されやすい相手)。残りと、合うものが
    /// 無いときは [`Reader::pick`] と同じで、状態に合わない相手や解放済みの ID も選ぶ。
    fn prefer<T: Copy>(&mut self, pool: &[T], fits: impl Fn(&T) -> bool) -> Option<T> {
        let byte = self.byte();
        if byte < 224 {
            let fitting: Vec<T> = pool.iter().copied().filter(|item| fits(item)).collect();
            if let Some(found) = Reader::nth_recent(&fitting, byte) {
                return Some(found);
            }
        }
        Reader::nth_recent(pool, byte)
    }

    fn nth_recent<T: Copy>(pool: &[T], byte: u8) -> Option<T> {
        let window = pool.len().min(6);
        let back = usize::from(byte).checked_rem(window)?;
        pool.len().checked_sub(1)?.checked_sub(back).and_then(|at| pool.get(at)).copied()
    }
}

struct Held {
    permit: RunPermit,
    /// 貸した時点で、そのプロセスのアドレス空間が見せていた実体。
    backings: BTreeSet<BackingId>,
    /// 貸した後に、そのプロセスで権限を減らす変更があったか。
    stale: bool,
    /// この実行へ中断が要求されたか。
    interrupted: bool,
}

/// 操作の結果: 受理、拒否、または選ぶ相手が無くて何もしなかった。
enum Outcome {
    Accepted,
    Refused(Error),
    Skipped,
}

/// 確保しないと約束している操作 (docs/memory.md) の前後で呼ぶ印。
///
/// 試験基盤そのものは確保を数えない (大域のアロケータを差し替えるには unsafe が要る)。
/// `checks/noalloc` がこの印の間の確保を数え、0 であることを確かめる。
#[derive(Clone, Copy, Debug)]
pub struct Probe {
    /// 操作を呼ぶ直前。
    pub enter: fn(),
    /// 操作から戻った直後。
    pub leave: fn(),
}

impl Probe {
    /// 何もしない印。
    pub const NONE: Probe = Probe { enter: || {}, leave: || {} };
}

/// 登録した待機の、対象・成立の条件・期限。確定した結果が成り立ち得たかを確かめるのに使う。
#[derive(Debug)]
struct Waiting {
    targets: Vec<ObjectId>,
    mode: WaitMode,
    deadline: Deadline,
}

/// 自分で設定したプロセスへの割り当て。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Share {
    threads: u32,
    ios: u32,
    mapped: u64,
    mappings: u32,
    timers: u32,
    backing_bytes: u64,
    channel_bytes: u64,
    holdings: u32,
}

impl Share {
    const UNLIMITED: Share =
        Share { threads: u32::MAX, ios: u32::MAX, mapped: u64::MAX, mappings: u32::MAX, timers: u32::MAX, backing_bytes: u64::MAX, channel_bytes: u64::MAX, holdings: u32::MAX };
}

/// 資源を運ぶ送信・受信の、モデルから決めた受理条件 (レビュー 3d324ba §1)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Admit {
    /// 受理する。`over` なら、使用量が既に縛りを超えている (割り当てを下げた後の、増やさない操作)。
    Accept { over: bool },
    /// 操作の全体で保持の和が増え、後の和が縛りを超えるので `Exhausted(Holdings)` で拒む。
    Quota,
    /// 送り手が資源を保持していないので拒む (拒み方は `NotHeld` か、資源が無ければ `Stale`/`Foreign`)。
    NotHeld,
    /// 受け手が終了中で、受理条件をモデルが決めない (終了中の受け取りは拒まれる)。
    Exiting,
}

struct Sim {
    k: Kernel,
    /// `k` の時刻を進める権利。`quiet` の中で `k` と一緒に借りるために、借りる間だけ外へ出す。
    keeper: Option<Timekeeper>,
    probe: Probe,
    processes: Vec<ProcessId>,
    threads: Vec<ThreadId>,
    objects: Vec<ObjectId>,
    backings: Vec<BackingId>,
    timers: Vec<TimerId>,
    ios: Vec<IoId>,
    channels: Vec<ChannelId>,
    /// 生きている通信路の独立したモデルと、その通知の資源 (読める、書ける)。
    /// 運んでいる資源は、送ったプロセスと組で持つ (送り手の保持の上限に数える。レビュー 538391c §S2)。
    pipes: BTreeMap<ChannelId, (Pipe<ProcessId, SentParcel>, ObjectId, ObjectId)>,
    /// 回収した通信路の通知の資源で、まだ破棄されていないもの。通知の寿命は通信路の寿命と別に
    /// 持つ。両端が無いので、どれも終端の状態 (読める・書ける) を表し続けなければならない。
    outlived: BTreeSet<ObjectId>,
    held: Vec<Held>,
    /// worker ごとの、中断の求めの置き場。参照ホストが使うものと同じ表現で、`Effect::Interrupt` を
    /// 受け取るたびに求めを立てる。前の実行への求めは、消さずに残す (参照ホストも消さない)。
    slots: Vec<InterruptSlot>,
    /// worker ごとの、最後に中断を求めた実行のスレッド。
    asked: BTreeMap<WorkerId, ThreadId>,
    /// 自分で設定した優先度。設定していないスレッドは既定の値。
    ranks: BTreeMap<ThreadId, u8>,
    /// 貸せる状態 (実行待ちで、停止要求が無い) のスレッドと、その状態になった操作の番号。
    since: BTreeMap<ThreadId, usize>,
    steps: usize,
    /// 自分で設定した、プロセスへの割り当て (スレッドの数、I/O 要求の数、実体つきのバイト数)。
    quotas: BTreeMap<ProcessId, Share>,
    /// 生きているタイマと、それを作ったプロセス (割り当て `timers` のモデル)。
    timer_owner: BTreeMap<TimerId, ProcessId>,
    /// 回収されていない実体と、作ったプロセスと長さ (割り当て `backing_bytes` のモデル)。
    backing_owner: BTreeMap<BackingId, (ProcessId, u64)>,
    /// 回収されていない通信路と、作ったプロセスと容量 (割り当て `channel_bytes` のモデル)。
    channel_owner: BTreeMap<ChannelId, (ProcessId, u64)>,
    /// I/O 要求を作ったプロセス。
    io_owner: BTreeMap<IoId, ProcessId>,
    /// 登録中の待機。
    blocked: BTreeMap<ThreadId, Waiting>,
    /// 増減を数えている「消費する資源」と、あるはずの数。タイマや I/O の通知先にしたものは外す。
    counted: BTreeMap<ObjectId, u64>,
    settled: BTreeSet<IoId>,
    submitted: BTreeSet<IoId>,
    cancel_sent: BTreeSet<IoId>,
    /// ホストへ出て、まだ応答していない I/O。
    in_flight: Vec<IoId>,
    gone_processes: BTreeSet<ProcessId>,
    gone_threads: BTreeSet<ThreadId>,
    gone_objects: BTreeSet<ObjectId>,
    gone_backings: BTreeSet<BackingId>,
    spaces: BTreeMap<ProcessId, Pages>,
    /// 通知だけから組み立てたアドレス空間。
    shadow: Shadow,
    /// 速い経路の表と、そのモデル。
    fast: Fast,
    /// ゲストのアドレスでの読み書きが使う、実体の内容。
    store: Store,
    /// モデルのページから自分で引いて書いた、あるはずの内容。
    content: Store,
    effects: Vec<Effect>,
    accepted: usize,
    refused: usize,
    /// 復元した回数。復元のたびに新しい実行インスタンスの識別を作る。
    restores: u64,
    reached: BTreeSet<&'static str>,
    /// 操作が契約の変える範囲の外を変えた、最初の破れ ([`Sim::loud`])。
    frame_broken: Option<String>,
}

fn fresh<T: Ord + Copy + Debug>(gone: &BTreeSet<T>, id: T) -> Result<(), String> {
    if gone.contains(&id) { Err(format!("ID-1: 回収した ID {id:?} が新しい資源を指した")) } else { Ok(()) }
}

fn retire<T: Ord + Copy + Debug>(gone: &mut BTreeSet<T>, id: T) -> Result<(), String> {
    if gone.insert(id) { Ok(()) } else { Err(format!("{id:?} を二度回収した")) }
}

fn done(result: Result<(), Error>) -> Outcome {
    match result {
        Ok(()) => Outcome::Accepted,
        Err(error) => Outcome::Refused(error),
    }
}

/// モデルの権限を、カーネルへ渡す値にする。
/// 運ばれている資源と、それを送ったプロセス。
type SentParcel = (Parcel, ProcessId);

/// 縛られる量: プロセスと量の名前ごとの、使っている量とその縛り ([`Sim::bounded`])。
type Bounded = BTreeMap<(ProcessId, &'static str), (u64, u64)>;

/// 作ったプロセスと長さの組のうち、`owner` が作ったもの (`None` なら全て) の長さの和。
fn bytes_of<'a>(owners: impl Iterator<Item = &'a (ProcessId, u64)>, owner: Option<ProcessId>) -> u64 {
    owners.filter(|(made_by, _)| owner.is_none_or(|owner| owner == *made_by)).fold(0u64, |sum, (_, bytes)| sum.saturating_add(*bytes))
}

/// 権限の印 (`Perm::from_bits` の 8 が見張り、16 が書き込み時の複製) を、たまにだけ付ける。多く付けると、ゲストの
/// 書き込みと変換したコードの道に届かなくなる。見張りは 32 回に 1 回、書き込み時の複製は 16 回に 1 回。
const fn rare_marks(byte: u8) -> u8 {
    let guard = if byte.is_multiple_of(32) { 8 } else { 0 };
    let copy = if byte % 16 == 1 { 16 } else { 0 };
    guard | copy
}

fn prot_of(perm: Perm) -> Prot {
    let base = Prot::NONE.with_if(Access::Read, perm.read).with_if(Access::Write, perm.write).with_if(Access::Execute, perm.execute);
    let base = if perm.copy { base.copy_on_write() } else { base };
    if perm.guard { base.guarded() } else { base }
}

fn pages(first: u64, count: u64) -> Option<GuestRange> {
    GuestRange::new(GuestAddr::new(first.checked_mul(PAGE)?), count.checked_mul(PAGE)?)
}

impl Sim {
    /// 確保しないと約束している操作 `op` を、印で挟んで呼び、変える範囲を確かめる ([`Sim::loud`])。
    fn quiet<T: Verdict>(&mut self, op: &'static str, call: impl FnOnce(&mut Kernel) -> T) -> T {
        let probe = self.probe;
        self.loud(op, |k| {
            (probe.enter)();
            let out = call(k);
            (probe.leave)();
            out
        })
    }

    /// 操作 `op` を呼び、前後で変わった欄が契約の範囲の中か ([`frame::check`]) を確かめる。
    /// 外なら最初の破れを [`Sim::frame_broken`] に残し、[`Sim::step`] がその操作の失敗にする。
    fn loud<T: Verdict>(&mut self, op: &'static str, call: impl FnOnce(&mut Kernel) -> T) -> T {
        let before = self.k.snapshot();
        let out = call(&mut self.k);
        let checked = match &before {
            Ok(before) => frame::check(op, out.refused(), before, &self.k),
            Err(error) => Err(format!("{op} の前の写しを取れない: {error:?}")),
        };
        if let Err(message) = checked {
            self.frame_broken.get_or_insert(message);
        }
        out
    }

    fn new(probe: Probe) -> Result<Sim, String> {
        let (mut k, keeper) = Kernel::new(InstanceId::new(1), limits()).map_err(|error| format!("{error:?}"))?;
        let granule = PageSize::new(PAGE).ok_or("頁の大きさ")?;
        let fast = Fast::new(PAGE, k.code_pages(granule).map_err(|error| format!("{error:?}"))?)?;
        Ok(Sim {
            k,
            keeper: Some(keeper),
            probe,
            processes: Vec::new(),
            threads: Vec::new(),
            objects: Vec::new(),
            backings: Vec::new(),
            timers: Vec::new(),
            ios: Vec::new(),
            channels: Vec::new(),
            outlived: BTreeSet::new(),
            pipes: BTreeMap::new(),
            held: Vec::new(),
            slots: (0..WORKERS).map(|_| InterruptSlot::new()).collect(),
            asked: BTreeMap::new(),
            ranks: BTreeMap::new(),
            since: BTreeMap::new(),
            steps: 0,
            quotas: BTreeMap::new(),
            timer_owner: BTreeMap::new(),
            backing_owner: BTreeMap::new(),
            channel_owner: BTreeMap::new(),
            io_owner: BTreeMap::new(),
            blocked: BTreeMap::new(),
            counted: BTreeMap::new(),
            settled: BTreeSet::new(),
            submitted: BTreeSet::new(),
            cancel_sent: BTreeSet::new(),
            in_flight: Vec::new(),
            gone_processes: BTreeSet::new(),
            gone_threads: BTreeSet::new(),
            gone_objects: BTreeSet::new(),
            gone_backings: BTreeSet::new(),
            spaces: BTreeMap::new(),
            shadow: Shadow::new(PAGE),
            fast,
            store: Store::default(),
            content: Store::default(),
            effects: Vec::new(),
            accepted: 0,
            refused: 0,
            restores: 0,
            reached: BTreeSet::new(),
            frame_broken: None,
        })
    }

    fn alive(&self) -> impl Fn(&ProcessId) -> bool + '_ {
        |process| self.k.process_phase(*process) == Ok(ProcessPhase::Alive)
    }

    fn in_phase(&self, phase: ThreadPhase) -> impl Fn(&ThreadId) -> bool + '_ {
        move |thread| self.k.thread_phase(*thread) == Ok(phase)
    }

    /// いま在るメモリ実体か。
    fn backed(&self) -> impl Fn(&BackingId) -> bool + '_ {
        |backing| self.k.observe().backing_len(*backing).is_ok()
    }

    /// 資源を持てるプロセスと、`pool` の中の相手を一つずつ選ぶ。片方が無くても、入力は両方ぶん読む。
    fn holder_and<T: Copy>(&self, r: &mut Reader<'_>, pool: &[T], fits: impl Fn(&T) -> bool) -> Option<(ProcessId, T)> {
        let (process, other) = (r.prefer(&self.processes, self.alive()), r.prefer(pool, fits));
        process.zip(other)
    }

    /// 資源を選び、それを保持するプロセスを選ぶことが多い (保持しないプロセスも選ぶ。拒否の道を通すため)。
    fn holder_of(&self, r: &mut Reader<'_>, fits: impl Fn(&ObjectId) -> bool) -> Option<(ProcessId, ObjectId)> {
        let object = r.prefer(&self.objects, fits)?;
        let process = r.prefer(&self.processes, |process| self.k.object_holds(*process, object).is_ok_and(|held| held > 0))?;
        Some((process, object))
    }

    /// 資源を名指した操作の結果が、保持に合っているか: 保持しない資源を名指して受理されたら誤り、
    /// 全て保持しているのに `NotHeld` で拒まれたら誤り (レビュー 38ccff8 §7.3)。保持は操作で変わらない。
    fn named(&mut self, process: ProcessId, objects: &[ObjectId], backing: Option<BackingId>, accepted: bool, refusal: Option<&Error>) -> Result<(), String> {
        let object_held = |object: &ObjectId| self.k.object_holds(process, *object).is_ok_and(|held| held > 0);
        let all = objects.iter().all(object_held) && backing.is_none_or(|backing| self.k.backing_holds(process, backing).is_ok_and(|held| held > 0));
        if accepted && !all {
            return Err(format!("保持していない資源を名指した操作を受理した: {process:?} {objects:?} {backing:?}"));
        }
        if let Some(Error::Refused(Refusal::NotHeld)) = refusal {
            if all {
                return Err(format!("保持している資源を名指した操作を NotHeld で拒んだ: {process:?} {objects:?} {backing:?}"));
            }
            self.reached.insert("auth:not-held");
        }
        Ok(())
    }

    /// プロセスと、ページの範囲 (最初のページと数) を選ぶ。
    fn process_and_pages(&self, r: &mut Reader<'_>) -> Option<(ProcessId, u64, u64)> {
        let process = r.prefer(&self.processes, self.alive())?;
        Some((process, r.below(PAGES), r.below(4).saturating_add(1)))
    }

    /// アドレス空間を変える操作を受理した後の確認。`stale` なら、そのプロセスへ貸している実行権は
    /// 古いコードを抱えているものとして覚える。
    fn space_changed(&mut self, process: ProcessId, stale: bool) -> Result<(), String> {
        if stale {
            for held in self.held.iter_mut().filter(|held| held.permit.process() == process) {
                held.stale = true;
            }
        }
        self.check_space(process)?;
        self.check_shadow(process)
    }

    fn exists(&self) -> impl Fn(&ObjectId) -> bool + '_ {
        |object| self.k.observe().signal_count(*object).is_ok()
    }

    fn io_in(&self, phases: &'static [IoPhase]) -> impl Fn(&IoId) -> bool + '_ {
        move |io| self.k.io_phase(*io).is_ok_and(|phase| phases.contains(&phase))
    }

    /// カーネルの数を読まずに分かる、資源が成立しているかどうか。数えている「消費する資源」は増減の
    /// 合計から、通信路の通知は通信路のモデルから決まる。それ以外 (タイマや I/O が動かすもの) は分からない。
    fn level(&self, object: ObjectId) -> Option<bool> {
        if let Some(count) = self.counted.get(&object) {
            return Some(*count > 0);
        }
        self.pipes.values().filter(|(pipe, ..)| !pipe.gone()).find_map(|(pipe, readable, writable)| {
            if *readable == object {
                Some(pipe.readable())
            } else if *writable == object {
                Some(pipe.writable())
            } else {
                None
            }
        })
    }

    /// 待機 `wait` が `outcome` で確定してよいかを、操作が済んだ後のモデルで確かめ、数えている資源を
    /// 消費したことを記録する。カーネルの最後の状態が正しくても、途中で出した結果が誤っていることが
    /// あるので、結果そのものを見る。
    fn consumed(&mut self, wait: &Waiting, outcome: WaitOutcome) -> Result<(), String> {
        let targets = wait.targets.as_slice();
        let chosen: &[ObjectId] = match (outcome, wait.mode) {
            (WaitOutcome::Signaled { index }, WaitMode::Any) => {
                let at = usize::try_from(index).map_err(|error| error.to_string())?;
                targets.get(at..=at).ok_or("WAIT-1: 成立した対象の位置が対象の列の外にある")?
            }
            (WaitOutcome::AllSignaled, WaitMode::All) => targets,
            (WaitOutcome::Signaled { .. }, WaitMode::All) | (WaitOutcome::AllSignaled, WaitMode::Any) => {
                return Err(format!("WAIT-1: {:?} の待機が {outcome:?} で確定した", wait.mode));
            }
            (WaitOutcome::TimedOut, WaitMode::Any | WaitMode::All) => {
                let now = self.k.now();
                match wait.deadline {
                    Deadline::At(at) if at <= now => &[],
                    Deadline::At(_) | Deadline::Never => {
                        return Err(format!("WAIT-1: 期限 {:?} の待機が、時刻 {now:?} に期限切れで確定した", wait.deadline));
                    }
                }
            }
            (WaitOutcome::Interrupted, WaitMode::Any | WaitMode::All) => &[],
        };
        if let Some(low) = chosen.iter().find(|target| self.level(**target) == Some(false)) {
            return Err(format!("WAIT-1: 成立していない {low:?} を対象に、待機が {outcome:?} で確定した (対象 {targets:?})"));
        }
        if chosen.len() > 1 && chosen.iter().any(|target| self.pipes.values().any(|(_, readable, writable)| readable == target || writable == target)) {
            self.reached.insert("wait:all-on-channel");
        }
        for target in chosen {
            if let Some(count) = self.counted.get_mut(target) {
                *count = count.checked_sub(1).ok_or(format!("数が 0 の {target:?} で待機が成立した"))?;
            }
        }
        Ok(())
    }

    /// 実行権を失った (実行器が panic した) ことにして、貸した側から実行を取り戻す。別の worker の名指しと
    /// 終わった実行の番号は何も変えずに拒まれ、取り戻した後の元の実行権は返し済みと同じに拒まれる
    /// (レビュー e1a4c2c §2.1)。
    fn abandon(&mut self, held: Held) -> Result<Outcome, String> {
        let (worker, run) = (held.permit.worker(), held.permit.run());
        let other = WorkerId::new(worker.get().wrapping_add(1) % WORKERS);
        let before = self.k.snapshot().map_err(|error| format!("写しを取れない: {error:?}"))?;
        let elsewhere = self.quiet("abandon_run", |k| k.abandon_run(other, run));
        if !matches!(elsewhere, Err(Error::Refused(Refusal::NotRunning | Refusal::StalePermit))) || self.k != before {
            return Err(format!("RUN-1: 別の worker の名指しで実行を取り戻した: {elsewhere:?}"));
        }
        match self.quiet("abandon_run", |k| k.abandon_run(worker, run)) {
            Ok(ThreadFate::Servicing | ThreadFate::Exited(_)) => {}
            other => return Err(format!("RUN-1: 実行を取り戻した結果が {other:?}")),
        }
        if self.quiet("abandon_run", |k| k.abandon_run(worker, run)) != Err(Error::Refused(Refusal::NotRunning)) {
            return Err("RUN-1: 取り戻した実行をもう一度取り戻せた".into());
        }
        match self.quiet("relinquish", |k| k.relinquish(held.permit, Stop::Trap, Budget::new(0))) {
            Err(NotRelinquished::Rejected(_, Error::Refused(Refusal::StalePermit))) => {}
            other => return Err(format!("RUN-1: 取り戻した実行の実行権を受理した: {other:?}")),
        }
        self.reached.insert("run:abandoned");
        Ok(Outcome::Accepted)
    }

    fn on_effect(&mut self, effect: Effect) -> Result<(), String> {
        match effect {
            Effect::Interrupt { worker, thread, run } => {
                let known = self
                    .held
                    .iter_mut()
                    .find(|held| held.permit.worker() == worker && held.permit.thread() == thread && held.permit.run() == run);
                let Some(held) = known else { return Err(format!("貸していない実行への中断: {effect:?}")) };
                if held.interrupted {
                    return Err(format!("RUN-1: 一度の実行へ中断を二度要求した: {effect:?}"));
                }
                held.interrupted = true;
                let slot = usize::try_from(worker.get()).ok().and_then(|at| self.slots.get(at));
                slot.ok_or(format!("置き場の無い worker への中断: {effect:?}"))?.ask(run);
                self.asked.insert(worker, thread);
            }
            Effect::WaitDone { thread, outcome } => {
                let wait =
                    self.blocked.remove(&thread).ok_or(format!("WAIT-1: 登録の無い待機が確定した: {effect:?}"))?;
                if outcome == WaitOutcome::Interrupted {
                    return Err("WAIT-1: 中断の結果が Effect で届いた".into());
                }
                self.consumed(&wait, outcome)?;
            }
            Effect::ThreadExited { thread, .. } => {
                retire(&mut self.gone_threads, thread)?;
                self.blocked.remove(&thread);
                if self.held.iter().any(|held| held.permit.thread() == thread) {
                    return Err(format!("RUN-1: 実行権を貸したままのスレッドが終了した: {thread:?}"));
                }
                if self.k.thread_phase(thread) != Err(Error::Stale(Tag::Thread)) {
                    return Err(format!("ID-1: 終了したスレッドの ID がまだ生きている: {thread:?}"));
                }
            }
            Effect::ProcessExited { process, .. } => {
                // 通信路の端は、observe が先に外している。
                self.spaces.remove(&process);
                // 終わったプロセスのタイマは全て破棄されている。
                self.timer_owner.retain(|_, owner| *owner != process);
                kome::SpaceObserver::cleared(&mut Both::new(&mut self.shadow, &mut self.fast), process);
                let phase = self.k.process_phase(process);
                if !matches!(phase, Ok(ProcessPhase::Draining) | Err(Error::Stale(Tag::Process))) {
                    return Err(format!("PROC-1: 終了を通知したプロセスが {phase:?}"));
                }
            }
            Effect::ProcessReclaimed { process } => {
                retire(&mut self.gone_processes, process)?;
                if self.k.process_phase(process) != Err(Error::Stale(Tag::Process)) {
                    return Err(format!("ID-1: 回収したプロセスの ID がまだ生きている: {process:?}"));
                }
            }
            Effect::ObjectReclaimed { object } => {
                retire(&mut self.gone_objects, object)?;
                self.counted.remove(&object);
                self.outlived.remove(&object);
                // 両端の保持が無くなった通信路は回収され、その通知の資源はここで破棄される。
                for (channel, (pipe, readable, writable)) in self.pipes.iter().filter(|(_, (pipe, ..))| !pipe.gone()) {
                    if *readable == object || *writable == object || pipe.parcels().any(|(parcel, _)| parcel == Parcel::Object(object)) {
                        return Err(format!("IPC-1: 通信路 {channel:?} が使っている資源を破棄した: {object:?}"));
                    }
                }
                // 終了したスレッドの待機は、終了の通知より先に外れている。
                let waits = |thread: &ThreadId| self.k.thread_phase(*thread).is_ok();
                if self.blocked.iter().any(|(thread, wait)| waits(thread) && wait.targets.contains(&object)) {
                    return Err(format!("OBJ-1: 待機の対象を破棄した: {object:?}"));
                }
                if self.k.observe().signal_count(object) != Err(Error::Stale(Tag::Object)) {
                    return Err(format!("ID-1: 破棄した資源の ID がまだ生きている: {object:?}"));
                }
            }
            Effect::BackingReclaimed { backing } => {
                retire(&mut self.gone_backings, backing)?;
                self.backing_owner.remove(&backing).ok_or(format!("作っていない実体の回収を通知した: {backing:?}"))?;
                self.fast.backing_reclaimed(backing)?;
                if self.pipes.values().any(|(pipe, ..)| pipe.parcels().any(|(parcel, _)| parcel == Parcel::Backing(backing))) {
                    return Err(format!("IPC-1: 通信路が運んでいる実体を解放した: {backing:?}"));
                }
                if self.held.iter().any(|held| held.stale && held.backings.contains(&backing)) {
                    return Err(format!("MEM-1: 古い世代の実行が使っている実体を解放した: {backing:?}"));
                }
                // 終了処理の中の解放は、終了の通知より先に届く。資源を手放し終えたプロセスのモデルは見ない。
                let alive = |process: &ProcessId| {
                    matches!(self.k.process_phase(*process), Ok(ProcessPhase::Alive | ProcessPhase::Exiting))
                };
                if self.spaces.iter().any(|(process, space)| alive(process) && space.shows(backing)) {
                    return Err(format!("MEM-1: マッピングが残る実体を解放した: {backing:?}"));
                }
            }
            Effect::IoSubmit { io } => {
                if !self.submitted.insert(io) {
                    return Err(format!("FX-1: I/O を二度開始した: {io:?}"));
                }
                self.in_flight.push(io);
            }
            Effect::IoCancel { io } => {
                if !self.submitted.contains(&io) || !self.cancel_sent.insert(io) {
                    return Err(format!("FX-1: 開始していない I/O の取消、または二度目の取消: {io:?}"));
                }
            }
        }
        Ok(())
    }

    /// 操作の前に `seen` 個あったキューの、それより後ろを監視へ渡す。キューは取り出さない。
    /// 取り出されていない `Effect` の列 (操作の前に覚え、操作の後の列と突き合わせる)。
    fn pending(&self) -> Vec<Effect> {
        (0..self.k.pending_effects()).map_while(|at| self.k.peek_effect(at)).collect()
    }

    /// 操作の前の列 `seen` と今の列を突き合わせ、操作が足した `Effect` の始まりの位置を返す。
    ///
    /// 列の途中から外れるのは、実行が終わって要らなくなった中断の要求だけである (Kernel::peek_effect の
    /// 契約)。前の列の長さから読み始めると、外れた数だけ新しい `Effect` を読み飛ばす (レビュー 38ccff8 §F)。
    fn fresh_from(&self, seen: &[Effect]) -> Result<usize, String> {
        let mut at = 0usize;
        for old in seen {
            if self.k.peek_effect(at) == Some(*old) {
                at = at.saturating_add(1);
            } else if !matches!(old, Effect::Interrupt { .. }) {
                return Err(format!("FX-1: 取り出していない Effect が列から消えた: {old:?}"));
            }
        }
        Ok(at)
    }

    fn observe(&mut self, seen: &[Effect]) -> Result<(), String> {
        // 終了したプロセスの端は、終了の通知より先に外れている。捨てた中身が運んでいた資源の破棄も、
        // 通知より先に届く。モデルの端を先に外してから、順に見る。
        let first = self.fresh_from(seen)?;
        if first < seen.len() {
            self.reached.insert("fx:interrupt-withdrawn");
        }
        let mut at = first;
        while let Some(effect) = self.k.peek_effect(at) {
            if let Effect::ProcessExited { process, .. } = effect {
                for (pipe, ..) in self.pipes.values_mut() {
                    pipe.forget(process);
                }
            }
            at = at.saturating_add(1);
        }
        let mut at = first;
        while let Some(effect) = self.k.peek_effect(at) {
            self.on_effect(effect)?;
            self.effects.push(effect);
            at = at.saturating_add(1);
        }
        Ok(())
    }

    /// 登録したままの待機は、操作が済んだ後のモデルで成立していない。成立しているのに確定して
    /// いなければ、通知を取りこぼしている。対象のどれかの状態が分からない待機と、同じ対象を二度
    /// 挙げた待機は見ない。
    fn check_waits(&self) -> Result<(), String> {
        for (thread, wait) in &self.blocked {
            let mut seen = BTreeSet::new();
            let plain = !wait.targets.is_empty() && wait.targets.iter().all(|target| seen.insert(*target));
            let levels: Option<Vec<bool>> = wait.targets.iter().map(|target| self.level(*target)).collect();
            let (Some(levels), true, true) = (levels, plain, self.k.thread_phase(*thread).is_ok()) else { continue };
            let met = match wait.mode {
                WaitMode::Any => levels.contains(&true),
                WaitMode::All => !levels.contains(&false),
            };
            if met {
                return Err(format!("WAIT-1: 成立している待機が確定していない: {thread:?} {wait:?} {levels:?}"));
            }
        }
        Ok(())
    }

    /// 読むだけの口が、保持しているプロセスにだけ答えることを、生きている全てのプロセスと資源の組で比べる
    /// (自前レビュー e1d5472 §S2)。答える値は、保持を確かめない読み出しと同じ。通信路の端の保持はモデル (`pipes`) で
    /// 決める: 量はどちらかの端、次の長さは受ける端。
    fn check_reads(&mut self) -> Result<(), String> {
        let not_held = Some(Error::Refused(Refusal::NotHeld));
        let mut reached = Vec::new();
        for process in self.processes.iter().copied().filter(self.alive()) {
            for object in self.objects.iter().copied().filter(self.exists()) {
                let held = self.k.object_holds(process, object).is_ok_and(|held| held > 0);
                let (got, seen) = (self.k.signal_count(process, object), self.k.observe().signal_count(object));
                if (held && got != seen) || (!held && got.err() != not_held) {
                    return Err(format!("S2: {process:?} が {object:?} の数を読むと {got:?} (保持 {held}、数 {seen:?})"));
                }
                reached.push(if held { "read:held" } else { "read:not-held" });
            }
            for backing in self.backings.iter().copied().filter(self.backed()) {
                let held = self.k.backing_holds(process, backing).is_ok_and(|held| held > 0);
                let (got, seen) = (self.k.backing_len(process, backing), self.k.observe().backing_len(backing));
                if (held && got != seen) || (!held && got.err() != not_held) {
                    return Err(format!("S2: {process:?} が {backing:?} の長さを読むと {got:?} (保持 {held}、長さ {seen:?})"));
                }
            }
            for (channel, (pipe, ..)) in self.pipes.iter().filter(|(_, (pipe, ..))| !pipe.gone()) {
                let (sends, receives) = (pipe.holds(process, true), pipe.holds(process, false));
                let (queued, seen) = (self.k.channel_queued(process, *channel), self.k.observe().channel_queued(*channel));
                if ((sends || receives) && queued != seen) || (!(sends || receives) && queued.err() != not_held) {
                    return Err(format!("S2: {process:?} が {channel:?} の量を読むと {queued:?} (送る端 {sends}、受ける端 {receives}、量 {seen:?})"));
                }
                let (next, seen) = (self.k.next_message_len(process, *channel), self.k.observe().next_message_len(*channel));
                if (receives && next != seen) || (!receives && next.err() != not_held) {
                    return Err(format!("S2: {process:?} が {channel:?} の次の長さを読むと {next:?} (受ける端 {receives}、長さ {seen:?})"));
                }
                if sends && !receives {
                    reached.push("read:send-end-only");
                }
            }
        }
        self.reached.extend(reached);
        Ok(())
    }

    fn check_counts(&self) -> Result<(), String> {
        for (object, expected) in &self.counted {
            let actual = self.k.observe().signal_count(*object);
            if actual != Ok(*expected) {
                return Err(format!("{object:?} の数が {actual:?}、増減の合計は {expected}"));
            }
        }
        Ok(())
    }

    /// 自分で設定した割り当て。設定していなければ、割り当てなし。
    fn share(&self, process: ProcessId) -> Share {
        self.quotas.get(&process).copied().unwrap_or(Share::UNLIMITED)
    }

    /// `process` が `parcel` の資源を持つ数。
    fn holds(&self, process: ProcessId, parcel: Parcel) -> u32 {
        match parcel {
            Parcel::Object(object) => self.k.object_holds(process, object).unwrap_or(0),
            Parcel::Backing(backing) => self.k.backing_holds(process, backing).unwrap_or(0),
        }
    }

    /// 保持の種類数の、操作の前後の和から決める受理条件 (レビュー 3d324ba §1)。`before` は和の前の値 (送ってまだ
    /// 届いていない資源を含む) と縛り、`grows` は操作の全体で和が増えるか。増えて後の和が縛りを超えるときだけ拒む。
    fn admit_holdings(&self, process: ProcessId, parcel: Parcel, grows: bool) -> Result<Admit, String> {
        let what = match parcel {
            Parcel::Object(_) => "holdings:objects",
            Parcel::Backing(_) => "holdings:backings",
        };
        let Some((used, bound)) = self.bounded()?.get(&(process, what)).copied() else { return Ok(Admit::Exiting) };
        let after = if grows { used.saturating_add(1) } else { used };
        Ok(if after > used && after > bound { Admit::Quota } else { Admit::Accept { over: used > bound } })
    }

    /// `process` が `parcel` を送り出す操作の受理条件。最後の一つを送るなら和は変わらない。
    fn departure(&self, process: ProcessId, parcel: Parcel) -> Result<Admit, String> {
        match self.holds(process, parcel) {
            0 => Ok(Admit::NotHeld),
            held => self.admit_holdings(process, parcel, held > 1),
        }
    }

    /// `process` が、`sender` の送った `parcel` を受け取る操作の受理条件。自分が送ったものなら運ばれている数が
    /// 一つ減るので、持っていない種類でも和は変わらない。
    fn arrival(&self, process: ProcessId, parcel: Parcel, sender: ProcessId) -> Result<Admit, String> {
        if !self.alive()(&process) {
            return Ok(Admit::Exiting);
        }
        self.admit_holdings(process, parcel, sender != process && self.holds(process, parcel) == 0)
    }

    /// マッピングの数を変えうる操作の結果 `result` が、マッピング数の割り当てに合っているか (レビュー cfdfa0a §1.3)。
    /// `before` は操作の前の数。受理したなら、数が増えたときだけ割り当てに収まっている。Mappings で拒んだなら、
    /// 割り当てを外した写しで同じ操作 (`redo`) をすると数が増え、その数が割り当てを超える (増やさない操作を、
    /// 下げた割り当てだけを理由に拒んでいない)。
    fn mappings_within(
        &mut self,
        process: ProcessId,
        before: Option<usize>,
        result: Result<(), Error>,
        redo: impl FnOnce(&mut Kernel) -> Result<(), Error>,
    ) -> Result<(), String> {
        let Some(before) = before else { return Ok(()) };
        let quota = u64::from(self.share(process).mappings);
        let wide = |count: usize| u64::try_from(count).unwrap_or(u64::MAX);
        match result {
            Ok(()) => {
                let after = self.k.mapping_count(process).map_err(|error| format!("{error:?}"))?;
                if after > before && wide(after) > quota {
                    return Err(format!("マッピング数の割り当て {quota} を超えて {before} から {after} に増やす操作を受理した"));
                }
                if after <= before && wide(before) > quota {
                    self.reached.insert("quota:mappings-kept");
                }
                Ok(())
            }
            Err(Error::Exhausted(Resource::Mappings)) => {
                // 写しを復元できるのは、実行権も I/O も外に無いときだけ。
                if !(self.held.is_empty() && self.in_flight.is_empty()) {
                    return Ok(());
                }
                let snapshot = self.k.snapshot().map_err(|error| format!("写しを取れない: {error:?}"))?;
                let (mut copy, _) = snapshot.restore(InstanceId::new(u64::MAX)).map_err(|error| format!("写しを復元できない: {error:?}"))?;
                let open = copy.quota(process).map_err(|error| format!("{error:?}"))?.with_mappings(u32::MAX);
                copy.set_quota(process, open).map_err(|error| format!("{error:?}"))?;
                match redo(&mut copy) {
                    Ok(()) => {
                        let after = copy.mapping_count(process).map_err(|error| format!("{error:?}"))?;
                        if after <= before || wide(after) <= quota {
                            return Err(format!("割り当て {quota} を理由に、マッピングの数を {before} から {after} にする操作を拒否した"));
                        }
                        self.reached.insert("quota:mappings");
                        Ok(())
                    }
                    // 状態全体の上限に当たったか、数を確かめた後の別の理由で拒まれる (どちらでも受理はされない)。
                    Err(_) => Ok(()),
                }
            }
            Err(_) => Ok(()),
        }
    }

    /// 作る操作の結果が、割り当て `quota` と今の使用量 `used` (作った後の量は `after`) に合っているか。
    fn within(&mut self, result: Result<(), Error>, over: Resource, after: u64, quota: u64, tag: &'static str) -> Result<(), String> {
        match result {
            Ok(()) if after > quota => Err(format!("割り当て {quota} を超える {after} を受理した ({over:?})")),
            Err(Error::Exhausted(resource)) if resource == over && after <= quota => {
                Err(format!("割り当て {quota} に収まる {after} を {over:?} で拒否した"))
            }
            Err(Error::Exhausted(resource)) if resource == over => {
                self.reached.insert(tag);
                Ok(())
            }
            Ok(()) | Err(_) => Ok(()),
        }
    }

    /// 状態全体の上限と同じ種類で拒む割り当て (タイマ、実体のバイト数、通信路のバイト数) の結果が、
    /// 割り当てに合っているか。プロセスの作った後の量 `after` が割り当て `quota` に収まり、状態全体の
    /// 作った後の量 `total` も上限 `limit` に収まるのに `over` で拒んだら誤り。
    fn within_shared(&mut self, result: Result<(), Error>, over: Resource, (after, quota): (u64, u64), (total, limit): (u64, u64), tag: &'static str) -> Result<(), String> {
        match result {
            Ok(()) if after > quota => Err(format!("割り当て {quota} を超える {after} を受理した ({over:?})")),
            Err(Error::Exhausted(resource)) if resource == over && after <= quota && total <= limit => {
                Err(format!("割り当て {quota} に収まる {after} (全体 {total} / {limit}) を {over:?} で拒否した"))
            }
            Err(Error::Exhausted(resource)) if resource == over && after > quota && total <= limit => {
                self.reached.insert(tag);
                Ok(())
            }
            Ok(()) | Err(_) => Ok(()),
        }
    }

    /// 割り当てと上限で縛られる量の、モデルから数えた今の値 (レビュー 538391c §T2)。鍵はプロセスと
    /// 量の名前、値は使っている量とその縛り。保持の種類数には、送ってまだ届いていない資源も数える。
    fn bounded(&self) -> Result<Bounded, String> {
        let mut usage = BTreeMap::new();
        for process in self.processes.iter().copied().filter(self.alive()) {
            let share = self.share(process);
            let quota = self.k.quota(process).map_err(|error| format!("{error:?}"))?;
            let holds = u64::from(limits().holdings().min(quota.holdings()));
            let carried = |kind: fn(&Parcel) -> bool| {
                self.pipes.values().flat_map(|(pipe, ..)| pipe.parcels()).filter(|(parcel, sender)| *sender == process && kind(parcel)).count()
            };
            let objects = self.objects.iter().filter(|object| self.k.object_holds(process, **object).is_ok_and(|held| held > 0)).count();
            let backings = self.backings.iter().filter(|backing| self.k.backing_holds(process, **backing).is_ok_and(|held| held > 0)).count();
            let ends = |sending: bool| self.pipes.values().filter(|(pipe, ..)| pipe.holds(process, sending)).count();
            let held_objects = wide(objects)?.saturating_add(wide(carried(|parcel| matches!(parcel, Parcel::Object(_))))?);
            let held_backings = wide(backings)?.saturating_add(wide(carried(|parcel| matches!(parcel, Parcel::Backing(_))))?);
            usage.insert((process, "holdings:objects"), (held_objects, holds));
            usage.insert((process, "holdings:backings"), (held_backings, holds));
            usage.insert((process, "holdings:senders"), (wide(ends(true))?, holds));
            usage.insert((process, "holdings:receivers"), (wide(ends(false))?, holds));
            let timers = self.timer_owner.values().filter(|owner| **owner == process).count();
            usage.insert((process, "timers"), (wide(timers)?, u64::from(share.timers)));
            let ios = self.io_owner.iter().filter(|(io, owner)| **owner == process && self.k.io_phase(**io).is_ok()).count();
            usage.insert((process, "ios"), (wide(ios)?, u64::from(share.ios)));
            usage.insert((process, "backing-bytes"), (bytes_of(self.backing_owner.values(), Some(process)), share.backing_bytes));
            usage.insert((process, "channel-bytes"), (bytes_of(self.channel_owner.values(), Some(process)), share.channel_bytes));
        }
        Ok(usage)
    }

    /// 割り当てと上限が効いていること (レビュー 538391c §T2)。状態全体の量は上限を超えない。プロセスの量は、
    /// 割り当てを超えているなら操作の前より増えていない (割り当てを今の量より下げられるので、超えていること
    /// そのものは誤りでない)。
    fn check_bounds(&mut self, before: &Bounded) -> Result<(), String> {
        let after = self.bounded()?;
        for ((process, what), (used, bound)) in &after {
            let had = before.get(&(*process, *what)).map_or(0, |(used, _)| *used);
            if used > bound && *used > had {
                return Err(format!("{process:?} の {what} が縛り {bound} を超えて {had} から {used} に増えた"));
            }
            if used == bound && what.starts_with("holdings:") {
                self.reached.insert("bound:holdings-full");
            }
            if used == bound && *what == "holdings:objects" && self.pipes.values().any(|(pipe, ..)| pipe.parcels().any(|(_, sender)| sender == *process)) {
                self.reached.insert("bound:holdings-carried");
            }
        }
        let limits = limits();
        let totals = [
            ("timers", wide(self.timer_owner.len())?, u64::from(limits.timers())),
            ("ios", wide(self.io_owner.keys().filter(|io| self.k.io_phase(**io).is_ok()).count())?, u64::from(limits.ios())),
            ("backing-bytes", bytes_of(self.backing_owner.values(), None), limits.backing_bytes()),
            ("channel-bytes", bytes_of(self.channel_owner.values(), None), limits.channel_bytes()),
        ];
        for (what, used, limit) in totals {
            if used > limit {
                return Err(format!("状態全体の {what} が上限 {limit} を超えて {used}"));
            }
            if used == limit && what == "channel-bytes" {
                self.reached.insert("bound:channel-bytes-full");
            }
        }
        Ok(())
    }

    fn rank(&self, thread: ThreadId) -> u8 {
        self.ranks.get(&thread).copied().unwrap_or(Priority::DEFAULT.get())
    }

    /// 古い世代の実行が残っていないプロセスのスレッドか (残っていれば貸せない)。
    fn open(&self, thread: ThreadId) -> bool {
        self.k.process_of(thread).is_ok_and(|process| !self.held.iter().any(|held| held.permit.process() == process && held.stale))
    }

    /// 貸せる状態のスレッドの記録を、今の状態に合わせる。新しく貸せる状態になったものには、今の操作の番号を付ける。
    fn note_ready(&mut self) {
        for thread in &self.threads {
            let ready = self.k.thread_phase(*thread) == Ok(ThreadPhase::Ready) && self.k.suspend_count(*thread) == Ok(0);
            if ready {
                self.since.entry(*thread).or_insert(self.steps);
            } else {
                self.since.remove(thread);
            }
        }
    }

    /// 貸された実行権を確かめて記録する。`named` は、スレッドを名指しして借りたか。
    fn lent(&mut self, permit: RunPermit, named: bool) -> Result<(), String> {
        let (process, picked) = (permit.process(), permit.thread());
        for held in &self.held {
            if held.permit.thread() == picked || held.permit.worker() == permit.worker() {
                return Err(format!("RUN-1: 実行権が重複した: {permit:?}"));
            }
            if held.permit.process() == process && held.stale {
                return Err(format!("MEM-3: 古い世代の実行が残るプロセスへ貸した: {permit:?}"));
            }
        }
        if permit.instance() != self.k.instance() || Ok(permit.map()) != self.k.map_generation(process) {
            return Err(format!("実行権の内容が状態と一致しない: {permit:?}"));
        }
        let Some(mine) = self.since.get(&picked).copied() else {
            return Err(format!("RUN-2: 貸せる状態でないスレッドへ貸した: {permit:?}"));
        };
        if !named {
            // 貸す順序: 優先度が最も高いものの中で、最も先に貸せる状態になったもの。
            for (other, theirs) in &self.since {
                if *other == picked || !self.open(*other) {
                    continue;
                }
                if self.rank(*other) > self.rank(picked) {
                    return Err(format!("RUN-2: 優先度の高い {other:?} を飛ばして {picked:?} へ貸した"));
                }
                if self.rank(*other) == self.rank(picked) && *theirs < mine {
                    return Err(format!("RUN-2: 先に実行待ちになった {other:?} を飛ばして {picked:?} へ貸した"));
                }
                if self.rank(*other) < self.rank(picked) && *theirs < mine {
                    self.reached.insert("run:outranked");
                }
            }
        }
        // 前の実行への中断の求めが置き場に残ったまま、同じ worker が次の実行を借りた。
        match self.asked.get(&permit.worker()) {
            Some(earlier) if *earlier == picked => self.reached.insert("run:again-after-interrupt"),
            Some(_) => self.reached.insert("run:other-thread-after-interrupt"),
            None => false,
        };
        let backings = self.spaces.get(&process).map(|space| space.backings().collect()).unwrap_or_default();
        self.held.push(Held { permit, backings, stale: false, interrupted: false });
        Ok(())
    }

    /// 参照ホストの表現で見た中断の求めが、Kernel がその実行へ中断を要求したかと一致するか。
    /// 別のスレッドや前の実行への求めを、今の実行への求めと取り違えない。
    fn check_interrupts(&self) -> Result<(), String> {
        for held in &self.held {
            let slot = usize::try_from(held.permit.worker().get()).ok().and_then(|at| self.slots.get(at));
            let seen = slot.ok_or("置き場の無い worker へ貸した")?.watch().requested(&held.permit);
            if seen != held.interrupted {
                return Err(format!("RUN-1: {:?} への中断の求めが、ホストから見ると {seen}、Kernel の要求は {}", held.permit, held.interrupted));
            }
        }
        Ok(())
    }

    /// 実体の `places` のバイトを、実行できる権限で見せている (プロセス, アドレス) の全て。モデルのページから引く。
    fn shown_as_code(&self, places: &[(BackingId, u64)]) -> BTreeSet<(ProcessId, u64)> {
        let mut shown = BTreeSet::new();
        for (process, model) in &self.spaces {
            for (backing, offset) in places {
                shown.extend(model.executes(*backing, *offset, PAGE).map(|addr| (*process, addr)));
            }
        }
        shown
    }

    /// モデルとカーネルで、すべての通信路の中身の量、次の長さ、読める・書けるの通知を比べる。
    /// 両端の保持が無くなった通信路は、回収されていることを確かめてモデルから外し、その通知の
    /// 資源は破棄されるまで `outlived` で追い続ける。
    fn check_pipes(&mut self) -> Result<(), String> {
        let mut reclaimed = Vec::new();
        for (channel, (pipe, readable, writable)) in &self.pipes {
            let queued = self.k.observe().channel_queued(*channel);
            if pipe.gone() {
                if queued != Err(Error::Stale(Tag::Channel)) {
                    return Err(format!("IPC-1: 両端の保持が無い通信路が残っている: {channel:?} {queued:?}"));
                }
                reclaimed.push((*channel, [*readable, *writable]));
                self.reached.insert("reclaimed");
                continue;
            }
            let wide = |len: usize| u64::try_from(len).map_err(|error| error.to_string());
            let next = pipe.next_len().map(wide).transpose()?;
            if queued != Ok(wide(pipe.queued())?) || self.k.observe().next_message_len(*channel) != Ok(next) {
                return Err(format!("IPC-1: 通信路 {channel:?} の中身が {queued:?}、モデルは {}", pipe.queued()));
            }
            let levels = (self.k.observe().signal_count(*readable), self.k.observe().signal_count(*writable));
            if levels != (Ok(u64::from(pipe.readable())), Ok(u64::from(pipe.writable()))) {
                return Err(format!(
                    "IPC-1: 通信路 {channel:?} の通知が {levels:?}、モデルは 読める {} 書ける {}",
                    pipe.readable(),
                    pipe.writable()
                ));
            }
        }
        for (channel, ends) in reclaimed {
            self.pipes.remove(&channel);
            self.channel_owner.remove(&channel).ok_or(format!("作っていない通信路を回収した: {channel:?}"))?;
            // 破棄の通知が既に来ていれば、もう追わない。
            self.outlived.extend(ends.into_iter().filter(|end| !self.gone_objects.contains(end)));
        }
        for object in &self.outlived {
            if self.k.observe().signal_count(*object) != Ok(1) {
                return Err(format!("IPC-1: 回収した通信路の通知 {object:?} が {:?}、終端では 1", self.k.observe().signal_count(*object)));
            }
            self.reached.insert("notice-outlived");
        }
        Ok(())
    }

    /// モデルとカーネルで、すべてのページの見え方を比べる。
    fn check_space(&self, process: ProcessId) -> Result<(), String> {
        let Some(model) = self.spaces.get(&process) else { return Ok(()) };
        if self.k.process_phase(process).is_err() {
            return Ok(());
        }
        for page in 0..PAGES.saturating_add(4) {
            for (access, touch) in [(Access::Read, Touch::Read), (Access::Write, Touch::Write), (Access::Execute, Touch::Execute)] {
                let within = 0x10;
                let addr = page.saturating_mul(PAGE).saturating_add(within);
                let range = GuestRange::new(GuestAddr::new(addr), 1).ok_or("範囲")?;
                let actual = match self.k.translate(process, range, access).map_err(|error| format!("{error:?}"))? {
                    Ok(span) if span.bytes() == 1 => Expect::Reaches(span.backing(), span.offset().get()),
                    Ok(span) => return Err(format!("1 バイトの要求に {} バイトの区間", span.bytes())),
                    Err(fault) if fault.addr() != GuestAddr::new(addr) => {
                        return Err(format!("失敗のアドレスが {:?}、要求は {addr:#x}", fault.addr()));
                    }
                    Err(fault) => match fault.kind() {
                        MemFaultKind::Unmapped => Expect::Unmapped,
                        MemFaultKind::Reserved => Expect::Reserved,
                        MemFaultKind::Denied => Expect::Denied,
                        MemFaultKind::Guarded => Expect::Guarded,
                        MemFaultKind::CopyOnWrite => Expect::CopyOnWrite,
                    },
                };
                let expected = model.expect(page, within, touch);
                if actual != expected {
                    return Err(format!("ページ {page} の {access:?}: カーネル {actual:?}、モデル {expected:?}"));
                }
            }
        }
        Ok(())
    }

    /// 通知だけから組み立てたアドレス空間が、モデルと同じか。世代も、最後に知らされたものが今の世代か。
    fn check_shadow(&self, process: ProcessId) -> Result<(), String> {
        let Some(model) = self.spaces.get(&process) else { return Ok(()) };
        let seen = self.shadow.space(process).cloned().unwrap_or_default();
        if seen != *model {
            return Err(format!("MEM-2: 通知から組み立てた {process:?} のアドレス空間が、モデルと違う"));
        }
        let told = self.shadow.generation(process);
        if told.is_some() && told != self.k.map_generation(process).ok() {
            return Err(format!("MEM-3: 最後に知らされた世代 {told:?} が、{process:?} の今の世代と違う"));
        }
        Ok(())
    }

    /// モデルのページから引いた、`len` バイトの行き先。届かない位置があれば、最初のものの種類。
    fn reach(&self, process: ProcessId, start: u64, len: u64, touch: Touch) -> Result<Vec<(BackingId, u64)>, (u64, MemFaultKind)> {
        let model = self.spaces.get(&process);
        let mut places = Vec::new();
        for addr in start..start.saturating_add(len) {
            let expected = model.map_or(Expect::Unmapped, |model| model.expect(addr / PAGE, addr % PAGE, touch));
            match expected {
                Expect::Reaches(backing, offset) => places.push((backing, offset)),
                Expect::Unmapped => return Err((addr, MemFaultKind::Unmapped)),
                Expect::Reserved => return Err((addr, MemFaultKind::Reserved)),
                Expect::Denied => return Err((addr, MemFaultKind::Denied)),
                Expect::Guarded => return Err((addr, MemFaultKind::Guarded)),
                Expect::CopyOnWrite => return Err((addr, MemFaultKind::CopyOnWrite)),
            }
        }
        Ok(places)
    }

    /// 基準の経路で済ませた読み書きと同じバイトを、一バイトずつ速い経路でたどる。表に当たった
    /// バイトは、位置から逆に引いた実体の内容を読み書きし、モデルの内容と比べる。書き込みは、基準の
    /// 経路が書いた値を反転した値を書く (速い経路の書き込みが、内容に現れる)。失敗したら、そこで止まる。
    fn fast_pass(&mut self, process: ProcessId, start: u64, len: u64, writing: bool, data: &[u8]) -> Result<(), String> {
        let touch = if writing { Touch::Write } else { Touch::Read };
        for (at, addr) in (start..start.saturating_add(len)).enumerate() {
            let expected = self.spaces.get(&process).map_or(Expect::Unmapped, |model| model.expect(addr / PAGE, addr % PAGE, touch));
            let reached = self.fast.access(&self.k, process, addr, writing, expected)?;
            match (reached, expected) {
                (Reached::At(backing, offset), Expect::Reaches(model_backing, model_offset)) => {
                    if writing {
                        let value = !data.get(at).copied().ok_or("書くバイト")?;
                        self.store.set(backing, offset, value);
                        self.content.set(model_backing, model_offset, value);
                        self.reached.insert("fast:written");
                    } else if self.store.byte(backing, offset) != self.content.byte(model_backing, model_offset) {
                        return Err(format!("MEM-4: {addr:#x} から速い経路で読んだ内容が、モデルと違う"));
                    } else {
                        self.reached.insert("fast:read");
                    }
                }
                (Reached::At(..), expected) => return Err(format!("MEM-4: {addr:#x} が表に当たったが、モデルは {expected:?}")),
                (Reached::Slow, _) => {
                    self.reached.insert(if writing { "fast:slow-write" } else { "fast:slow-read" });
                }
                (Reached::Barred, _) => {
                    self.reached.insert("fast:code-not-written");
                }
                (Reached::Wide, _) => {
                    self.reached.insert("fast:wide-table");
                }
                (Reached::Fault, _) => {
                    self.reached.insert("fast:fault");
                    break;
                }
            }
        }
        if self.store != self.content {
            return Err(format!("MEM-4: {start:#x} への速い経路の書き込みの後、実体の内容がモデルと違う"));
        }
        Ok(())
    }

    /// 成功したアクセスに重ねた、速い経路の手入れ。入力のバイトを新しく使わず、アクセスの長さで選ぶ:
    /// `start` のコードを変換する、書かれた頁を取り出す、変換したコードを捨てる。
    fn fast_upkeep(&mut self, process: ProcessId, start: u64, len: u64) -> Result<(), String> {
        match len % 4 {
            0 => {
                let expected = self.spaces.get(&process).map_or(Expect::Unmapped, |model| model.expect(start / PAGE, start % PAGE, Touch::Execute));
                // 二つに一つは、他の表へ知らせない (使う前に合わせるときに気づく。レビュー 3d324ba §2)。
                let tell = (start / PAGE).is_multiple_of(2);
                // 変換する側の実行を、場所の頁の中の位置で選ぶ: 実行の外、このプロセスの実行の中、貸した実行のどれか
                // (他のプロセスのものでありうる) の中 (自前レビュー 282563c §N1)。
                let by = match start % 3 {
                    0 => None,
                    1 => self.held.iter().find(|held| held.permit.process() == process),
                    _ => self.held.first(),
                }
                .map(|held| &held.permit);
                let own = usize::from(by.is_some());
                let (crowded, elsewhere) = (self.k.running_count() > own, by.is_some_and(|permit| permit.process() != process));
                let translated = self.fast.translate_code(&self.k, process, start, expected, tell, by)?;
                self.reached.insert(match (translated, tell, elsewhere, crowded) {
                    (true, true, _, _) => "fast:code-translated",
                    (true, false, _, _) => "fast:code-untold",
                    (false, _, true, _) => "fast:code-run-of-another-process",
                    (false, _, false, true) => if by.is_some() { "fast:code-writers-running" } else { "fast:code-idle-while-running" },
                    (false, _, false, false) => "fast:code-fault",
                });
                if translated && by.is_some() {
                    self.reached.insert("fast:code-translated-in-run");
                }
                if translated {
                    // 変換した直後のコードの頁へ書き込みを試す。書ける頁でも速い経路に載ってはならない。
                    let write = self.spaces.get(&process).map_or(Expect::Unmapped, |model| model.expect(start / PAGE, start % PAGE, Touch::Write));
                    match self.fast.access(&self.k, process, start, true, write)? {
                        Reached::At(..) => return Err(format!("MEM-4: 変換したコードの頁 {start:#x} への書き込みが速い経路に載った")),
                        Reached::Barred => {
                            self.reached.insert("fast:code-not-written");
                        }
                        Reached::Slow | Reached::Wide | Reached::Fault => {}
                    }
                }
            }
            1 => {
                let taken = self.fast.take_dirty(&self.k, process)?;
                self.reached.insert(if taken == 0 { "fast:dirty-none" } else { "fast:dirty-taken" });
            }
            2 if self.fast.release_code(start / PAGE)? => {
                self.reached.insert("fast:code-released");
            }
            // 全てのコードを捨てる。同じ集まりを空にするか、新しい集まりに差し替える。
            _ if (start / PAGE).is_multiple_of(3) => {
                let (how, tag) = if start.is_multiple_of(2) {
                    (Discard::Clear, "fast:code-cleared")
                } else {
                    let granule = self.fast.granule();
                    let fresh = self.quiet("code_pages", |k| k.code_pages(granule)).map_err(|error| format!("集まりを作れない: {error:?}"))?;
                    (Discard::Replace(fresh), "fast:code-replaced")
                };
                self.fast.discard_code(how)?;
                self.reached.insert(tag);
            }
            _ if self.fast.release_code(start / PAGE)? => {
                self.reached.insert("fast:code-released");
            }
            _ => {}
        }
        Ok(())
    }

    /// 権限を変えた範囲とその両隣に、一つにまとめられる項目が分かれたまま残っていないか。
    /// 変更を繰り返しても、項目の数は見え方の違いの数を超えない。
    /// `process` の `first` ページから `count` ページの権限を `perm` に変え、モデルと照合する。
    fn protect_step(&mut self, process: ProcessId, first: u64, count: u64, perm: Perm) -> Result<Outcome, String> {
        let prot = prot_of(perm);
        let range = pages(first, count).ok_or("範囲")?;
        let coverable = self.spaces.get(&process).is_some_and(|space| space.all_backed(first, count));
        let before = self.k.map_generation(process);
        let pending = self.k.pending_effects();
        let count_before = self.k.mapping_count(process).ok();
        // 終わったプロセスは名指せない (変更も拒まれ、境目を比べない)。
        let starts_before = self.mapping_starts(process).unwrap_or_default();
        let result = protect_observed(&mut self.k, &mut Both::new(&mut self.shadow, &mut self.fast), process, range, prot);
        self.mappings_within(process, count_before, result.map(|_| ()), |k| k.protect(process, range, prot).map(|_| ()))?;
        Ok(match result {
            Ok(_) if !coverable => {
                return Err(format!("実体の無い部分を含む範囲の権限変更を受理した: {range:?}"));
            }
            Err(Error::Refused(Refusal::NotMapped | Refusal::NotBacked)) if coverable => {
                return Err(format!("モデルではすべて実体のある範囲を拒否した: {range:?}"));
            }
            Ok(generation) => {
                let space = self.spaces.get_mut(&process).ok_or("モデル")?;
                let (changed, lost) = space.protect(first, count, perm);
                // 何も変わらない変更は世代を進めない。変わる変更は進める。
                if (Ok(generation) != before) != changed {
                    return Err(format!("権限の変更 (変化 {changed}) の前後の世代: {before:?} → {generation:?}"));
                }
                // 権限が減らない変更は、実行中のスレッドへ中断を要求しない。
                if !lost && self.k.pending_effects() != pending {
                    return Err(format!("権限が減らない変更で Effect が出た: {range:?}"));
                }
                if changed {
                    self.check_merged(process, first, count)?;
                    self.check_untouched_beyond(process, first, count, &starts_before)?;
                }
                self.space_changed(process, lost)?;
                Outcome::Accepted
            }
            Err(error) => Outcome::Refused(error),
        })
    }

    /// 書き込み時の複製の範囲を差し替える一歩。モデルが差し替えられると言う範囲は、範囲や実体の理由でしか拒まない。
    /// 受理したら、差し替え先の内容は、範囲が前に見せていた内容と同じである (モデルの内容から予想する)。
    fn privatize_step(&mut self, process: ProcessId, first: u64, count: u64, backing: BackingId, offset: u64) -> Result<Outcome, String> {
        let range = pages(first, count).ok_or("範囲")?;
        let model = self.spaces.get(&process).cloned().unwrap_or_default();
        let possible = model.privatizable(first, count, backing);
        // 写す内容: 範囲の各バイトが今届く位置の、モデルの内容。
        let mut copied = Vec::new();
        if possible {
            for index in 0..count {
                let Some(Page::Backed { backing: from, offset: at, .. }) = model.page(first.saturating_add(index)) else { return Err("モデルの差し替えの範囲".to_owned()) };
                let to = offset.saturating_add(index.saturating_mul(PAGE));
                for within in 0..PAGE {
                    copied.push((to.saturating_add(within), self.content.byte(from, at.saturating_add(within))));
                }
            }
        }
        let count_before = self.k.mapping_count(process).ok();
        let bytes_before = self.k.mapped_bytes(process).ok();
        // 準備の答えは、続けて行う差し替えの答えと同じ (準備が通せば、差し替えは拒まない)。
        let prepared = self.k.prepare_privatize(process, range, backing, BackingOffset::new(offset));
        let result = privatize_observed(&mut self.k, &mut self.store, &mut Both::new(&mut self.shadow, &mut self.fast), process, range, backing, BackingOffset::new(offset));
        let kernel_result = match result {
            Ok(_) => Ok(()),
            Err(PrivatizeError::Kernel(error)) => Err(error),
            Err(PrivatizeError::Host(error)) => return Err(format!("差し替えが backend の失敗 {error:?} (backend は失敗しない)")),
        };
        if prepared.err() != kernel_result.as_ref().err().copied() {
            return Err(format!("差し替えの準備 {prepared:?} と差し替え {kernel_result:?} の答えが違う"));
        }
        self.named(process, &[], Some(backing), kernel_result.is_ok(), kernel_result.as_ref().err())?;
        self.mappings_within(process, count_before, kernel_result, |k| k.apply(Input::Privatize(process, range, backing, BackingOffset::new(offset))).map(|_| ()))?;
        Ok(match kernel_result {
            Ok(()) if !possible => return Err(format!("モデルでは差し替えられない範囲を差し替えた: {range:?} → {backing:?}")),
            Err(Error::Refused(Refusal::NotMapped | Refusal::NotBacked | Refusal::NotCopyOnWrite | Refusal::SameBacking)) if possible => {
                return Err(format!("モデルでは差し替えられる範囲を拒否した: {range:?} → {backing:?}"));
            }
            Ok(()) => {
                if self.k.mapped_bytes(process).ok() != bytes_before {
                    return Err("差し替えで対応づけのバイト数が変わった".to_owned());
                }
                for (at, value) in copied {
                    self.content.set(backing, at, value);
                }
                if self.store != self.content {
                    return Err(format!("MEM-2: {range:?} を差し替えた後、差し替え先の内容がモデルと違う"));
                }
                let space = self.spaces.get_mut(&process).ok_or("モデル")?;
                space.privatize(first, count, backing, offset, PAGE);
                self.reached.insert("mem:privatized");
                self.space_changed(process, true)?;
                Outcome::Accepted
            }
            Err(error) => {
                if self.store != self.content {
                    return Err(format!("拒まれた差し替え ({error:?}) が内容を変えた"));
                }
                Outcome::Refused(error)
            }
        })
    }

    /// `page` を含むマッピングが全て実体つきなら、その最初のページとページ数。
    fn whole_backed_mapping(&self, process: ProcessId, page: u64) -> Option<(u64, u64)> {
        let mapping = self.k.mapping_at(process, GuestAddr::new(page.saturating_mul(PAGE))).ok()??;
        let range = mapping.range();
        let first = range.start().get() / PAGE;
        let count = (range.last().get() / PAGE).checked_sub(first)?.checked_add(1)?;
        self.spaces.get(&process).is_some_and(|space| space.all_backed(first, count)).then_some((first, count))
    }

    fn check_merged(&self, process: ProcessId, first: u64, count: u64) -> Result<(), String> {
        let model = self.spaces.get(&process).ok_or("モデル")?;
        let mut from = GuestAddr::new(0);
        let mut previous: Option<GuestRange> = None;
        while let Some(mapping) = self.k.next_mapping(process, from).map_err(|error| format!("{error:?}"))? {
            let range = mapping.range();
            let page = range.start().get() / PAGE;
            let touches = previous.is_some_and(|before| before.last().get().checked_add(1) == Some(range.start().get()));
            let near = page >= first && page <= first.saturating_add(count);
            if touches && near && model.continues(page, PAGE) {
                return Err(format!("MEM-2: まとめられる項目が分かれたまま残った: ページ {page} の前後"));
            }
            previous = Some(range);
            let Some(next) = range.last().get().checked_add(1) else { break };
            from = GuestAddr::new(next);
        }
        Ok(())
    }

    /// `process` のマッピングの先頭のページを、番地の順に並べる。
    fn mapping_starts(&self, process: ProcessId) -> Result<Vec<u64>, String> {
        let mut starts = Vec::new();
        let mut from = GuestAddr::new(0);
        while let Some(mapping) = self.k.next_mapping(process, from).map_err(|error| format!("{error:?}"))? {
            let range = mapping.range();
            starts.push(range.start().get() / PAGE);
            let Some(next) = range.last().get().checked_add(1) else { break };
            from = GuestAddr::new(next);
        }
        Ok(starts)
    }

    /// 権限の変更が、範囲 (`first` ページから `count` ページ) の外の項目の境目を動かしていないか。分割と結合が
    /// 境目を足し引きできるのは、範囲の先頭 (`first`) と範囲の直後 (`first + count`) だけである。それより外の
    /// 境目が消えたなら、変更が範囲の先まで項目をまとめている。割り当ての判定は範囲とその両隣の結合だけを数える
    /// ので、まとめすぎると判定に使った数と残る数が食い違う (自前レビュー 282563c §R2-1、§R3-1)。
    /// 範囲の外に、分かれたまま続いている組があったときに `mem:untouched-beyond` に届く。
    fn check_untouched_beyond(&mut self, process: ProcessId, first: u64, count: u64, before: &[u64]) -> Result<(), String> {
        let end = first.saturating_add(count);
        let outside = |page: &&u64| **page < first || **page > end;
        let after = self.mapping_starts(process)?;
        let kept: Vec<u64> = before.iter().filter(outside).copied().collect();
        let now: Vec<u64> = after.iter().filter(outside).copied().collect();
        if kept != now {
            return Err(format!("MEM-2: 範囲 (ページ {first} から {count} ページ) の外の項目の境目が {kept:?} から {now:?} に変わった"));
        }
        let model = self.spaces.get(&process).ok_or("モデル")?;
        if now.iter().any(|page| model.continues(*page, PAGE)) {
            self.reached.insert("mem:untouched-beyond");
        }
        Ok(())
    }

    fn outcome(byte: u8) -> IoOutcome {
        let transferred = u64::from(byte >> 2);
        match byte & 3 {
            0 | 1 => IoOutcome::Done { transferred },
            2 => IoOutcome::Failed { error: HostError::new(5), transferred },
            _ => IoOutcome::Cancelled { transferred },
        }
    }

    fn op(&mut self, code: u8, r: &mut Reader<'_>) -> Result<Outcome, String> {
        let page = PageSize::new(PAGE).ok_or("ページの大きさ")?;
        Ok(match code {
            0 => {
                let width = if r.flag() { AddrWidth::Bits32 } else { AddrWidth::Bits64 };
                match self.loud("create_process", |k| k.create_process(width, page)) {
                    Ok((process, exit)) => {
                        fresh(&self.gone_processes, process)?;
                        fresh(&self.gone_objects, exit)?;
                        self.processes.push(process);
                        self.objects.push(exit);
                        self.spaces.insert(process, Pages::default());
                        self.fast.process_created(process)?;
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            1 => {
                if r.below(6) != 0 {
                    return Ok(Outcome::Skipped);
                }
                let Some(process) = r.prefer(&self.processes, self.alive()) else { return Ok(Outcome::Skipped) };
                done(self.quiet("exit_process", |k| k.exit_process(process, ExitCode::new(u64::from(r.byte())))))
            }
            2 => {
                let Some(process) = r.prefer(&self.processes, self.alive()) else { return Ok(Outcome::Skipped) };
                let start = if r.below(4) == 0 { Start::Suspended } else { Start::Ready };
                let live = self.threads.iter().filter(|thread| self.k.process_of(**thread) == Ok(process)).count();
                let after = u64::try_from(live).map_err(|e| e.to_string())?.saturating_add(1);
                let made = self.loud("create_thread", |k| k.create_thread(process, start));
                self.within(made.map(|_| ()), Resource::ProcessThreads, after, u64::from(self.share(process).threads), "quota:threads")?;
                match made {
                    Ok((thread, exit)) => {
                        fresh(&self.gone_threads, thread)?;
                        fresh(&self.gone_objects, exit)?;
                        self.threads.push(thread);
                        self.objects.push(exit);
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            3 => {
                let Some(thread) = r.prefer(&self.threads, self.in_phase(ThreadPhase::Servicing)) else { return Ok(Outcome::Skipped) };
                done(self.quiet("continue_thread", |k| k.continue_thread(thread)))
            }
            4 => {
                let Some(thread) = r.pick(&self.threads) else { return Ok(Outcome::Skipped) };
                done(self.quiet("suspend_thread", |k| k.suspend_thread(thread)).map(|_| ()))
            }
            5 => {
                let Some(thread) = r.prefer(&self.threads, |thread| self.k.suspend_count(*thread).is_ok_and(|count| count > 0)) else { return Ok(Outcome::Skipped) };
                done(self.quiet("unsuspend_thread", |k| k.unsuspend_thread(thread)).map(|_| ()))
            }
            6 => {
                if r.below(3) != 0 {
                    return Ok(Outcome::Skipped);
                }
                let Some(thread) = r.pick(&self.threads) else { return Ok(Outcome::Skipped) };
                done(self.quiet("terminate_thread", |k| k.terminate_thread(thread, ExitCode::new(u64::from(r.byte())))))
            }
            7 | 8 => {
                let worker = WorkerId::new(u32::try_from(r.below(u64::from(WORKERS))).map_err(|e| e.to_string())?);
                match self.quiet("grant", |k| k.grant(worker)) {
                    Ok(Some(permit)) => {
                        self.lent(permit, false)?;
                        Outcome::Accepted
                    }
                    Ok(None) => {
                        if let Some(idle) = self.since.keys().find(|thread| self.open(**thread)) {
                            return Err(format!("RUN-2: 貸せるスレッド {idle:?} があるのに貸さなかった"));
                        }
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            9 | 10 => {
                if self.held.is_empty() {
                    return Ok(Outcome::Skipped);
                }
                let at = usize::try_from(r.below(u64::try_from(self.held.len()).map_err(|e| e.to_string())?))
                    .map_err(|e| e.to_string())?;
                let held = self.held.remove(at);
                let fault = MemFault::new(GuestAddr::new(u64::from(r.byte())), MemFaultKind::Unmapped);
                let choice = r.below(9);
                if choice == 8 {
                    return self.abandon(held);
                }
                let (stop, tag) = match choice {
                    0 | 1 => (Stop::Trap, "run:trap"),
                    2 => (Stop::Yielded, "run:yielded"),
                    3 | 4 => (Stop::BudgetExhausted, "run:budget"),
                    5 => (Stop::Interrupted, "run:interrupted"),
                    6 => (Stop::Fault(fault), "run:fault"),
                    _ => (Stop::Exited(ExitCode::new(u64::from(r.byte()))), "run:exited"),
                };
                let consumed = Budget::new(u64::from(r.byte() & 0x1f));
                // 状況と合わない理由は、実行権を消費せずに拒否される。
                let mismatch = match stop {
                    Stop::BudgetExhausted if consumed < limits().quantum() => Some((Refusal::BudgetRemains, "run:budget-remains")),
                    Stop::Interrupted if !held.interrupted => Some((Refusal::NotInterrupted, "run:not-interrupted")),
                    Stop::BudgetExhausted | Stop::Yielded | Stop::Interrupted | Stop::Trap | Stop::Fault(_) | Stop::Exited(_) => None,
                };
                // 届け先を間違えても実行権は失われない: 別の実行インスタンスは、実行を始める前に
                // 受け取らずに返す。返すときも同じ。
                let (mut stranger, _) = Kernel::new(InstanceId::new(u64::MAX), Limits::DEFAULT.with_effects(1))
                    .map_err(|error| format!("別の実行インスタンスを作れない: {error:?}"))?;
                let mut strangers = kome::Contexts::<()>::new(&stranger);
                let permit = match kome::start_run(&mut stranger, held.permit, &mut strangers) {
                    Err(kome::NotStarted::Rejected { permit, error: Error::Foreign }) => permit,
                    other => return Err(format!("RUN-1: 別の実行インスタンスが実行を始めた、または実行権を返さなかった: {other:?}")),
                };
                let permit = match stranger.relinquish(permit, stop, consumed) {
                    Err(NotRelinquished::Rejected(permit, Error::Foreign)) => permit,
                    other => return Err(format!("RUN-1: 別の実行インスタンスが実行権を受理した、または返さなかった: {other:?}")),
                };
                let (permit, stop) = match (self.quiet("relinquish", |k| k.relinquish(permit, stop, consumed)), mismatch) {
                    (Err(NotRelinquished::Rejected(permit, Error::Refused(refusal))), Some((expected, tag))) if refusal == expected => {
                        self.reached.insert(tag);
                        (Some(permit), Stop::Trap)
                    }
                    (Ok(fate), None) => {
                        let fits = match (fate, stop) {
                            // 実行中に受けた終了要求は、どの理由よりも先に効く。
                            (ThreadFate::Exited(_), _) => true,
                            (ThreadFate::Ready, Stop::BudgetExhausted | Stop::Yielded | Stop::Interrupted) => true,
                            (ThreadFate::Servicing, Stop::Trap | Stop::Fault(_)) => true,
                            (ThreadFate::Ready | ThreadFate::Servicing, _) => false,
                        };
                        if !fits {
                            return Err(format!("RUN-1: 理由 {stop:?} で返したスレッドが {fate:?} になった"));
                        }
                        self.reached.insert(tag);
                        (None, stop)
                    }
                    (result, mismatch) => return Err(format!("RUN-1: 理由 {stop:?} の返却が {result:?}、見込みは {mismatch:?}")),
                };
                match permit.map(|permit| self.quiet("relinquish", |k| k.relinquish(permit, stop, consumed))) {
                    Some(Ok(ThreadFate::Servicing | ThreadFate::Exited(_))) | None => Outcome::Accepted,
                    Some(other) => return Err(format!("RUN-1: 拒否された後の正当な返却が {other:?}")),
                }
            }
            11 => {
                let Some(process) = r.prefer(&self.processes, self.alive()) else { return Ok(Outcome::Skipped) };
                let (mode, initial, max) = match r.below(4) {
                    0 => (SignalMode::Keep, 0, 1),
                    1 => (SignalMode::Keep, 1, 1),
                    2 => (SignalMode::Consume, 0, 1),
                    _ => (SignalMode::Consume, r.below(3), 3),
                };
                match self.loud("create_object", |k| k.create_object(process, SignalSpec::new(mode, max).starting_at(initial))) {
                    Ok(object) => {
                        fresh(&self.gone_objects, object)?;
                        self.objects.push(object);
                        if mode == SignalMode::Consume {
                            self.counted.insert(object, initial);
                        }
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            12 => {
                let Some((process, object)) = self.holder_and(r, &self.objects, self.exists()) else { return Ok(Outcome::Skipped) };
                done(self.loud("retain_object", |k| k.retain_object(process, object)))
            }
            13 => {
                let Some((process, object)) = self.holder_and(r, &self.objects, self.exists()) else { return Ok(Outcome::Skipped) };
                done(self.quiet("release_object", |k| k.release_object(process, object)))
            }
            14 | 15 => {
                let Some((process, object)) = self.holder_of(r, self.exists()) else { return Ok(Outcome::Skipped) };
                let op = if r.flag() { SignalOp::Add(r.below(3)) } else { SignalOp::Set(r.below(4)) };
                let signalled = self.quiet("signal", |k| k.signal(process, object, op));
                self.named(process, &[object], None, signalled.is_ok(), signalled.as_ref().err())?;
                match signalled {
                    Ok(previous) => {
                        if let Some(count) = self.counted.get_mut(&object) {
                            *count = match op {
                                SignalOp::Add(amount) => previous.saturating_add(amount),
                                SignalOp::Set(value) => value,
                            };
                        }
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            16..=18 => {
                let Some(thread) = r.prefer(&self.threads, self.in_phase(ThreadPhase::Servicing)) else { return Ok(Outcome::Skipped) };
                let holder = self.k.process_of(thread).ok();
                let mut targets = Vec::new();
                for _ in 0..r.below(4) {
                    let held = |object: &ObjectId| self.k.observe().signal_count(*object).is_ok() && holder.is_some_and(|process| self.k.object_holds(process, *object).is_ok_and(|held| held > 0));
                    targets.extend(r.prefer(&self.objects, held));
                }
                let mode = if r.flag() { WaitMode::All } else { WaitMode::Any };
                let now = self.k.now().nanos();
                let deadline = match r.below(4) {
                    0 => Deadline::Never,
                    1 => Deadline::At(Instant::from_nanos(now)),
                    _ => Deadline::At(Instant::from_nanos(now.saturating_add(r.below(5).saturating_mul(40)))),
                };
                let interruptible = if r.flag() { Interruptible::Yes } else { Interruptible::No };
                let waited = self.loud("wait", |k| k.wait(thread, &targets, mode, deadline, interruptible));
                if let Some(process) = holder {
                    // 重なった対象と、上限を超える数の対象は、保持より先に拒む。
                    let distinct = targets.iter().enumerate().all(|(at, target)| !targets.iter().take(at).any(|earlier| earlier == target));
                    if distinct && wide(targets.len())? <= u64::from(limits().wait_targets()) {
                        self.named(process, &targets, None, waited.is_ok(), waited.as_ref().err())?;
                    }
                }
                match waited {
                    Ok(WaitStart::Done(outcome)) => {
                        self.consumed(&Waiting { targets, mode, deadline }, outcome)?;
                        Outcome::Accepted
                    }
                    Ok(WaitStart::Blocked) => {
                        if self.blocked.contains_key(&thread) {
                            return Err(format!("WAIT-1: 待機中のスレッドがもう一つ待機を登録した: {thread:?}"));
                        }
                        self.blocked.insert(thread, Waiting { targets, mode, deadline });
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            19 => {
                let Some(thread) = r.prefer(&self.threads, self.in_phase(ThreadPhase::Blocked)) else { return Ok(Outcome::Skipped) };
                match self.quiet("interrupt_wait", |k| k.interrupt_wait(thread)) {
                    Ok(()) => {
                        self.blocked.remove(&thread).ok_or("WAIT-1: 登録の無い待機を中断した")?;
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            20 => {
                let Some((process, object)) = self.holder_of(r, self.exists()) else { return Ok(Outcome::Skipped) };
                let mine = self.timer_owner.values().filter(|owner| **owner == process).count();
                let after = (wide(mine)?.saturating_add(1), u64::from(self.share(process).timers));
                let total = (wide(self.timer_owner.len())?.saturating_add(1), u64::from(limits().timers()));
                let made = self.loud("create_timer", |k| k.create_timer(process, object));
                self.within_shared(made.map(|_| ()), Resource::Timers, after, total, "quota:timers")?;
                self.named(process, &[object], None, made.is_ok(), made.as_ref().err())?;
                match made {
                    Ok(timer) => {
                        self.timer_owner.insert(timer, process);
                        self.timers.push(timer);
                        self.counted.remove(&object);
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            21 => {
                let Some(timer) = r.pick(&self.timers) else { return Ok(Outcome::Skipped) };
                let at = Instant::from_nanos(self.k.now().nanos().saturating_add(r.below(4).saturating_mul(50)));
                let min = limits().min_period();
                let period = match r.below(3) {
                    0 => None,
                    1 => Some(min),
                    _ => Period::new(Duration::from_nanos(min.get().nanos().saturating_sub(1))),
                };
                done(self.loud("arm_timer", |k| k.arm_timer(timer, at, period)))
            }
            22 => {
                let Some(timer) = r.pick(&self.timers) else { return Ok(Outcome::Skipped) };
                done(self.quiet("disarm_timer", |k| k.disarm_timer(timer)).map(|_| ()))
            }
            23 => {
                let Some(timer) = r.pick(&self.timers) else { return Ok(Outcome::Skipped) };
                let dropped = self.quiet("drop_timer", |k| k.drop_timer(timer));
                if dropped.is_ok() {
                    self.timer_owner.remove(&timer);
                }
                done(dropped)
            }
            24..=26 => {
                let now = self.k.now().nanos();
                let to = match (r.flag(), self.k.next_deadline()) {
                    (true, Some(next)) => next.max(self.k.now()),
                    (true, None) | (false, _) => Instant::from_nanos(now.saturating_add(r.below(8).saturating_mul(35))),
                };
                // 一度の advance は目安の数で区切って返る。残っている間は同じ時刻で呼び直し、
                // 区切りごとに、時刻が戻らず、渡した時刻を越えず、仕事が進んでいることを確かめる。
                loop {
                    let before = self.k.now();
                    let mut keeper = self.keeper.take().ok_or("時刻を進める権利が戻っていない")?;
                    let advanced = self.quiet("advance", |k| keeper.advance(k, to));
                    self.keeper = Some(keeper);
                    let advanced = match advanced {
                        Ok(advanced) => advanced,
                        Err(error) => break done(Err(error)),
                    };
                    if advanced.reached() != self.k.now() || advanced.reached() < before || advanced.reached() > to {
                        return Err(format!("advance の到達時刻がおかしい: {advanced:?} (前 {before:?}、先 {to:?})"));
                    }
                    if !advanced.more() {
                        if advanced.reached() != to {
                            return Err(format!("残りが無いのに、渡した時刻に届いていない: {advanced:?}"));
                        }
                        break done(Ok(()));
                    }
                    if advanced.fired() == 0 {
                        return Err(format!("残りがあるのに、一つも処理していない: {advanced:?}"));
                    }
                }
            }
            27 | 28 => {
                let Some(process) = r.prefer(&self.processes, self.alive()) else { return Ok(Outcome::Skipped) };
                let mut links = IoLinks::NONE;
                let (target, notify) = match r.below(4) {
                    0 => (None, None),
                    1 => (r.prefer(&self.objects, self.exists()), None),
                    2 => (None, r.prefer(&self.objects, self.exists())),
                    _ => {
                        let both = r.prefer(&self.objects, self.exists());
                        (both, if r.flag() { both } else { r.prefer(&self.objects, self.exists()) })
                    }
                };
                if let Some(target) = target {
                    links = links.with_target(target);
                }
                if let Some(notify) = notify {
                    links = links.with_notify(notify);
                }
                let live = self.io_owner.iter().filter(|(io, owner)| **owner == process && self.k.io_phase(**io).is_ok()).count();
                let after = u64::try_from(live).map_err(|e| e.to_string())?.saturating_add(1);
                let made = self.loud("prepare_io", |k| k.prepare_io(process, links));
                self.within(made.map(|_| ()), Resource::ProcessIos, after, u64::from(self.share(process).ios), "quota:ios")?;
                let named: Vec<ObjectId> = target.into_iter().chain(notify).collect();
                self.named(process, &named, None, made.is_ok(), made.as_ref().err())?;
                match made {
                    Ok(io) => {
                        self.ios.push(io);
                        self.io_owner.insert(io, process);
                        if let Some(notify) = notify {
                            self.counted.remove(&notify);
                        }
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            29 | 30 => {
                let Some(io) = r.prefer(&self.ios, self.io_in(&[IoPhase::Prepared])) else { return Ok(Outcome::Skipped) };
                done(self.quiet("issue_io", |k| k.issue_io(io)))
            }
            31 => {
                let Some(io) = r.prefer(&self.ios, self.io_in(&[IoPhase::Issued, IoPhase::Prepared])) else { return Ok(Outcome::Skipped) };
                match self.quiet("cancel_io", |k| k.cancel_io(io)) {
                    Ok(CancelReply::Withdrawn) => {
                        if !self.settled.insert(io) {
                            return Err(format!("IO-1: 終端済みの I/O を取り下げた: {io:?}"));
                        }
                        Outcome::Accepted
                    }
                    Ok(CancelReply::Requested | CancelReply::AlreadyRequested) => Outcome::Accepted,
                    Err(error) => Outcome::Refused(error),
                }
            }
            32..=34 => {
                // ホストの応答。応答待ちのものを選ぶか、任意の I/O へ二度目・遅い通知を送る。
                let io = if r.flag() { r.pick(&self.in_flight) } else { r.pick(&self.ios) };
                let Some(io) = io else { return Ok(Outcome::Skipped) };
                let outcome = Sim::outcome(r.byte());
                let awaited = self.in_flight.contains(&io);
                let instance = if r.below(16) == 0 { InstanceId::new(2) } else { self.k.instance() };
                match self.quiet("complete", |k| k.complete(Completion::new(instance, CompletionKind::Io { io, outcome }))) {
                    Ok(_) => {
                        if !awaited || instance != self.k.instance() {
                            return Err(format!("IO-1: 応答を待っていない I/O の完了を受理した: {io:?}"));
                        }
                        if !self.settled.insert(io) {
                            return Err(format!("IO-1: 終端済みの I/O が再度終端した: {io:?}"));
                        }
                        self.in_flight.retain(|pending| *pending != io);
                        Outcome::Accepted
                    }
                    Err(error) => {
                        if awaited && instance == self.k.instance() {
                            return Err(format!("応答待ちの I/O の完了が拒否された: {io:?} {error:?}"));
                        }
                        Outcome::Refused(error)
                    }
                }
            }
            35 | 36 => {
                let Some(io) = r.prefer(&self.ios, self.io_in(&[IoPhase::Settled])) else { return Ok(Outcome::Skipped) };
                let before = self.k.io_outcome(io);
                match self.quiet("publish_io", |k| k.publish_io(io)) {
                    Ok(outcome) => {
                        if before != Ok(Some(outcome)) {
                            return Err(format!("IO-1: 公開した結果 {outcome:?} が確定した結果 {before:?} と違う"));
                        }
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            37 => {
                let Some(io) = r.prefer(&self.ios, self.io_in(&[IoPhase::Published, IoPhase::Settled])) else { return Ok(Outcome::Skipped) };
                let phase = self.k.io_phase(io);
                match self.quiet("release_io", |k| k.release_io(io)) {
                    Ok(()) => {
                        if matches!(phase, Ok(IoPhase::Issued | IoPhase::CancelRequested)) {
                            return Err(format!("応答待ちの I/O を回収した: {io:?}"));
                        }
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            38 => {
                let Some(process) = r.prefer(&self.processes, self.alive()) else { return Ok(Outcome::Skipped) };
                let len = r.below(4).saturating_add(1).saturating_mul(PAGE);
                let mine = self.backing_owner.values().filter(|(owner, _)| *owner == process).fold(0u64, |sum, (_, bytes)| sum.saturating_add(*bytes));
                let all = self.backing_owner.values().fold(0u64, |sum, (_, bytes)| sum.saturating_add(*bytes));
                let made = self.loud("create_backing", |k| k.create_backing(process, len));
                let after = (mine.saturating_add(len), self.share(process).backing_bytes);
                self.within_shared(made.map(|_| ()), Resource::BackingBytes, after, (all.saturating_add(len), limits().backing_bytes()), "quota:backing-bytes")?;
                match made {
                    Ok(backing) => {
                        fresh(&self.gone_backings, backing)?;
                        self.backing_owner.insert(backing, (process, len));
                        let placed = self.fast.backing_created(backing, len)?;
                        self.reached.insert(if placed { "fast:placed" } else { "fast:not-placed" });
                        self.backings.push(backing);
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            39 => {
                let Some((process, backing)) = self.holder_and(r, &self.backings, self.backed()) else { return Ok(Outcome::Skipped) };
                done(self.loud("retain_backing", |k| k.retain_backing(process, backing)))
            }
            40 => {
                let Some((process, backing)) = self.holder_and(r, &self.backings, self.backed()) else { return Ok(Outcome::Skipped) };
                done(self.quiet("release_backing", |k| k.release_backing(process, backing)))
            }
            44 => {
                // ゲストのアドレスでの読み書き。ページの境界をまたぎやすい位置を選ぶ。
                let Some(process) = r.prefer(&self.processes, self.alive()) else { return Ok(Outcome::Skipped) };
                // 4 回に 3 回は、実体のあるページを狙う (でたらめな位置は、ほとんどがマッピングの無い所になる)。
                let raw = r.below(PAGES);
                let aimed = if raw.is_multiple_of(4) { None } else { self.spaces.get(&process).and_then(|model| model.nth_backed(raw)) };
                let start = aimed.unwrap_or(raw).saturating_add(1).saturating_mul(PAGE).saturating_sub(r.below(4));
                let len = r.below(7);
                let size = usize::try_from(len).map_err(|e| e.to_string())?;
                let writing = r.flag();
                let data: Vec<u8> = (0..size).map(|_| r.byte() | 1).collect();
                let mut read = vec![0u8; size];
                let expected = self.reach(process, start, len, if writing { Touch::Write } else { Touch::Read });
                let before = self.store.clone();
                // 書き込みは監視つきの経路を通す。8 回に 1 回は、backend が途中のバイトで失敗する。
                let breaks = if writing { Some(r.byte()).filter(|byte| byte & 7 == 7).map(|byte| u64::from(byte >> 3) % len.max(1)) } else { None };
                let breaks = breaks.filter(|_| len != 0);
                let mut dropped = Dropped::default();
                let result = if writing {
                    let mut flaky = Flaky { store: &mut self.store, left: breaks };
                    guest_write_watched(&self.k, &mut flaky, &mut dropped, process, GuestAddr::new(start), &data)
                } else {
                    guest_read(&self.k, &self.store, process, GuestAddr::new(start), &mut read)
                };
                // 捨てさせるコードは、書いた実体を実行できる権限で見せている場所の全てで、それ以外は無い。
                // 書き込み先とは別の範囲や別のプロセス (別名) も入る。途中で失敗しても、範囲の全体について捨てさせる。
                let code = match &expected {
                    Ok(places) if writing => self.shown_as_code(places),
                    Ok(_) | Err(_) => BTreeSet::new(),
                };
                if dropped.bytes != code || dropped.forgotten != 0 {
                    return Err(format!("{start:#x} へ {len} バイト書いて捨てさせたコードが {:?}、モデルでは {code:?}", dropped.bytes));
                }
                if writing && expected.is_ok() {
                    let alias = code.iter().any(|(shown_in, addr)| *shown_in != process || *addr < start || *addr >= start.saturating_add(len));
                    self.reached.insert(match (code.is_empty(), alias, breaks.is_some()) {
                        (true, _, _) => "code:kept",
                        (false, _, true) => "code:dropped-after-failure",
                        (false, true, false) => "code:dropped-alias",
                        (false, false, false) => "code:dropped",
                    });
                }
                match (result, expected) {
                    (Err(AccessError::Host(error)), Ok(places)) if breaks.is_some() && error == Flaky::BROKE => {
                        // 失敗する前に書いたバイトだけが変わっている。
                        let wrote = usize::try_from(breaks.unwrap_or(0)).map_err(|e| e.to_string())?;
                        for (at, (backing, offset)) in places.iter().enumerate().take(wrote) {
                            self.content.set(*backing, *offset, data.get(at).copied().ok_or("書くバイト")?);
                        }
                        if self.store != self.content {
                            return Err(format!("MEM-2: {start:#x} への途中で失敗した書き込みの後、実体の内容がモデルと違う"));
                        }
                        self.reached.insert("mem:write-broke");
                        Outcome::Accepted
                    }
                    (Ok(()), Ok(places)) if breaks.is_none() => {
                        for (at, (backing, offset)) in places.iter().enumerate() {
                            if writing {
                                self.content.set(*backing, *offset, data.get(at).copied().ok_or("書くバイト")?);
                            } else if read.get(at).copied() != Some(self.content.byte(*backing, *offset)) {
                                return Err(format!("MEM-2: {start:#x} から読んだ {read:?} の {at} 番目が、モデルの内容と違う"));
                            }
                        }
                        if self.store != self.content {
                            return Err(format!("MEM-2: {start:#x} への書き込みの後、実体の内容がモデルと違う"));
                        }
                        self.fast_pass(process, start, len, writing, &data)?;
                        self.fast_upkeep(process, start, len)?;
                        let across = len != 0 && start / PAGE != start.saturating_add(len).saturating_sub(1) / PAGE;
                        self.reached.insert(match (writing, across) {
                            (true, _) => "mem:written",
                            (false, false) => "mem:read",
                            (false, true) => "mem:read-across",
                        });
                        Outcome::Accepted
                    }
                    (Err(AccessError::Fault(fault)), Err((addr, kind))) if fault.addr() == GuestAddr::new(addr) && fault.kind() == kind => {
                        if self.store != before {
                            return Err(format!("MEM-2: 失敗した {start:#x} へのアクセスが内容を変えた"));
                        }
                        self.reached.insert(if addr == start { "mem:fault" } else { "mem:fault-inside" });
                        self.fast_pass(process, start, len, writing, &data)?;
                        Outcome::Accepted
                    }
                    (Err(AccessError::Kernel(error)), _) => Outcome::Refused(error),
                    (result, expected) => return Err(format!("MEM-2: {start:#x} から {len} バイトのアクセスが {result:?}、モデルは {expected:?}")),
                }
            }
            41..=43 => {
                let source = if r.below(3) == 0 { None } else { r.prefer(&self.backings, self.backed()).map(|b| (b, r.below(3).saturating_mul(PAGE))) };
                // 実体を名指すときは、それを保持するプロセスを選ぶことが多い (保持しないプロセスも選ぶ。拒否の道を通すため)。
                let held = |process: &ProcessId| source.is_none_or(|(backing, _)| self.k.backing_holds(*process, backing).is_ok_and(|held| held > 0));
                let Some(process) = r.prefer(&self.processes, |process| self.alive()(process) && held(process)) else { return Ok(Outcome::Skipped) };
                let (first, count) = (r.below(PAGES), r.below(4).saturating_add(1));
                let byte = r.byte();
                // 権限の byte の 4 ビット目が立っていれば、すぐ前のページの続き (同じ実体の続きの位置、同じ権限) を
                // 別の項目として置く。対応づけは隣と結合しないので、分かれたまま続いている組ができる。権限の変更が
                // 範囲の外の組をまとめないことの確かめ (check_untouched_beyond) は、この組があって初めて効く。
                let previous = first.checked_sub(1).and_then(|before| self.spaces.get(&process).and_then(|space| space.page(before)));
                let (source, perm) = match previous {
                    Some(Page::Backed { backing, offset, prot }) if byte & 8 != 0 => (Some((backing, offset.saturating_add(PAGE))), prot),
                    Some(Page::Backed { .. } | Page::Reserved) | None => (source, Perm::from_bits(byte & 7 | rare_marks(byte >> 4))),
                };
                let prot = prot_of(perm);
                let map_source = match source {
                    None => MapSource::Reserved,
                    Some((backing, offset)) => MapSource::Backing { backing, offset: BackingOffset::new(offset) },
                };
                let range = pages(first, count).ok_or("範囲")?;
                let overlap = self.spaces.get(&process).is_some_and(|space| space.any(first, count));
                let count_before = self.k.mapping_count(process).ok();
                let result = map_observed(&mut self.k, &mut Both::new(&mut self.shadow, &mut self.fast), process, range, map_source, prot);
                self.named(process, &[], source.map(|(backing, _)| backing), result.is_ok(), result.as_ref().err())?;
                self.mappings_within(process, count_before, result.map(|_| ()), |k| k.map(process, range, map_source, prot).map(|_| ()))?;
                if source.is_some() {
                    let used = self.spaces.get(&process).map_or(0, Pages::backed_pages);
                    let after = used.saturating_add(count).saturating_mul(PAGE);
                    self.within(result.map(|_| ()), Resource::MappedBytes, after, self.share(process).mapped, "quota:mapped")?;
                }
                match result {
                    Ok(_) if overlap => return Err(format!("MEM-2: 重なる範囲へのマッピングを受理した: {range:?}")),
                    Err(Error::Refused(Refusal::Overlap)) if !overlap => {
                        return Err(format!("モデルでは空いている範囲を重なりとして拒否した: {range:?}"));
                    }
                    Ok(_) => {
                        let space = self.spaces.get_mut(&process).ok_or("モデルに無いプロセスへのマッピングを受理した")?;
                        space.map(first, count, source, if source.is_some() { perm } else { Perm::NONE }, PAGE);
                        self.space_changed(process, false)?;
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            45..=47 => {
                let Some(process) = r.prefer(&self.processes, self.alive()) else { return Ok(Outcome::Skipped) };
                let (first, count) = (r.below(PAGES), r.below(6).saturating_add(1));
                let range = pages(first, count).ok_or("範囲")?;
                let count_before = self.k.mapping_count(process).ok();
                let result = unmap_observed(&mut self.k, &mut Both::new(&mut self.shadow, &mut self.fast), process, range);
                self.mappings_within(process, count_before, result.map(|_| ()), |k| k.unmap(process, range).map(|_| ()))?;
                match result {
                    Ok(bytes) => {
                        let space = self.spaces.get_mut(&process).ok_or("モデルに無いプロセスの unmap を受理した")?;
                        let (removed, backed) = space.unmap(first, count);
                        if bytes != removed.saturating_mul(PAGE) {
                            return Err(format!("外したバイト数 {bytes}、モデルは {removed} ページ"));
                        }
                        self.space_changed(process, backed)?;
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            code @ 48..=50 => {
                let Some((process, first, count)) = self.process_and_pages(r) else { return Ok(Outcome::Skipped) };
                let byte = r.byte();
                // 三つに一つの番号の、さらに四つに一つを書き込み時の複製の差し替えにする (権限の変更の頻度を保つ)。
                if code == 50 && byte >> 6 == 3 {
                    // 差し替え先は、たいていそのプロセスが保持する実体 (保持しない実体も選ぶ。拒否の道を通すため)。
                    let held = |backing: &BackingId| self.k.backing_holds(process, *backing).is_ok_and(|held| held > 0);
                    let Some(backing) = r.prefer(&self.backings, |backing| self.backed()(backing) && held(backing)) else { return Ok(Outcome::Skipped) };
                    let offset = r.below(3).saturating_mul(PAGE);
                    // たいていは、書き込み時の複製の頁を一つ選ぶ (印はまれにしか付けないので、でたらめな範囲は
                    // ほとんど書き込み時の複製でない)。
                    let copy = self.spaces.get(&process).and_then(|model| (0..PAGES).find(|page| matches!(model.page(*page), Some(Page::Backed { prot, .. }) if prot.copy)));
                    let (first, count) = match copy {
                        Some(page) if byte & 32 != 0 => (page, 1),
                        Some(_) | None => (first, count),
                    };
                    self.privatize_step(process, first, count, backing, offset)?
                } else {
                    let perm = Perm::from_bits(byte & 7 | rare_marks(byte >> 3));
                    self.protect_step(process, first, count, perm)?
                }
            }
            51 => {
                // 状態を書き出し、別の実行インスタンスとして読み込んで、以後はそちらを動かす。
                if r.below(4) != 0 {
                    return Ok(Outcome::Skipped);
                }
                let snapshot = self.k.snapshot().map_err(|error| format!("写しを取れない: {error:?}"))?;
                if self.k != snapshot {
                    return Err("写しが元の状態と違う".to_owned());
                }
                if snapshot.restore(self.k.instance()).err() != Some(Error::Refused(Refusal::SameInstance)) {
                    return Err("同じ実行インスタンスとして復元できた".to_owned());
                }
                let saved = match self.k.save() {
                    Ok(saved) if self.held.is_empty() => saved,
                    Err(Error::Refused(Refusal::PermitsLent)) if !self.held.is_empty() => return Ok(Outcome::Skipped),
                    other => return Err(format!("書き出しの受理が状況と合わない: {other:?}")),
                };
                let next = InstanceId::new(self.restores.saturating_add(100));
                if Kernel::load(saved.as_bytes(), self.k.instance()).err() != Some(LoadError::Kernel(Error::Refused(Refusal::SameInstance))) {
                    return Err("保存した側と同じ実行インスタンスとして読み込めた".to_owned());
                }
                let (loaded, keeper) = Kernel::load(saved.as_bytes(), next).map_err(|error| format!("読み込めない: {error:?}"))?;
                // 応答待ちの I/O が無ければ、読み込んだ状態は写しからの復元と欄ごとに一致する。
                match snapshot.restore(next) {
                    Ok((restored, _)) if self.in_flight.is_empty() => {
                        if loaded != restored {
                            return Err("読み込んだ状態が、写しから復元した状態と違う".to_owned());
                        }
                    }
                    Err(Error::Refused(Refusal::IoInFlight)) if !self.in_flight.is_empty() => {}
                    other => return Err(format!("復元の受理が状況と合わない: {:?}", other.err())),
                }
                // 開始の要求がまだ積まれているものは、読み込んだ側が取り出したときに届く。
                let queued: BTreeSet<IoId> = (0..self.k.pending_effects())
                    .filter_map(|at| match self.k.peek_effect(at) {
                        Some(Effect::IoSubmit { io }) => Some(io),
                        _ => None,
                    })
                    .collect();
                let taken: BTreeSet<IoId> = self.in_flight.iter().copied().filter(|io| !queued.contains(io)).collect();
                if loaded.unanswered_ios().collect::<BTreeSet<_>>() != taken {
                    return Err("応答待ちの I/O が、ホストが取り出したまま終えていないものと違う".to_owned());
                }
                self.reached.insert(if taken.is_empty() { "load:quiet" } else { "load:in_flight" });
                if keeper.instance() != next || loaded.instance() != next || loaded.census() != self.k.census() {
                    return Err("読み込んだ状態が保存した状態と違う".to_owned());
                }
                self.k = loaded;
                self.keeper = Some(keeper);
                self.fast.restored();
                self.restores = self.restores.saturating_add(1);
                Outcome::Accepted
            }
            52 => {
                let Some(process) = r.prefer(&self.processes, self.alive()) else { return Ok(Outcome::Skipped) };
                let narrow = |value: u64| u32::try_from(value).map_err(|error| error.to_string());
                let size = |value: u64| usize::try_from(value).map_err(|error| error.to_string());
                // 数や容量が 0 の形は拒否される。
                let (spec, shape) = if r.flag() {
                    let bytes = r.below(7);
                    (ChannelSpec::stream(narrow(bytes)?), (bytes != 0).then_some(Shape::Stream(size(bytes)?)))
                } else {
                    let (count, max_len) = (r.below(4), r.below(5));
                    let shape = Shape::Messages(size(count)?, size(max_len)?);
                    (ChannelSpec::messages(narrow(count)?).each_up_to(narrow(max_len)?), (count != 0).then_some(shape))
                };
                let capacity = match shape {
                    Some(Shape::Stream(bytes)) => wide(bytes)?,
                    // メッセージの列は、中身に加えて一通ごとの記録を数える (レビュー 538391c §S1)。
                    Some(Shape::Messages(count, max_len)) => wide(count)?.saturating_mul(wide(max_len)?.saturating_add(ChannelSpec::FRAME_BYTES)),
                    None => 0,
                };
                let mine = self.channel_owner.values().filter(|(owner, _)| *owner == process).fold(0u64, |sum, (_, bytes)| sum.saturating_add(*bytes));
                let all = self.channel_owner.values().fold(0u64, |sum, (_, bytes)| sum.saturating_add(*bytes));
                let made = self.loud("create_channel", |k| k.create_channel(process, spec));
                let after = (mine.saturating_add(capacity), self.share(process).channel_bytes);
                self.within_shared(made.map(|_| ()), Resource::ChannelBytes, after, (all.saturating_add(capacity), limits().channel_bytes()), "quota:channel-bytes")?;
                match (made, shape) {
                    (Ok(created), Some(shape)) => {
                        self.channel_owner.insert(created.channel(), (process, capacity));
                        fresh(&self.gone_objects, created.readable())?;
                        fresh(&self.gone_objects, created.writable())?;
                        self.channels.push(created.channel());
                        self.objects.push(created.readable());
                        self.objects.push(created.writable());
                        if self.pipes.contains_key(&created.channel()) {
                            return Err(format!("ID-1: 生きている通信路の ID をもう一度発行した: {created:?}"));
                        }
                        let pipe = Pipe::new(shape, process);
                        self.pipes.insert(created.channel(), (pipe, created.readable(), created.writable()));
                        Outcome::Accepted
                    }
                    (Ok(created), None) => return Err(format!("IPC-1: 容量の無い通信路を作れた: {created:?}")),
                    (Err(Error::Refused(Refusal::BadChannelSpec)), Some(shape)) => {
                        return Err(format!("モデルでは作れる形 {shape:?} を拒否した"));
                    }
                    (Err(error), Some(_) | None) => Outcome::Refused(error),
                }
            }
            53 => {
                let Some(channel) = r.prefer(&self.channels, |channel| self.pipes.contains_key(channel)) else { return Ok(Outcome::Skipped) };
                let Some(process) = r.prefer(&self.processes, self.alive()) else { return Ok(Outcome::Skipped) };
                let sending = r.flag();
                let end = if sending { End::Send } else { End::Receive };
                let open = self.pipes.get(&channel).is_some_and(|(pipe, ..)| pipe.open(sending));
                match self.loud("retain_channel", |k| k.retain_channel(process, channel, end)) {
                    Ok(()) if !open => return Err(format!("IPC-1: 保持の無い端 {end:?} を増やせた: {channel:?}")),
                    Ok(()) => {
                        let (pipe, ..) = self.pipes.get_mut(&channel).ok_or("モデルに無い通信路の保持を受理した")?;
                        pipe.retain(process, sending);
                        Outcome::Accepted
                    }
                    Err(Error::Refused(Refusal::EndClosed)) if open => {
                        return Err(format!("モデルでは保持のある端 {end:?} を、閉じたとして拒否した: {channel:?}"));
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            54 => {
                let Some(channel) = r.prefer(&self.channels, |channel| self.pipes.contains_key(channel)) else { return Ok(Outcome::Skipped) };
                let sending = r.flag();
                let end = if sending { End::Send } else { End::Receive };
                let holder = |process: &ProcessId| self.pipes.get(&channel).is_some_and(|(pipe, ..)| pipe.holds(*process, sending));
                let Some(process) = r.prefer(&self.processes, holder) else { return Ok(Outcome::Skipped) };
                let held = holder(&process);
                match self.quiet("release_channel", |k| k.release_channel(process, channel, end)) {
                    Ok(()) if !held => return Err(format!("IPC-1: 保持していない端 {end:?} を手放せた: {process:?} {channel:?}")),
                    Ok(()) => {
                        let (pipe, ..) = self.pipes.get_mut(&channel).ok_or("モデルに無い通信路の解放を受理した")?;
                        if pipe.release(process, sending).iter().any(|(parcel, _)| matches!(parcel, Parcel::Object(_) | Parcel::Backing(_))) {
                            self.reached.insert("dropped-parcel");
                        }
                        Outcome::Accepted
                    }
                    Err(error) if held => return Err(format!("保持している端 {end:?} の解放が拒否された: {error:?}")),
                    Err(error) => Outcome::Refused(error),
                }
            }
            55..=57 => {
                let Some(channel) = r.prefer(&self.channels, |channel| self.pipes.contains_key(channel)) else { return Ok(Outcome::Skipped) };
                let holder = |process: &ProcessId| self.pipes.get(&channel).is_some_and(|(pipe, ..)| pipe.holds(*process, true));
                let Some(process) = r.prefer(&self.processes, holder) else { return Ok(Outcome::Skipped) };
                let data: Vec<u8> = (0..r.below(6)).map(|_| r.byte()).collect();
                // 送り手が保持している資源を選ぶことが多い (保持の上限に運ばれている資源が数えられる所へ届かせる。
                // レビュー 538391c §T2)。保持していない資源も選ぶ (NotHeld の道)。
                let held_object = |object: &ObjectId| self.k.object_holds(process, *object).is_ok_and(|held| held > 0);
                let held_backing = |backing: &BackingId| self.k.backing_holds(process, *backing).is_ok_and(|held| held > 0);
                let parcel = match r.below(6) {
                    0 => r.prefer(&self.objects, self.exists()).map(Parcel::Object),
                    1 => r.prefer(&self.backings, self.backed()).map(Parcel::Backing),
                    2 => r.prefer(&self.objects, held_object).map(Parcel::Object),
                    3 => r.prefer(&self.backings, held_backing).map(Parcel::Backing),
                    _ => None,
                };
                // モデルが受け付ける形の送信なら、その結果。長すぎる、流れに資源を載せる、端を持たない送信は拒否。
                let expected = self.pipes.get(&channel).filter(|(pipe, ..)| pipe.holds(process, true)).and_then(|(pipe, ..)| {
                    if parcel.is_some() && !pipe.carries() {
                        return None;
                    }
                    match pipe.clone().put(&data, parcel.map(|parcel| (parcel, process))) {
                        Put::TooLong => None,
                        put @ (Put::Accepted(_) | Put::Full | Put::NoReceiver) => Some(put),
                    }
                });
                let admit = match parcel {
                    Some(parcel) => Some(self.departure(process, parcel)?),
                    None => None,
                };
                match (self.quiet("send", |k| k.send(process, channel, &data, parcel)), expected) {
                    (Ok(sent), Some(_)) if matches!(admit, Some(Admit::Quota | Admit::NotHeld)) => {
                        return Err(format!("受理条件 {admit:?} で拒むはずの、資源 {parcel:?} を運ぶ送信の結果が {sent:?}"));
                    }
                    (Ok(sent), Some(put)) => {
                        let got = match sent {
                            Sent::Accepted(bytes) => Put::Accepted(usize::try_from(bytes).map_err(|error| error.to_string())?),
                            Sent::Full => Put::Full,
                            Sent::NoReceiver => Put::NoReceiver,
                        };
                        if got != put {
                            return Err(format!("IPC-1: 送信の結果が {got:?}、モデルは {put:?}"));
                        }
                        if admit == Some(Admit::Accept { over: true }) {
                            self.reached.insert("quota:holdings-kept-send");
                        }
                        let (pipe, ..) = self.pipes.get_mut(&channel).ok_or("モデルに無い通信路への送信を受理した")?;
                        pipe.put(&data, parcel.map(|parcel| (parcel, process)));
                        self.reached.insert(match (put, parcel) {
                            (Put::Accepted(taken), None) if taken < data.len() => "sent-part",
                            (Put::Accepted(_), None) => "sent",
                            (Put::Accepted(_), Some(Parcel::Object(_))) => "sent-object",
                            (Put::Accepted(_), Some(Parcel::Backing(_))) => "sent-backing",
                            (Put::Full, _) => "full",
                            (Put::NoReceiver, _) => "no-receiver",
                            (Put::TooLong, _) => "too-long",
                        });
                        Outcome::Accepted
                    }
                    (Ok(sent), None) => return Err(format!("IPC-1: モデルでは拒否される送信の結果が {sent:?}")),
                    // 資源を載せた送信は、モデルの受理条件 (保持と、操作の全体での保持の和) で決まる。
                    (Err(error), Some(put)) if matches!(admit, None | Some(Admit::Accept { .. })) => {
                        return Err(format!("モデルでは {put:?} になる送信 (受理条件 {admit:?}) を拒否した: {error:?}"));
                    }
                    (Err(error), Some(_)) if admit == Some(Admit::Quota) && error != Error::Exhausted(Resource::Holdings) => {
                        return Err(format!("保持の和が縛りを超える送信を {error:?} で拒否した"));
                    }
                    (Err(error), Some(_) | None) => {
                        if matches!(error, Error::Refused(Refusal::MessageTooLong)) {
                            self.reached.insert("too-long");
                        }
                        Outcome::Refused(error)
                    }
                }
            }
            58..=60 => {
                let Some(channel) = r.prefer(&self.channels, |channel| self.pipes.contains_key(channel)) else { return Ok(Outcome::Skipped) };
                let holder = |process: &ProcessId| self.pipes.get(&channel).is_some_and(|(pipe, ..)| pipe.holds(*process, false));
                let Some(process) = r.prefer(&self.processes, holder) else { return Ok(Outcome::Skipped) };
                const UNTOUCHED: u8 = 0xee;
                let room = usize::try_from(r.below(7)).map_err(|error| error.to_string())?;
                let mut buffer = vec![UNTOUCHED; room];
                let expected = self.pipes.get(&channel).filter(|(pipe, ..)| pipe.holds(process, false)).map(|(pipe, ..)| pipe.peek(room));
                let admit = match &expected {
                    Some(Got::Data(_, Some((parcel, sender)))) => Some(self.arrival(process, *parcel, *sender)?),
                    Some(Got::Data(_, None) | Got::Empty | Got::Ended | Got::TooSmall) | None => None,
                };
                match (self.loud("receive", |k| k.receive(process, channel, &mut buffer)), expected) {
                    (Ok(received), Some(Got::Data(..))) if matches!(admit, Some(Admit::Quota | Admit::Exiting)) => {
                        return Err(format!("受理条件 {admit:?} で拒むはずの、資源を運ぶ受信の結果が {received:?}"));
                    }
                    (Ok(Received::Data { bytes, parcel }), Some(Got::Data(want, carried))) => {
                        let len = usize::try_from(bytes).map_err(|error| error.to_string())?;
                        let (filled, rest) = buffer.split_at_checked(len).ok_or("IPC-1: 受け取ったバイト数がバッファより長い")?;
                        if filled != want.as_slice() || parcel != carried.map(|(parcel, _)| parcel) {
                            return Err(format!("IPC-1: 受け取ったもの {filled:?} {parcel:?}、モデルは {want:?} {carried:?}"));
                        }
                        if rest.iter().any(|byte| *byte != UNTOUCHED) {
                            return Err("IPC-1: 受け取ったバイト数より後ろのバッファを書き換えた".to_owned());
                        }
                        if admit == Some(Admit::Accept { over: true }) {
                            self.reached.insert(if carried.is_some_and(|(_, sender)| sender == process) { "quota:holdings-kept-receive" } else { "quota:holdings-kept-held" });
                        }
                        let (pipe, ..) = self.pipes.get_mut(&channel).ok_or("モデルに無い通信路からの受信を受理した")?;
                        pipe.take(len);
                        self.reached.insert(match parcel {
                            None => "received",
                            Some(Parcel::Object(_)) => "received-object",
                            Some(Parcel::Backing(_)) => "received-backing",
                        });
                        Outcome::Accepted
                    }
                    (Ok(Received::Empty), Some(Got::Empty)) => {
                        self.reached.insert("empty");
                        Outcome::Accepted
                    }
                    (Ok(Received::Ended), Some(Got::Ended)) => {
                        self.reached.insert("ended");
                        Outcome::Accepted
                    }
                    (Ok(received), expected) => return Err(format!("IPC-1: 受信の結果が {received:?}、モデルは {expected:?}")),
                    (Err(Error::Refused(Refusal::BufferTooSmall)), Some(Got::TooSmall)) => {
                        self.reached.insert("too-small");
                        Outcome::Refused(Error::Refused(Refusal::BufferTooSmall))
                    }
                    // 資源を運ぶメッセージは、モデルの受理条件 (受け手が生きていて、操作の全体での保持の和) で決まる。
                    (Err(error), Some(Got::Data(_, Some(_)))) if matches!(admit, Some(Admit::Accept { .. })) => {
                        return Err(format!("受理条件 {admit:?} を満たす、資源を運ぶ受信を拒否した: {error:?}"));
                    }
                    (Err(error), Some(Got::Data(_, Some(_)))) if admit == Some(Admit::Quota) && error != Error::Exhausted(Resource::Holdings) => {
                        return Err(format!("保持の和が縛りを超える受信を {error:?} で拒否した"));
                    }
                    (Err(error), Some(Got::Data(_, Some(_))) | None) => {
                        if admit == Some(Admit::Quota) {
                            self.reached.insert("quota:holdings");
                        }
                        if buffer.iter().any(|byte| *byte != UNTOUCHED) {
                            return Err("IPC-1: 拒否した受信がバッファを書き換えた".to_owned());
                        }
                        Outcome::Refused(error)
                    }
                    (Err(error), Some(expected)) => return Err(format!("モデルでは {expected:?} になる受信を拒否した: {error:?}")),
                }
            }
            61 if r.below(4) == 0 => {
                let Some(process) = r.prefer(&self.processes, self.alive()) else { return Ok(Outcome::Skipped) };
                let few = |pick: u64| match pick {
                    0 => 1,
                    1 => 2,
                    _ => u32::MAX,
                };
                let (threads, ios) = (few(r.below(3)), few(r.below(3)));
                let mapped = match r.below(3) {
                    0 => 2 * PAGE,
                    1 => 4 * PAGE,
                    _ => u64::MAX,
                };
                // マッピングの数は、今の数の前後か、それより下に設定することが多い (下げた後の分割・結合・属性の変更を通す)。
                let used = self.k.mapping_count(process).ok().and_then(|count| u32::try_from(count).ok()).unwrap_or(0);
                let mappings = match r.below(5) {
                    0 => used.saturating_sub(1).max(1),
                    1 => used.max(1),
                    2 => 1,
                    3 => used.saturating_add(1),
                    _ => u32::MAX,
                };
                let timers = few(r.below(3));
                let backing_bytes = match r.below(3) {
                    0 => 2 * PAGE,
                    1 => 4 * PAGE,
                    _ => u64::MAX,
                };
                let channel_bytes = match r.below(3) {
                    0 => 4,
                    1 => 40,
                    _ => u64::MAX,
                };
                // 保持の種類数は、今の使用量の前後か、それより下に設定することが多い (下げた後で、和を増やさない
                // 送り出しと自分が送ったものの受け取りを通す。レビュー 3d324ba §1)。
                let held = self.bounded()?.get(&(process, "holdings:objects")).map_or(0, |(used, _)| u32::try_from(*used).unwrap_or(u32::MAX));
                let holdings = match r.below(4) {
                    0 => held.saturating_sub(1),
                    1 => held,
                    2 => 1,
                    _ => u32::MAX,
                };
                let quota = Quota::UNLIMITED
                    .with_holdings(holdings)
                    .with_threads(threads)
                    .with_ios(ios)
                    .with_mapped_bytes(mapped)
                    .with_mappings(mappings)
                    .with_timers(timers)
                    .with_backing_bytes(backing_bytes)
                    .with_channel_bytes(channel_bytes);
                match self.quiet("set_quota", |k| k.set_quota(process, quota)) {
                    Ok(previous) => {
                        let had = Share {
                            threads: previous.threads(),
                            ios: previous.ios(),
                            mapped: previous.mapped_bytes(),
                            mappings: previous.mappings(),
                            timers: previous.timers(),
                            backing_bytes: previous.backing_bytes(),
                            channel_bytes: previous.channel_bytes(),
                            holdings: previous.holdings(),
                        };
                        if had != self.share(process) {
                            return Err(format!("変える前の割り当てが {previous:?}、自分で設定した値は {:?}", self.share(process)));
                        }
                        self.quotas.insert(process, Share { threads, ios, mapped, mappings, timers, backing_bytes, channel_bytes, holdings });
                        // 下げた割り当ての下で、あるマッピング全体の権限を変える。数を増やさない (結合で減りうる)
                        // ので、割り当てを理由に拒んではならない (レビュー cfdfa0a §1.3)。
                        if let Some((first, count)) = self.whole_backed_mapping(process, r.below(PAGES)) {
                            let byte = r.byte();
                            let perm = Perm::from_bits(byte & 7 | rare_marks(byte >> 3));
                            if let Outcome::Refused(Error::Exhausted(Resource::Mappings)) = self.protect_step(process, first, count, perm)? {
                                return Err(format!("数を増やさない、ページ {first} からの {count} ページ全体の権限の変更を割り当て {mappings} で拒否した"));
                            }
                            self.reached.insert("quota:whole-protect");
                        }
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            61 => {
                let Some(thread) = r.prefer(&self.threads, |thread| self.k.thread_phase(*thread).is_ok()) else { return Ok(Outcome::Skipped) };
                let level = match r.below(3) {
                    0 => 100,
                    1 => Priority::DEFAULT.get(),
                    _ => 200,
                };
                match self.quiet("set_priority", |k| k.set_priority(thread, Priority::new(level))) {
                    Ok(previous) => {
                        if previous.get() != self.rank(thread) {
                            return Err(format!("変える前の優先度が {previous:?}、自分で設定した値は {}", self.rank(thread)));
                        }
                        self.ranks.insert(thread, level);
                        Outcome::Accepted
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            62 => {
                // 順序をホストが決める貸し方。優先度と待ち順に関係なく、名指ししたスレッドへ貸す。
                let worker = WorkerId::new(u32::try_from(r.below(u64::from(WORKERS))).map_err(|e| e.to_string())?);
                let Some(thread) = r.prefer(&self.threads, |thread| self.since.contains_key(thread)) else { return Ok(Outcome::Skipped) };
                let lendable = self.since.contains_key(&thread) && self.open(thread);
                match self.quiet("grant_thread", |k| k.grant_thread(worker, thread)) {
                    Ok(permit) if permit.thread() != thread => return Err(format!("名指しした {thread:?} と違うスレッドへ貸した: {permit:?}")),
                    Ok(permit) => {
                        self.lent(permit, true)?;
                        self.reached.insert("run:named");
                        Outcome::Accepted
                    }
                    Err(Error::Refused(Refusal::NotReady | Refusal::Barrier)) if lendable => {
                        return Err(format!("RUN-2: 貸せるスレッド {thread:?} の名指しを拒否した"));
                    }
                    Err(error) => Outcome::Refused(error),
                }
            }
            63 => {
                let Some(thread) = r.prefer(&self.threads, self.in_phase(ThreadPhase::Running)) else { return Ok(Outcome::Skipped) };
                let running = self.k.thread_phase(thread) == Ok(ThreadPhase::Running);
                match self.quiet("preempt_thread", |k| k.preempt_thread(thread)) {
                    Ok(()) if !running => return Err(format!("実行中でない {thread:?} へ中断を要求できた")),
                    Ok(()) => {
                        self.reached.insert("run:preempted");
                        Outcome::Accepted
                    }
                    Err(error) if running => return Err(format!("実行中の {thread:?} への中断の要求が拒否された: {error:?}")),
                    Err(error) => Outcome::Refused(error),
                }
            }
            _ => Outcome::Skipped,
        })
    }

    fn step(&mut self, r: &mut Reader<'_>) -> Result<(), String> {
        let code = r.byte();
        let before = self.k.snapshot().map_err(|error| format!("写しを取れない: {error:?}"))?;
        let bounded = self.bounded()?;
        let seen = self.pending();
        match self.op(code & 0x3f, r)? {
            Outcome::Accepted => self.accepted = self.accepted.saturating_add(1),
            Outcome::Skipped => {}
            Outcome::Refused(Error::Broken(invariant)) => {
                return Err(format!("{}: 内部の不変条件違反を報告した", invariant.code()));
            }
            Outcome::Refused(error) => {
                self.refused = self.refused.saturating_add(1);
                if self.k != before {
                    return Err(format!("失敗した操作 ({error:?}) が状態を変えた"));
                }
            }
        }
        self.k.audit().map_err(|violation| format!("{}: {}", violation.invariant().code(), violation.detail()))?;
        self.observe(&seen)?;
        self.check_interrupts()?;
        self.check_pipes()?;
        self.check_waits()?;
        self.fast.catch_up(&self.k);
        self.fast.check(&self.spaces, PAGES.saturating_add(4))?;
        self.note_ready();
        self.steps = self.steps.saturating_add(1);
        // 実行権を返したスレッドの古い世代の印は、Held ごと消えている。
        self.check_counts()?;
        self.check_reads()?;
        self.check_bounds(&bounded)?;
        if code & 0x40 != 0 {
            while self.quiet("poll_effect", |k| k.poll_effect()).is_some() {}
        }
        // 操作が契約の変える範囲の外を変えていない (この周に呼んだ操作の全て)。
        self.frame_broken.take().map_or(Ok(()), Err)
    }
}

/// バイト列を操作列として実行し、すべての性質を確かめる。
pub fn drive(bytes: &[u8]) -> Result<Summary, Failure> {
    drive_probed(bytes, Probe::NONE)
}

/// [`drive`] と同じ。確保しないと約束している操作の前後で `probe` を呼ぶ。
pub fn drive_probed(bytes: &[u8], probe: Probe) -> Result<Summary, Failure> {
    let mut sim = Sim::new(probe).map_err(|message| Failure { step: 0, message })?;
    let mut reader = Reader { bytes };
    let mut steps = 0usize;
    while !reader.done() {
        sim.step(&mut reader).map_err(|message| Failure { step: steps, message })?;
        steps = steps.saturating_add(1);
    }
    Ok(Summary { steps, accepted: sim.accepted, refused: sim.refused, effects: sim.effects, kernel: sim.k, restores: sim.restores, reached: sim.reached })
}
