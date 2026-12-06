//! [`Kernel`]: 一つの実行インスタンスの制御状態。

use crate::effect::{Effect, Effects};
use crate::error::{Error, Refusal};
use crate::id::{Arena, Lineage, ThreadId, TimerId, kind};
use crate::io::Io;
use crate::ipc::Channel;
use crate::limits::Limits;
use crate::mem::Backing;
use crate::object::Object;
use crate::process::Process;
use crate::runq::Waiting;
use crate::timer::Timekeeper;
use crate::sched::WorkerId;
use crate::store::{List, TryClone, plain_try_clone};
use crate::thread::Thread;
use crate::time::Instant;
use crate::timer::Timer;

/// 実行インスタンスの識別。復元した状態は、復元前とは別の値を持つ ([`Snapshot::restore`])。
///
/// 実行権、完了通知、資源の ID はこの値を持ち、別のインスタンスへ渡すと [`Error::Foreign`] になる。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstanceId(u64);

impl InstanceId {
    /// 数値から作る。一意に選ぶのは呼び出し側の責任である。
    ///
    /// # 契約
    /// - 前: 同時に動く実行インスタンスの間で `value` が一意である @caller
    /// - 後: `get` は `value` を返す @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn new(value: u64) -> InstanceId {
        InstanceId(value)
    }

    /// 識別の数値。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 作ったときの数値を返す @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// 生きている資源の数。資源が回収されたことを外から確かめるのに使う。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Census {
    processes: u32,
    threads: u32,
    objects: u32,
    backings: u32,
    timers: u32,
    ios: u32,
    channels: u32,
}

impl Census {
    /// プロセスの数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数えたときに生きていたプロセスの数 @test(the_census_counts_every_kind_of_resource)
    #[must_use]
    pub const fn processes(&self) -> u32 {
        self.processes
    }

    /// スレッドの数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数えたときに生きていたスレッドの数 @test(the_census_counts_every_kind_of_resource)
    #[must_use]
    pub const fn threads(&self) -> u32 {
        self.threads
    }

    /// 待機可能な資源の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数えたときに生きていた待機可能な資源の数 @test(the_census_counts_every_kind_of_resource)
    #[must_use]
    pub const fn objects(&self) -> u32 {
        self.objects
    }

    /// メモリの実体の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数えたときに生きていたメモリの実体の数 @test(the_census_counts_every_kind_of_resource)
    #[must_use]
    pub const fn backings(&self) -> u32 {
        self.backings
    }

    /// タイマの数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数えたときに生きていたタイマの数 @test(the_census_counts_every_kind_of_resource)
    #[must_use]
    pub const fn timers(&self) -> u32 {
        self.timers
    }

    /// I/O 要求の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数えたときに生きていた I/O 要求の数 @test(the_census_counts_every_kind_of_resource)
    #[must_use]
    pub const fn ios(&self) -> u32 {
        self.ios
    }

    /// 通信路の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数えたときに生きていた通信路の数 @test(the_census_counts_every_kind_of_resource)
    #[must_use]
    pub const fn channels(&self) -> u32 {
        self.channels
    }
}

/// 貸し出し中の実行権の記録。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Lent {
    pub(crate) worker: WorkerId,
    pub(crate) thread: ThreadId,
}

/// 期限が来たときに起こすもの。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Due {
    Wait(ThreadId),
    Timer(TimerId),
}

/// 期限の列の一項目。列は (時刻, 登録順) の昇順。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DueEntry {
    pub(crate) at: Instant,
    pub(crate) seq: u64,
    pub(crate) what: Due,
}

plain_try_clone!(Lent, DueEntry);

/// 共通カーネルの制御状態。
///
/// 一つの実行主体が `&mut` で更新する。同じ初期状態と同じ入力列から、同じ状態と
/// 同じ [`Effect`] 列を得る。
///
/// 複製できない。同じ実行インスタンスの状態が二つあると、一つの実行権を両方が受け取れて
/// しまう。状態を残すには [`Kernel::snapshot`] で写しを取り、別の実行インスタンスとして
/// [`Snapshot::restore`] で復元する。
///
/// ```compile_fail
/// fn twice(kernel: &kome::Kernel) -> kome::Kernel { kernel.clone() }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct Kernel {
    /// この実行インスタンスと、復元元をさかのぼった祖先。
    pub(crate) lineage: Lineage,
    pub(crate) limits: Limits,
    pub(crate) now: Instant,
    /// 登録順の番号。期限の列で同時刻の順序を決める。
    pub(crate) seq: u64,
    pub(crate) processes: Arena<kind::Process, Process>,
    pub(crate) threads: Arena<kind::Thread, Thread>,
    pub(crate) objects: Arena<kind::Object, Object>,
    pub(crate) backings: Arena<kind::Backing, Backing>,
    pub(crate) timers: Arena<kind::Timer, Timer>,
    pub(crate) ios: Arena<kind::Io, Io>,
    pub(crate) channels: Arena<kind::Channel, Channel>,
    /// いま貸せるスレッド。先に貸すものが先頭に来るヒープ ([`crate::runq`])。
    pub(crate) ready: List<Waiting>,
    pub(crate) running: List<Lent>,
    pub(crate) due: List<DueEntry>,
    pub(crate) effects: Effects,
    pub(crate) backing_bytes: u64,
    /// 通信路が持てるバイト数の合計。
    pub(crate) channel_bytes: u64,
    /// 発行したコードの頁の集まり ([`crate::CodePages`]) の数。集まりの識別の通し番号になる。
    pub(crate) code_sets: u64,
}

impl Kernel {
    /// 空の状態を作る。`Effect` のキューと実行権の表は、ここで上限ぶんを確保する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `limits` の時間片が 0 なら `Refused(BadLimits)`。実行権の表か `Effect` のキューを上限ぶん確保できなければ `Exhausted(HostMemory)` @test(limits_are_refusals)
    /// - 後: 資源も貸し出しも無く、時刻 0 で、実行インスタンスが `instance` の状態と、その時刻を進める唯一の権利 @test(the_census_counts_every_kind_of_resource) @test(only_the_keeper_of_a_kernel_moves_its_time)
    /// - 順序: なし
    pub fn new(instance: InstanceId, limits: Limits) -> Result<(Kernel, Timekeeper), Error> {
        if limits.quantum().get() == 0 {
            return Err(Error::Refused(Refusal::BadLimits));
        }
        let mut running = List::new();
        running.reserve_total(usize::try_from(limits.workers()).unwrap_or(usize::MAX))?;
        let kernel = Kernel {
            lineage: Lineage::new(instance),
            limits,
            now: Instant::ZERO,
            seq: 0,
            processes: Arena::new(instance, limits.processes()),
            threads: Arena::new(instance, limits.threads()),
            objects: Arena::new(instance, limits.objects()),
            backings: Arena::new(instance, limits.backings()),
            timers: Arena::new(instance, limits.timers()),
            ios: Arena::new(instance, limits.ios()),
            channels: Arena::new(instance, limits.channels()),
            ready: List::new(),
            running,
            due: List::new(),
            effects: Effects::new(limits.effects())?,
            backing_bytes: 0,
            channel_bytes: 0,
            code_sets: 0,
        };
        Ok((kernel, Timekeeper::new(instance)))
    }

    /// この状態の実行インスタンス。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: この状態の実行インスタンス (復元した状態なら復元先) @test(a_snapshot_is_restored_only_as_another_instance_with_nothing_lent)
    /// - 順序: なし
    #[must_use]
    pub const fn instance(&self) -> InstanceId {
        self.lineage.instance()
    }

    /// 上限。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 作ったときの上限。操作で変わらない @test(a_permit_of_another_kernel_never_runs_and_comes_back_whole)
    /// - 順序: なし
    #[must_use]
    pub const fn limits(&self) -> &Limits {
        &self.limits
    }

    /// 現在の仮想時刻。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 最後に `advance` で進めた仮想時刻 (初めは 0) @test(a_wait_times_out_exactly_once_at_its_deadline)
    /// - 順序: 値は減らない @test(every_property_holds_for_any_operation_sequence)
    #[must_use]
    pub const fn now(&self) -> Instant {
        self.now
    }

    /// 生きている資源の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 種類ごとの生きている資源の数 (表の数と一致する) @test(the_census_counts_every_kind_of_resource)
    /// - 順序: なし
    #[must_use]
    pub fn census(&self) -> Census {
        Census {
            processes: self.processes.len(),
            threads: self.threads.len(),
            objects: self.objects.len(),
            backings: self.backings.len(),
            timers: self.timers.len(),
            ios: self.ios.len(),
            channels: self.channels.len(),
        }
    }

    /// 写し `before` を取った時から、欄ごとに変わったか (欄の名前と、変わったら `true`)。
    ///
    /// 操作の契約の「変える」が、実際に変わる欄を全て挙げていることを、シミュレーションが
    /// 操作ごとに確かめるのに使う (docs/contracts.md の @frame)。欄を足すと、ここの分解が
    /// 型の誤りになる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `Kernel` の欄の全てを宣言の順に一度ずつ挙げ、写しと等しくない欄だけが `true` @test(changed_fields_name_every_field_once_and_flag_only_the_moved_ones)
    /// - 順序: なし
    #[must_use]
    pub fn changed_fields(&self, before: &Snapshot) -> [(&'static str, bool); 18] {
        let Kernel { lineage, limits, now, seq, processes, threads, objects, backings, timers, ios, channels, ready, running, due, effects, backing_bytes, channel_bytes, code_sets } = self;
        let Kernel { lineage: was_lineage, limits: was_limits, now: was_now, seq: was_seq, processes: was_processes, threads: was_threads, objects: was_objects, backings: was_backings, timers: was_timers, ios: was_ios, channels: was_channels, ready: was_ready, running: was_running, due: was_due, effects: was_effects, backing_bytes: was_backing_bytes, channel_bytes: was_channel_bytes, code_sets: was_code_sets } = &before.state;
        [
            ("lineage", lineage != was_lineage),
            ("limits", limits != was_limits),
            ("now", now != was_now),
            ("seq", seq != was_seq),
            ("processes", processes != was_processes),
            ("threads", threads != was_threads),
            ("objects", objects != was_objects),
            ("backings", backings != was_backings),
            ("timers", timers != was_timers),
            ("ios", ios != was_ios),
            ("channels", channels != was_channels),
            ("ready", ready != was_ready),
            ("running", running != was_running),
            ("due", due != was_due),
            ("effects", effects != was_effects),
            ("backing_bytes", backing_bytes != was_backing_bytes),
            ("channel_bytes", channel_bytes != was_channel_bytes),
            ("code_sets", code_sets != was_code_sets),
        ]
    }

    /// 状態の写しを取る。確保に失敗したら `Exhausted(HostMemory)` を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 写しを確保できなければ `Exhausted(HostMemory)` @test(a_snapshot_is_restored_only_as_another_instance_with_nothing_lent)
    /// - 後: 元の状態と等しい写し (`kernel == snapshot`) @test(a_snapshot_differs_from_a_state_that_moved_on)
    /// - 順序: 写しを取った後の操作は写しに入らない @test(a_snapshot_differs_from_a_state_that_moved_on)
    pub fn snapshot(&self) -> Result<Snapshot, Error> {
        Ok(Snapshot { state: self.duplicate(self.lineage.same()?)? })
    }

    /// 状態を写す。`lineage` が別の実行インスタンスなら、これから作る資源の発行元もそれにする。
    ///
    /// # 契約
    /// - 前: `lineage` は `self.lineage` と同じか、その後継である
    /// - 拒む: 表を写す確保に失敗したら `Exhausted(HostMemory)`
    /// - 後: 欄が全て等しく、これから作る資源の発行元が `lineage` の実行インスタンスである写し
    fn duplicate(&self, lineage: Lineage) -> Result<Kernel, Error> {
        let instance = lineage.instance();
        let Kernel {
            lineage: _,
            limits,
            now,
            seq,
            processes,
            threads,
            objects,
            backings,
            timers,
            ios,
            channels,
            ready,
            running,
            due,
            effects,
            backing_bytes,
            channel_bytes,
            code_sets,
        } = self;
        let mut copy = Kernel {
            lineage,
            limits: *limits,
            now: *now,
            seq: *seq,
            processes: processes.try_clone()?,
            threads: threads.try_clone()?,
            objects: objects.try_clone()?,
            backings: backings.try_clone()?,
            timers: timers.try_clone()?,
            ios: ios.try_clone()?,
            channels: channels.try_clone()?,
            ready: ready.try_clone()?,
            running: running.try_clone()?,
            due: due.try_clone()?,
            effects: effects.try_clone()?,
            backing_bytes: *backing_bytes,
            channel_bytes: *channel_bytes,
            code_sets: *code_sets,
        };
        copy.processes.reissue(instance);
        copy.threads.reissue(instance);
        copy.objects.reissue(instance);
        copy.backings.reissue(instance);
        copy.timers.reissue(instance);
        copy.ios.reissue(instance);
        copy.channels.reissue(instance);
        Ok(copy)
    }

    /// 取り出されていない `Effect` の `at` 番目 (0 が次に取り出すもの) を、取り出さずに見る。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `at` 番目が無ければ `None`
    /// - 後: 取り出していない `Effect` の `at` 番目 (0 が次に取り出すもの)。状態は変えない @test(peeking_shows_the_queue_without_taking_from_it)
    /// - 不変: 見た `Effect` の位置は、取り出すか、実行が終わるまでしか保たれない。実行が終わると (返す、取り戻す、手放す) その実行への `Effect::Interrupt` は列から外れ、後ろの `Effect` が前へ詰まる。他の `Effect` は外れない @inv(FX-1) @test(a_peeked_interrupt_is_withdrawn_when_its_run_ends)
    /// - 順序: なし
    #[must_use]
    pub fn peek_effect(&self, at: usize) -> Option<Effect> {
        self.effects.peek(at)
    }

    /// 外へ求める処理を、出した順に一つ取り出す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 取り出していない `Effect` が無ければ `None` で、何も変えない
    /// - 後: 出した順で最も古い `Effect` を返し、キューから除く。`Effect::Interrupt` 以外なら席を一つ空ける。`Effect::Interrupt` の席はスレッドの予約に残り (スレッドが終わるまで持つ)、空かない @test(apply_is_the_same_as_calling_the_method) @test(an_interrupt_left_in_the_queue_is_dropped_when_its_run_ends)
    /// - 変える: self.effects
    /// - 順序: `Effect::Interrupt` 以外の `Effect` は、出した順にちょうど一度ずつ返る。`Effect::Interrupt` は出した順の位置で一度だけ返るか、取り出す前にその実行が終われば (返す、取り戻す、手放す) キューから外れて返らない @test(every_property_holds_for_any_operation_sequence) @test(a_peeked_interrupt_is_withdrawn_when_its_run_ends)
    /// - 不変: 取り出しは予約した席を減らさない @inv(FX-1)
    pub fn poll_effect(&mut self) -> Option<Effect> {
        self.effects.poll()
    }

    /// 取り出されていない `Effect` の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 取り出していない `Effect` の数 @test(peeking_shows_the_queue_without_taking_from_it)
    /// - 順序: なし
    #[must_use]
    pub fn pending_effects(&self) -> usize {
        self.effects.queued()
    }

    /// 次の登録順の番号。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 前に返したどの値より大きい番号を返す (上限では止まる)
    /// - 変える: self.seq
    /// - 不変: 期限の列の同時刻の順序を一意に決める @inv(TIME-1)
    pub(crate) fn next_seq(&mut self) -> u64 {
        let seq = self.seq;
        self.seq = self.seq.saturating_add(1);
        seq
    }
}

/// ある時点の [`Kernel`] の写し。比べることと、別の実行インスタンスとして復元することだけができる。
///
/// 写しそのものは操作を受け付けない。下の二つは `Kernel` か `Snapshot` かだけが違う。
///
/// ```
/// fn step(kernel: &mut kome::Kernel) -> Option<kome::Effect> { kernel.poll_effect() }
/// ```
///
/// ```compile_fail
/// fn step(kernel: &mut kome::Snapshot) -> Option<kome::Effect> { kernel.poll_effect() }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct Snapshot {
    state: Kernel,
}

impl Snapshot {
    /// 写しを取った実行インスタンス。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 写しを取った実行インスタンス @test(a_snapshot_is_restored_only_as_another_instance_with_nothing_lent)
    #[must_use]
    pub const fn instance(&self) -> InstanceId {
        self.state.lineage.instance()
    }

    /// 写しを、実行インスタンス `instance` の状態として復元する。
    ///
    /// 復元した状態は、写しを取った実行インスタンスの実行権と完了通知を
    /// [`Error::Foreign`] で拒否する。そのため、外に貸しや依頼が残っている写しは復元できない:
    ///
    /// - `instance` が写しと同じか、写しの祖先 (復元元をさかのぼった実行インスタンス) と同じなら
    ///   `Refused(SameInstance)`。
    /// - 実行権を貸したままなら `Refused(PermitsLent)`。
    /// - 発行済みでホストの応答を待つ I/O があれば `Refused(IoInFlight)`。
    ///
    /// 取り出されていない [`Effect`] は復元した状態に残り、復元先のホストが取り出す。
    ///
    /// 資源の ID は、写しの時点までに発行されたものがそのまま使える。復元した状態が新しく
    /// 作る資源の ID は `instance` を発行元に持つ。写しの後に復元元が発行した ID は、
    /// 復元した状態では資源を指さない ([`Error::Stale`]。発行元は祖先なので別インスタンスとは扱わない)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `instance` が写しか祖先と同じなら `Refused(SameInstance)`、実行権を貸していれば `Refused(PermitsLent)`、応答待ちの I/O があれば `Refused(IoInFlight)`、確保に失敗すれば `Exhausted(HostMemory)` @test(a_snapshot_is_restored_only_as_another_instance_with_nothing_lent)
    /// - 後: 写しと同じ資源・時刻・取り出していない `Effect` を持ち、実行インスタンスが `instance` の状態と、その時刻を進める唯一の権利 (写しの元の権利では進められない) @test(a_restored_state_behaves_like_the_original) @test(only_the_keeper_of_a_kernel_moves_its_time)
    pub fn restore(&self, instance: InstanceId) -> Result<(Kernel, Timekeeper), Error> {
        // 祖先の識別も使えない。祖先が発行した ID と、これから発行する ID の見分けが付かなくなる。
        if self.state.lineage.includes(instance) {
            return Err(Error::Refused(Refusal::SameInstance));
        }
        if !self.state.running.is_empty() {
            return Err(Error::Refused(Refusal::PermitsLent));
        }
        if self.state.ios.iter().any(|(_, io)| io.state.awaits_host()) {
            return Err(Error::Refused(Refusal::IoInFlight));
        }
        let kernel = self.state.duplicate(self.state.lineage.succeeded_by(instance)?)?;
        Ok((kernel, Timekeeper::new(instance)))
    }
}

impl PartialEq<Snapshot> for Kernel {
    fn eq(&self, other: &Snapshot) -> bool {
        *self == other.state
    }
}
