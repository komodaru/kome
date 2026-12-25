//! 不変条件の検査。状態から数え直して、記録と一致するかを確かめる。
//!
//! 台帳 (`docs/invariants.toml`) の各条件のうち、一つの状態を見て判定できるものを
//! ここで検査する。試験と決定的シミュレーションは、すべての操作の後にこれを呼ぶ。
//! 履歴にかかわる条件 (終端は一度だけ、など) は、遷移規則の網羅試験・Kani・TLA+ と、
//! testkit の履歴の監視が受け持つ。

use crate::effect::Effect;
use crate::error::{Error, Invariant, Resource};
use crate::id::{BackingId, ChannelId, ObjectId, ProcessId};
use crate::object::Object;
use crate::io::IoState;
use crate::ipc::{Carried, ChannelSpec, End, Parcel};
use crate::kernel::{Due, Kernel};
use crate::mem::MapSource;
use crate::addr::Prot;
use crate::process::{Charged, Life};
use crate::runq::Waiting;
use crate::thread::Run;
use crate::wait::WaitMode;

/// 破れていた不変条件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Violation {
    invariant: Invariant,
    detail: &'static str,
}

impl Violation {
    /// 破れていた条件。
    ///
    /// # 契約
    /// - 後: 破れていた条件 @test(audit_names_every_violation_it_can_report)
    #[must_use]
    pub const fn invariant(&self) -> Invariant {
        self.invariant
    }

    /// 何が一致しなかったか。
    ///
    /// # 契約
    /// - 後: 何が一致しなかったかの説明 @test(audit_names_every_violation_it_can_report)
    #[must_use]
    pub const fn detail(&self) -> &'static str {
        self.detail
    }
}

/// # 契約
/// - 拒む: `holds` が偽なら、その条件と説明の `Violation`
/// - 後: `holds` が真
pub(crate) const fn ensure(holds: bool, invariant: Invariant, detail: &'static str) -> Result<(), Violation> {
    if holds { Ok(()) } else { Err(Violation { invariant, detail }) }
}

/// # 契約
/// - 後: 要素の数 (`u64` に収まらなければ `u64::MAX`)
fn count(items: impl Iterator) -> u64 {
    u64::try_from(items.count()).unwrap_or(u64::MAX)
}

/// # 契約
/// - 拒む: 32 ビットを超えれば `Exhausted(Identifiers)`
/// - 後: 同じ値
fn narrow(value: u64) -> Result<u32, Error> {
    u32::try_from(value).map_err(|_| Error::Exhausted(Resource::Identifiers))
}

impl Kernel {
    /// すべての不変条件を検査する。最初に見つかった違反を返す。
    ///
    /// # 契約
    /// - 拒む: どれかの不変条件が破れていれば、最初に見つけた違反 @test(audit_names_every_violation_it_can_report)
    /// - 後: 台帳の全ての不変条件が成り立つ。状態は変えない @test(every_property_holds_for_any_operation_sequence)
    /// - 順序: なし
    pub fn audit(&self) -> Result<(), Violation> {
        self.audit_ids()?;
        self.audit_capacity()?;
        self.audit_processes()?;
        self.audit_runs()?;
        self.audit_ios()?;
        self.audit_objects()?;
        self.audit_waits()?;
        self.audit_time()?;
        self.audit_memory()?;
        self.audit_channels()?;
        self.audit_charged()?;
        self.audit_references()?;
        self.audit_effects()
    }

    /// # 契約
    /// - 拒む: 表の空き一覧が壊れていれば `IdFresh` の違反 @test(audit_detects_a_corrupt_free_list)
    /// - 後: どの表も、解放済みと別インスタンスの ID が資源を指さない形をしている @inv(ID-1)
    fn audit_ids(&self) -> Result<(), Violation> {
        let consistent = self.processes.consistent()
            && self.threads.consistent()
            && self.objects.consistent()
            && self.backings.consistent()
            && self.timers.consistent()
            && self.ios.consistent()
            && self.channels.consistent();
        ensure(consistent, Invariant::IdFresh, "表の空きスロットと生存数が一致しない")?;
        let lineage = &self.lineage;
        let issued = self.processes.issued_within(lineage)
            && self.threads.issued_within(lineage)
            && self.objects.issued_within(lineage)
            && self.backings.issued_within(lineage)
            && self.timers.issued_within(lineage)
            && self.ios.issued_within(lineage)
            && self.channels.issued_within(lineage);
        ensure(issued, Invariant::IdFresh, "この状態も祖先も発行していない ID の項目がある")
    }

    /// 確保しない操作 (解放、終了、起床、実行権の貸し出し、`Effect` の発行) が使う容量が、
    /// 予約した数だけ残っているか。どの操作が予約し、どの操作が使うかは `docs/capacity.tsv` にある。
    ///
    /// # 契約
    /// - 拒む: 確保しない操作が使う容量が予約した数だけ残っていなければ、その違反 @test(audit_names_every_violation_it_can_report)
    /// - 後: 解放・終了・起床・貸し出し・`Effect` の発行が使う容量が残っている
    fn audit_capacity(&self) -> Result<(), Violation> {
        let arenas = self.processes.reserved()
            && self.threads.reserved()
            && self.objects.reserved()
            && self.backings.reserved()
            && self.timers.reserved()
            && self.ios.reserved()
            && self.channels.reserved();
        ensure(arenas, Invariant::IdFresh, "表が、取り除いた番号を戻すための容量を持っていない")?;
        let workers = usize::try_from(self.limits.workers()).unwrap_or(usize::MAX);
        ensure(
            self.running.capacity() >= workers,
            Invariant::RunOnePermit,
            "実行権の表が、worker の上限ぶんの容量を持っていない",
        )?;
        let threads = usize::try_from(self.threads.len()).unwrap_or(usize::MAX);
        ensure(
            self.ready.capacity() >= threads,
            Invariant::RunQueue,
            "実行待ちの列が、スレッドの数ぶんの容量を持っていない",
        )?;
        for (_, channel) in self.channels.iter() {
            let bytes = usize::try_from(channel.capacity).unwrap_or(usize::MAX);
            ensure(
                channel.bytes.capacity() >= bytes && channel.frames.capacity() >= channel.frame_limit(),
                Invariant::ChannelKept,
                "通信路が、容量ぶんの記憶域を持っていない",
            )?;
        }
        ensure(self.effects.reserved(), Invariant::EffectsKept, "Effect のキューが、上限ぶんの容量を持っていない")
    }

    /// # 契約
    /// - 拒む: 実行権・実行待ちの列が食い違えば `RunOnePermit` か `RunQueue` の違反 @test(audit_detects_two_permits_for_one_thread) @test(audit_detects_a_runnable_thread_missing_from_the_queue)
    /// - 後: 一つのスレッドと一つの worker に実行権は一つで、列はいま貸せるスレッドをちょうど一度ずつ含む @inv(RUN-1) @inv(RUN-2)
    fn audit_runs(&self) -> Result<(), Violation> {
        let lent = self.running.as_slice();
        ensure(
            count(lent.iter()) <= u64::from(self.limits.workers()),
            Invariant::RunOnePermit,
            "貸し出しが worker の上限を超えている",
        )?;
        for (at, entry) in lent.iter().enumerate() {
            let earlier = lent.iter().take(at);
            ensure(
                earlier.clone().all(|other| other.worker != entry.worker),
                Invariant::RunOnePermit,
                "一つの worker が二つの実行権を持っている",
            )?;
            ensure(
                earlier.clone().all(|other| other.thread != entry.thread),
                Invariant::RunOnePermit,
                "一つのスレッドに二つの実行権がある",
            )?;
            let matches = self.threads.get(entry.thread).is_some_and(
                |thread| matches!(thread.run, Run::Running { worker, .. } if worker == entry.worker),
            );
            ensure(matches, Invariant::RunOnePermit, "貸し出しの記録とスレッドの状態が一致しない")?;
        }
        for (id, thread) in self.threads.iter() {
            // 列の中の位置を持つスレッドは、その席にちょうど自分がいる。
            let seated = thread.queued.map(|at| self.ready.get(at).copied());
            let queued = match seated {
                None => false,
                Some(Some(waiting)) => {
                    ensure(
                        waiting == Waiting { priority: thread.priority, turn: thread.turn, thread: id },
                        Invariant::RunQueue,
                        "スレッドが持つ列の中の位置に、別の席がある",
                    )?;
                    true
                }
                Some(None) => return Err(Violation { invariant: Invariant::RunQueue, detail: "スレッドが持つ列の中の位置が、列の外にある" }),
            };
            match thread.run {
                Run::Running { .. } => {
                    ensure(
                        lent.iter().any(|entry| entry.thread == id),
                        Invariant::RunOnePermit,
                        "実行中のスレッドに貸し出しの記録が無い",
                    )?;
                    ensure(!queued, Invariant::RunQueue, "実行中のスレッドが実行待ちの列にある")?;
                }
                Run::Ready => {
                    let open = self.processes.get(thread.process).is_some_and(|process| process.stale_runners == 0);
                    let expected = thread.suspend == 0 && open;
                    ensure(queued == expected, Invariant::RunQueue, "貸せるスレッドと実行待ちの列が一致しない")?;
                    ensure(!queued || thread.turn < self.seq, Invariant::RunQueue, "実行待ちになった順番が、まだ配っていない番号である")?;
                    ensure(thread.kill.is_none(), Invariant::RunQueue, "終了要求が実行待ちのスレッドに残っている")?;
                }
                Run::Servicing | Run::Blocked(_) => {
                    ensure(!queued, Invariant::RunQueue, "実行できないスレッドが実行待ちの列にある")?;
                    ensure(thread.kill.is_none(), Invariant::RunQueue, "終了要求が止まっているスレッドに残っている")?;
                }
            }
        }
        for (at, waiting) in self.ready.iter().enumerate() {
            // 席のスレッドは生きていて、その席を自分の位置として持つ (席とスレッドは一対一)。
            ensure(
                self.threads.get(waiting.thread).is_some_and(|thread| thread.queued == Some(at)),
                Invariant::RunQueue,
                "実行待ちの列の席を、そのスレッドが自分の位置として持っていない",
            )?;
            // どの席も、親の席より先には貸さない。だから先頭が、最も先に貸す席である。
            let parent = at.checked_sub(1).and_then(|below| self.ready.get(below >> 1));
            ensure(
                parent.is_none_or(|parent| !waiting.ahead_of(parent)),
                Invariant::RunQueue,
                "実行待ちの列で、親の席より先に貸す席が下にある",
            )?;
        }
        Ok(())
    }

    /// # 契約
    /// - 後: `process` が作った生きているタイマの数、実体の長さの合計、通信路の記憶域の合計
    fn charged_of(&self, process: ProcessId) -> Charged {
        let mut charged = Charged::NONE;
        for (_, timer) in self.timers.iter() {
            if timer.process == process {
                charged.timers = charged.timers.saturating_add(1);
            }
        }
        for (_, backing) in self.backings.iter() {
            if backing.owner == process {
                charged.backing_bytes = charged.backing_bytes.saturating_add(backing.len);
            }
        }
        for (_, channel) in self.channels.iter() {
            if channel.owner == process {
                charged.channel_bytes = charged.channel_bytes.saturating_add(channel.footprint);
            }
        }
        charged
    }

    /// # 契約
    /// - 後: `process` が送って通信路にある (資源の, 実体の) 数
    fn carried_by(&self, process: ProcessId) -> (u32, u32) {
        let (mut objects, mut backings) = (0u32, 0u32);
        for (_, channel) in self.channels.iter() {
            for frame in channel.frames.iter() {
                match frame.carried {
                    Some(Carried { parcel: Parcel::Object(_), sender }) if sender == process => objects = objects.saturating_add(1),
                    Some(Carried { parcel: Parcel::Backing(_), sender }) if sender == process => backings = backings.saturating_add(1),
                    Some(_) | None => {}
                }
            }
        }
        (objects, backings)
    }

    /// # 契約
    /// - 後: 全てのプロセスが `object` を保持している数の合計
    fn handles_of(&self, object: ObjectId) -> u64 {
        self.processes.iter().map(|(_, process)| u64::from(process.objects.count_of(object))).fold(0u64, u64::saturating_add)
    }

    /// # 契約
    /// - 後: 全てのプロセスが通信路の端 `end` を保持している数の合計
    fn ends_held(&self, channel: ChannelId, end: End) -> u64 {
        self.processes
            .iter()
            .map(|(_, process)| {
                u64::from(match end {
                    End::Send => process.senders.count_of(channel),
                    End::Receive => process.receivers.count_of(channel),
                })
            })
            .fold(0u64, u64::saturating_add)
    }

    /// # 契約
    /// - 後: `backing` を実行できる権限で見せているマッピングの数
    fn code_mappings(&self, backing: BackingId) -> u64 {
        self.processes
            .iter()
            .map(|(_, process)| {
                count(process.space.maps.iter().filter(|mapping| {
                    mapping.prot.shows_code() && matches!(mapping.source, MapSource::Backing { backing: mapped, .. } if mapped == backing)
                }))
            })
            .fold(0u64, u64::saturating_add)
    }

    /// # 契約
    /// - 後: `object` を含む「すべて」の待機として、待機列に登録されている数
    fn all_waiters_of(&self, object: &Object) -> u64 {
        count(object.waiters.iter().filter(|waiter| {
            self.threads.get(**waiter).is_some_and(|thread| matches!(&thread.run, Run::Blocked(wait) if wait.mode == WaitMode::All))
        }))
    }

    /// # 契約
    /// - 後: `targets` のうち数が 0 の対象の数
    fn unset_among(&self, targets: &[ObjectId]) -> u64 {
        count(targets.iter().filter(|target| self.objects.get(**target).is_some_and(|object| object.count() == 0)))
    }

    /// 保持、終了の通知、運んでいる資源が指す先が、表にあること。数の照合は表にある資源しか
    /// 調べないので、無い資源を指す記録はここで見つける。
    ///
    /// # 契約
    /// - 拒む: 無い資源を指す記録があれば `ObjectRefs` の違反 @test(a_save_that_names_a_missing_entry_is_refused)
    /// - 後: 保持、終了の通知、運んでいる資源は、生きている項目を指す @inv(OBJ-1)
    fn audit_references(&self) -> Result<(), Violation> {
        let processes = self.processes.iter().all(|(_, process)| {
            process.objects.ids().all(|id| self.objects.contains(id))
                && process.backings.ids().all(|id| self.backings.contains(id))
                && process.senders.ids().all(|id| self.channels.contains(id))
                && process.receivers.ids().all(|id| self.channels.contains(id))
                && (matches!(process.life, Life::Draining(_)) || self.objects.contains(process.exit_signal))
        });
        let threads = self.threads.iter().all(|(_, thread)| self.objects.contains(thread.exit_signal));
        let parcels = self.channels.iter().all(|(_, channel)| {
            channel.frames.iter().all(|frame| match frame.carried.map(|carried| carried.parcel) {
                Some(Parcel::Object(id)) => self.objects.contains(id),
                Some(Parcel::Backing(id)) => self.backings.contains(id),
                None => true,
            })
        });
        ensure(processes && threads && parcels, Invariant::ObjectRefs, "無い資源を指す記録がある")
    }

    /// 状態から数え直せる値を全て入れ直す。保存は元になる値だけを持つので、読み込みが使う。
    /// 数え方は監査と同じ関数を使う。元になる値の誤りは、この後の監査が見つける。
    ///
    /// # 契約
    /// - 拒む: 数が表現を超えるか容量を確保できなければ `Exhausted`、ヒープの項目に持ち主が無ければ `Broken`
    /// - 後: 参照の数、バイト数の合計、割り当てに数える量、ヒープの中の位置が、状態と一致する
    /// - 変える: self.processes, self.threads, self.objects, self.backings, self.channels, self.timers, self.ready, self.running, self.due, self.backing_bytes, self.channel_bytes
    /// - 失敗: 変えうる self.processes, self.threads, self.objects, self.backings, self.channels, self.timers, self.ready, self.running, self.due, self.backing_bytes, self.channel_bytes — 読み込みは失敗した `Kernel` を捨てる
    /// - 不変: 数え直した値は、監査が表から数える値と同じ @inv(OBJ-1) @inv(MEM-1) @inv(IPC-1) @inv(PROC-1)
    pub(crate) fn recount(&mut self) -> Result<(), Error> {
        let workers = usize::try_from(self.limits.workers()).map_err(|_| Error::Exhausted(Resource::HostMemory))?;
        self.running.reserve_total(workers)?;
        self.channel_bytes = 0;
        let mut at = 0u32;
        while let Some(id) = self.channels.next_from(at) {
            at = id.slot().saturating_add(1);
            let (senders, receivers) = (self.ends_held(id, End::Send), self.ends_held(id, End::Receive));
            let channel = self.channels.get_mut(id).ok_or(Error::Broken(Invariant::ChannelKept))?;
            channel.senders = narrow(senders)?;
            channel.receivers = narrow(receivers)?;
            channel.size_from_spec()?;
            self.channel_bytes = self.channel_bytes.saturating_add(channel.footprint);
        }
        self.backing_bytes = 0;
        let mut at = 0u32;
        while let Some(id) = self.backings.next_from(at) {
            at = id.slot().saturating_add(1);
            let (holds, maps, limbo, transit) = self.backing_refs(id);
            let executable = self.code_mappings(id);
            let backing = self.backings.get_mut(id).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
            backing.holds = narrow(holds)?;
            backing.maps = narrow(maps)?;
            backing.limbo = narrow(limbo)?;
            backing.transit = narrow(transit)?;
            backing.executable = narrow(executable)?;
            self.backing_bytes = self.backing_bytes.saturating_add(backing.len);
        }
        let mut at = 0u32;
        while let Some(id) = self.processes.next_from(at) {
            at = id.slot().saturating_add(1);
            let charged = self.charged_of(id);
            let (objects, backings) = self.carried_by(id);
            let ios = count(self.ios.iter().filter(|(_, io)| io.process == id));
            let process = self.processes.get_mut(id).ok_or(Error::Broken(Invariant::ProcessTree))?;
            process.charged = charged;
            process.ios = narrow(ios)?;
            process.objects.set_carried(objects);
            process.backings.set_carried(backings);
            process.space.backed = process.space.count_mapped_bytes();
        }
        let mut at = 0u32;
        while let Some(id) = self.objects.next_from(at) {
            at = id.slot().saturating_add(1);
            let handles = self.handles_of(id);
            let pins = self.pins_of(id);
            let all = self.objects.get(id).map_or(0, |object| self.all_waiters_of(object));
            let object = self.objects.get_mut(id).ok_or(Error::Broken(Invariant::ObjectRefs))?;
            object.handles = narrow(handles)?;
            object.pins = narrow(pins)?;
            object.all_waiters = narrow(all)?;
        }
        let threads = usize::try_from(self.threads.len()).map_err(|_| Error::Exhausted(Resource::HostMemory))?;
        self.ready.reserve_total(threads)?;
        let mut at = 0u32;
        while let Some(id) = self.threads.next_from(at) {
            at = id.slot().saturating_add(1);
            let unset = match self.threads.get(id).map(|thread| &thread.run) {
                Some(Run::Blocked(wait)) if wait.mode == WaitMode::All => self.unset_among(wait.targets.as_slice()),
                Some(Run::Blocked(_) | Run::Ready | Run::Running { .. } | Run::Servicing) | None => 0,
            };
            let thread = self.threads.get_mut(id).ok_or(Error::Broken(Invariant::RunQueue))?;
            if let Run::Blocked(wait) = &mut thread.run {
                wait.unset = narrow(unset)?;
            }
        }
        self.ready_rebuild()?;
        self.due_rebuild()
    }

    /// # 契約
    /// - 拒む: プロセスが作った資源の量の記録が表から数え直した値と違えば `ProcessTree`、送って運ばれている資源の数が通信路の中身と違えば `ChannelKept` の違反 @test(audit_detects_a_thread_outside_its_process) @test(audit_names_every_violation_it_can_report)
    /// - 後: 各プロセスの `charged` は、そのプロセスが作った生きているタイマの数・実体の長さ・通信路の記憶域の合計と等しく、保持の運ばれている数は、そのプロセスが送って通信路にある資源の数と等しい @inv(PROC-1) @inv(IPC-1)
    fn audit_charged(&self) -> Result<(), Violation> {
        for (id, process) in self.processes.iter() {
            // 作った資源の量は、作るときと回収するときに数える。表から数え直した値と一致する。
            // 一つずつ足す素直な繰り返しで数える (要素の組を分ける閉包を fold に渡す形は、Flux の推論が扱えない)。
            ensure(process.charged == self.charged_of(id), Invariant::ProcessTree, "プロセスが作った資源の量の記録が、表から数え直した値と合わない")?;
            // 送って運ばれている資源の数は、通信路の中身から数え直した値と一致する (自前レビュー 538391c S2)。
            let (objects, backings) = self.carried_by(id);
            ensure(
                process.objects.carried() == objects && process.backings.carried() == backings,
                Invariant::ChannelKept,
                "プロセスが送って運ばれている資源の数が、通信路の中身から数え直した値と合わない",
            )?;
        }
        Ok(())
    }

    /// # 契約
    /// - 拒む: 所属・保持・終了の記録が食い違えば `ProcessTree` などの違反 @test(audit_detects_a_thread_outside_its_process)
    /// - 後: プロセスとスレッドの所属は相互に一致し、終了したプロセスは資源を持たない @inv(PROC-1)
    fn audit_processes(&self) -> Result<(), Violation> {
        for (id, thread) in self.threads.iter() {
            let listed = self
                .processes
                .get(thread.process)
                .map_or(0, |process| count(process.threads.iter().filter(|member| **member == id)));
            ensure(listed == 1, Invariant::ProcessTree, "スレッドが所属プロセスの一覧にちょうど一度現れない")?;
        }
        for (id, process) in self.processes.iter() {
            ensure(
                process.threads.iter().all(|member| self.threads.get(*member).is_some_and(|t| t.process == id)),
                Invariant::ProcessTree,
                "プロセスの一覧に、所属していないスレッドがある",
            )?;
            ensure(
                process.objects.well_formed()
                    && process.backings.well_formed()
                    && process.senders.well_formed()
                    && process.receivers.well_formed(),
                Invariant::ObjectRefs,
                "プロセスの参照の記録が整列していない",
            )?;
            let ios = count(self.ios.iter().filter(|(_, io)| io.process == id));
            ensure(u64::from(process.ios) == ios, Invariant::ProcessTree, "プロセスの I/O 数が一致しない")?;
            let stale = count(self.threads.iter().filter(|(_, thread)| {
                thread.process == id && matches!(thread.run, Run::Running { stale: true, .. })
            }));
            ensure(u64::from(process.stale_runners) == stale, Invariant::MemBarrier, "古い世代の実行の数が一致しない")?;
            ensure(
                process.space.limbo.is_empty() || stale > 0,
                Invariant::MemBarrier,
                "古い世代の実行が無いのに保留が残っている",
            )?;
            match process.life {
                Life::Alive => {}
                Life::Exiting(_) => {
                    let all_dying = process.threads.iter().all(|member| {
                        self.threads
                            .get(*member)
                            .is_some_and(|t| matches!(t.run, Run::Running { .. }) && t.kill.is_some())
                    });
                    ensure(
                        !process.threads.is_empty() && all_dying,
                        Invariant::ProcessTree,
                        "終了中のプロセスに、終了要求の無いスレッドがある",
                    )?;
                }
                Life::Draining(_) => {
                    let empty = process.threads.is_empty()
                        && process.objects.is_empty()
                        && process.backings.is_empty()
                        && process.senders.is_empty()
                        && process.receivers.is_empty()
                        && process.space.maps.is_empty();
                    ensure(empty, Invariant::ProcessTree, "終了済みのプロセスが資源を持っている")?;
                    let in_flight = self
                        .ios
                        .iter()
                        .all(|(_, io)| io.process != id || io.state == IoState::CancelRequested);
                    ensure(
                        in_flight && ios > 0,
                        Invariant::ProcessTree,
                        "終了済みのプロセスに、取消を要求していない I/O がある",
                    )?;
                    ensure(
                        !self.timers.iter().any(|(_, timer)| timer.process == id),
                        Invariant::ProcessTree,
                        "終了済みのプロセスがタイマを持っている",
                    )?;
                }
            }
        }
        Ok(())
    }

    /// # 契約
    /// - 後: 待機・終了の資源・タイマ・I/O・通信路が `object` を固定している数の合計
    fn pins_of(&self, object: ObjectId) -> u64 {
        let waits = count(self.threads.iter().filter(
            |(_, thread)| matches!(&thread.run, Run::Blocked(wait) if wait.targets.iter().any(|t| *t == object)),
        ));
        let exits = count(self.threads.iter().filter(|(_, thread)| thread.exit_signal == object));
        let process_exits = count(self.processes.iter().filter(|(_, process)| {
            process.exit_signal == object && !matches!(process.life, Life::Draining(_))
        }));
        let timers = count(self.timers.iter().filter(|(_, timer)| timer.object == object));
        let ios: u64 = self
            .ios
            .iter()
            .map(|(_, io)| u64::from(io.target == Some(object)).saturating_add(u64::from(io.notify == Some(object))))
            .fold(0u64, u64::saturating_add);
        let channels: u64 = self
            .channels
            .iter()
            .map(|(_, channel)| {
                let carried = count(channel.frames.iter().filter(|frame| frame.carried.map(|carried| carried.parcel) == Some(Parcel::Object(object))));
                carried
                    .saturating_add(u64::from(channel.readable == object))
                    .saturating_add(u64::from(channel.writable == object))
            })
            .fold(0u64, u64::saturating_add);
        waits
            .saturating_add(exits)
            .saturating_add(process_exits)
            .saturating_add(timers)
            .saturating_add(ios)
            .saturating_add(channels)
    }

    /// # 契約
    /// - 拒む: 保持か固定の数が保持者の数と食い違えば `ObjectRefs` の違反 @test(audit_detects_a_wrong_reference_count)
    /// - 後: 資源の参照数と固定数は実際の保持者の数と一致する @inv(OBJ-1)
    fn audit_objects(&self) -> Result<(), Violation> {
        for (id, object) in self.objects.iter() {
            let handles = self.handles_of(id);
            ensure(u64::from(object.handles) == handles, Invariant::ObjectRefs, "資源の保持数が一致しない")?;
            ensure(u64::from(object.pins) == self.pins_of(id), Invariant::ObjectRefs, "資源の固定数が一致しない")?;
            ensure(handles > 0 || object.pins > 0, Invariant::ObjectRefs, "参照の無い資源が残っている")?;
            ensure(object.count() <= object.max, Invariant::ObjectRefs, "資源の数が上限を超えている")?;
            // 終了の通知は kome が数を決める。外から立てられると終わっていないスレッドを終わったと見せ、
            // 下ろせると終わったスレッドを待つ者が起きなくなる (レビュー 38ccff8 §E1)。
            let exit = self.threads.iter().any(|(_, thread)| thread.exit_signal == id)
                || self.processes.iter().any(|(_, process)| process.exit_signal == id);
            ensure(!exit || object.driven, Invariant::ObjectRefs, "終了の通知の資源の数を外から変えられる")?;
        }
        Ok(())
    }

    /// # 契約
    /// - 拒む: 待機の登録が対象と食い違うか、成立した待機が残っていれば `WaitOnce` か `WaitNoLostWake` の違反 @test(audit_detects_a_lost_wakeup) @test(audit_detects_a_wait_missing_from_its_target) @test(audit_detects_a_wait_resolved_twice)。「すべて」の待機の数が 0 の対象の数か、資源が数える「すべて」の待機の数が食い違えば同じ違反 @test(audit_detects_a_wrong_count_of_unset_targets) @test(audit_detects_a_wrong_count_of_waits_for_all)
    /// - 後: 待機の登録は対象・期限と一対一で、成立した待機は残っていない @inv(WAIT-1) @inv(WAIT-2)
    fn audit_waits(&self) -> Result<(), Violation> {
        for (id, thread) in self.threads.iter() {
            let Run::Blocked(wait) = &thread.run else { continue };
            for (at, target) in wait.targets.iter().enumerate() {
                let listed =
                    self.objects.get(*target).map_or(0, |o| count(o.waiters.iter().filter(|w| **w == id)));
                ensure(listed == 1, Invariant::WaitOnce, "待機が対象の待機列にちょうど一度現れない")?;
                ensure(
                    wait.targets.iter().take(at).all(|earlier| earlier != target),
                    Invariant::WaitOnce,
                    "待機の対象が重複している",
                )?;
            }
            let satisfiable = self.evaluate(wait.targets.as_slice(), wait.mode).ok().flatten().is_some();
            ensure(!satisfiable, Invariant::WaitNoLostWake, "成立している待機が登録されたまま残っている")?;
            // 「すべて」の待機は、数が 0 の対象の数で成立を判断する (自前レビュー e1d5472 §P2)。食い違えば起床を失う。
            if wait.mode == WaitMode::All {
                let unset = self.unset_among(wait.targets.as_slice());
                ensure(u64::from(wait.unset) == unset, Invariant::WaitNoLostWake, "「すべて」の待機が持つ、数が 0 の対象の数が、対象の今の数と合わない")?;
            }
            if let Some(booking) = wait.due {
                let listed = count(
                    self.due.iter().filter(|e| e.at == booking.at && e.seq == booking.seq && e.what == Due::Wait(id)),
                );
                ensure(listed == 1, Invariant::WaitOnce, "待機の期限が期限の列にちょうど一度現れない")?;
                ensure(booking.at > self.now, Invariant::WaitOnce, "期限を過ぎた待機が登録されたまま残っている")?;
            }
        }
        for (id, object) in self.objects.iter() {
            let real = object.waiters.iter().all(|waiter| {
                self.threads.get(*waiter).is_some_and(
                    |thread| matches!(&thread.run, Run::Blocked(wait) if wait.targets.iter().any(|t| *t == id)),
                )
            });
            ensure(real, Invariant::WaitOnce, "待機列に、この資源を待っていないスレッドがある")?;
            let all = self.all_waiters_of(object);
            ensure(u64::from(object.all_waiters) == all, Invariant::WaitOnce, "資源が数える「すべて」の待機の数が、登録中の待機と合わない")?;
            ensure(object.sweep.is_none(), Invariant::WaitOnce, "待機列に詰め残した跡の印が、操作の後に残っている")?;
        }
        Ok(())
    }

    /// # 契約
    /// - 拒む: 期限の列が順でないか、待機・タイマと食い違えば `TimeOrder` の違反 @test(audit_detects_an_unordered_deadline_list)
    /// - 後: 期限の列は (時刻, 登録順) の順で、待機・タイマと一対一 @inv(TIME-1)
    fn audit_time(&self) -> Result<(), Violation> {
        let due = self.due.as_slice();
        // ヒープの順序: どの項目も、親 ((位置 - 1) / 2) より先には来ない。
        let ordered = due.iter().enumerate().skip(1).all(|(at, entry)| at.checked_sub(1).and_then(|below| due.get(below >> 1)).is_some_and(|parent| !entry.before(parent)));
        ensure(ordered, Invariant::TimeOrder, "期限の列が (時刻, 登録順) のヒープの順序でない")?;
        for (place, entry) in due.iter().enumerate() {
            let booking = match entry.what {
                Due::Wait(thread) => self.threads.get(thread).and_then(|t| match &t.run {
                    Run::Blocked(wait) => wait.due,
                    Run::Ready | Run::Running { .. } | Run::Servicing => None,
                }),
                Due::Timer(timer) => self.timers.get(timer).and_then(|t| t.armed).map(|armed| armed.booking),
            };
            let real = booking.is_some_and(|booking| booking.at == entry.at && booking.seq == entry.seq);
            ensure(real, Invariant::TimeOrder, "期限の列に、対応する待機もタイマも無い項目がある")?;
            ensure(entry.seq < self.seq, Invariant::TimeOrder, "期限の登録順が、まだ配っていない番号である")?;
            ensure(booking.is_some_and(|booking| booking.place == place), Invariant::TimeOrder, "期限を持つものが覚えている列の位置が、実際の位置と違う")?;
        }
        let armed = count(self.timers.iter().filter(|(_, timer)| timer.armed.is_some()));
        let waits = count(
            self.threads.iter().filter(|(_, t)| matches!(&t.run, Run::Blocked(wait) if wait.due.is_some())),
        );
        ensure(
            count(self.due.iter()) == armed.saturating_add(waits),
            Invariant::TimeOrder,
            "期限の列の長さが、設定済みのタイマと期限付きの待機の数に一致しない",
        )?;
        for (_, timer) in self.timers.iter() {
            ensure(
                self.processes.contains(timer.process) && self.objects.contains(timer.object),
                Invariant::TimeOrder,
                "タイマが、存在しないプロセスまたは資源を指している",
            )?;
        }
        Ok(())
    }

    /// # 契約
    /// - 後: `backing` の (保持, マッピング, 保留, 運ばれている保持) を状態から数えた数
    fn backing_refs(&self, backing: BackingId) -> (u64, u64, u64, u64) {
        let mut holds = 0u64;
        let mut maps = 0u64;
        let mut limbo = 0u64;
        for (_, process) in self.processes.iter() {
            holds = holds.saturating_add(u64::from(process.backings.count_of(backing)));
            maps = maps.saturating_add(count(process.space.maps.iter().filter(
                |mapping| matches!(mapping.source, MapSource::Backing { backing: mapped, .. } if mapped == backing),
            )));
            limbo = limbo.saturating_add(count(process.space.limbo.iter().filter(|held| **held == backing)));
        }
        let transit: u64 = self
            .channels
            .iter()
            .map(|(_, channel)| count(channel.frames.iter().filter(|frame| frame.carried.map(|carried| carried.parcel) == Some(Parcel::Backing(backing)))))
            .fold(0u64, u64::saturating_add);
        (holds, maps, limbo, transit)
    }

    /// # 契約
    /// - 拒む: `process` のマッピングが揃っていないか、重なるか、幅を超えるか、対応づけのバイト数が食い違えば `MemLayout` の違反 @test(audit_detects_overlapping_mappings) @test(audit_detects_a_wrong_mapped_byte_count)
    /// - 後: マッピングは揃い、重ならず、幅に収まる @inv(MEM-2)
    fn audit_layout(&self, process: ProcessId) -> Result<(), Violation> {
        let Some(process) = self.processes.get(process) else { return Ok(()) };
        let space = &process.space;
        let mut previous: Option<u64> = None;
        for mapping in space.maps.iter() {
            let ordered = mapping.start <= mapping.last && previous.is_none_or(|last| last < mapping.start);
            ensure(ordered, Invariant::MemLayout, "マッピングが昇順でない、または重なっている")?;
            previous = Some(mapping.last);
            let aligned = space.page.divides(mapping.start) && space.page.divides(mapping.last.wrapping_add(1));
            ensure(aligned, Invariant::MemLayout, "マッピングが粒度に揃っていない")?;
            ensure(mapping.last <= space.width.last().get(), Invariant::MemLayout, "マッピングが幅を超えている")?;
            match mapping.source {
                MapSource::Reserved => {
                    ensure(mapping.prot == Prot::NONE, Invariant::MemLayout, "予約だけのマッピングが権限を持っている")?;
                }
                MapSource::Backing { backing, offset } => {
                    let inside = self.backings.get(backing).is_some_and(|entry| {
                        mapping
                            .last
                            .checked_sub(mapping.start)
                            .and_then(|span| offset.get().checked_add(span))
                            .is_some_and(|end| end < entry.len)
                    });
                    ensure(inside, Invariant::MemBackingAlive, "マッピングが、解放済みの実体または実体の外を指している")?;
                    ensure(space.page.divides(offset.get()), Invariant::MemLayout, "実体の中の位置が揃っていない")?;
                }
            }
        }
        ensure(space.backed == space.count_mapped_bytes(), Invariant::MemLayout, "実体つきで対応づけているバイト数が、表と合わない")?;
        ensure(
            count(space.maps.iter()) <= u64::from(self.limits.mappings()),
            Invariant::MemLayout,
            "マッピングの数が上限を超えている",
        )?;
        let once = space.limbo.iter().enumerate().all(|(at, backing)| space.limbo.iter().take(at).all(|held| held != backing));
        ensure(once, Invariant::MemBackingAlive, "保留に、同じ実体が二度入っている")?;
        ensure(
            space.limbo.iter().all(|backing| self.backings.contains(*backing)),
            Invariant::MemBackingAlive,
            "保留が、解放済みの実体を指している",
        )
    }

    /// # 契約
    /// - 拒む: 実体の参照数が食い違うか、保留と古い世代の数が合わなければ `MemBackingAlive` か `MemBarrier` の違反 @test(audit_detects_a_freed_backing_still_mapped) @test(audit_detects_limbo_without_old_runs)
    /// - 後: 使用中の実体は解放されておらず、保留は古い世代の実行が残る間だけある @inv(MEM-1) @inv(MEM-3)
    fn audit_memory(&self) -> Result<(), Violation> {
        for (id, _) in self.processes.iter() {
            self.audit_layout(id)?;
        }
        let mut bytes = 0u64;
        for (id, backing) in self.backings.iter() {
            let (holds, maps, limbo, transit) = self.backing_refs(id);
            let executable = self.code_mappings(id);
            ensure(u64::from(backing.executable) == executable, Invariant::MemBackingAlive, "実体を実行できる権限で見せているマッピングの数が一致しない")?;
            let matches = u64::from(backing.holds) == holds
                && u64::from(backing.maps) == maps
                && u64::from(backing.limbo) == limbo
                && u64::from(backing.transit) == transit;
            ensure(matches, Invariant::MemBackingAlive, "実体の参照の数が一致しない")?;
            ensure(
                holds.saturating_add(maps).saturating_add(limbo).saturating_add(transit) > 0,
                Invariant::MemBackingAlive,
                "参照の無い実体が残っている",
            )?;
            bytes = bytes.saturating_add(backing.len);
        }
        ensure(
            bytes == self.backing_bytes && bytes <= self.limits.backing_bytes(),
            Invariant::MemBackingAlive,
            "実体の合計バイト数が一致しない",
        )
    }

    /// # 契約
    /// - 拒む: 中身・端の保持・運ばれている保持・通知が食い違えば `ChannelKept` の違反 @test(audit_detects_a_channel_out_of_step)
    /// - 後: 通信路の中身は容量に収まり、保持と通知は中身と一致する @inv(IPC-1)
    fn audit_channels(&self) -> Result<(), Violation> {
        let mut bytes = 0u64;
        for (id, channel) in self.channels.iter() {
            let (senders, receivers) = (self.ends_held(id, End::Send), self.ends_held(id, End::Receive));
            ensure(
                u64::from(channel.senders) == senders && u64::from(channel.receivers) == receivers,
                Invariant::ChannelKept,
                "通信路の端の保持数が一致しない",
            )?;
            ensure(
                channel.senders != 0 || channel.receivers != 0,
                Invariant::ChannelKept,
                "端の保持が無い通信路が残っている",
            )?;
            let queued = u64::try_from(channel.bytes.len()).unwrap_or(u64::MAX);
            ensure(
                queued <= channel.capacity && channel.frames.len() <= channel.frame_limit(),
                Invariant::ChannelKept,
                "通信路の中身が容量を超えている",
            )?;
            ensure(channel.framed(), Invariant::ChannelKept, "通信路のメッセージの長さの合計が中身と一致しない")?;
            ensure(
                channel.receivers != 0 || !channel.has_content(),
                Invariant::ChannelKept,
                "受ける端の無い通信路に中身が残っている",
            )?;
            let level = |object: ObjectId| self.objects.get(object).map(|entry| (entry.count(), entry.driven));
            ensure(
                level(channel.readable) == Some((u64::from(channel.readable_now()), true))
                    && level(channel.writable) == Some((u64::from(channel.writable_now()), true)),
                Invariant::ChannelKept,
                "通信路の通知の数が中身と一致しない",
            )?;
            let records = u64::try_from(channel.frame_limit()).unwrap_or(u64::MAX).saturating_mul(ChannelSpec::FRAME_BYTES);
            ensure(channel.footprint == channel.capacity.saturating_add(records), Invariant::ChannelKept, "通信路の記憶域のバイト数が、中身とメッセージの記録の合計と一致しない")?;
            bytes = bytes.saturating_add(channel.footprint);
        }
        ensure(
            bytes == self.channel_bytes && bytes <= self.limits.channel_bytes(),
            Invariant::ChannelKept,
            "通信路が持てるバイト数の合計が一致しない",
        )
    }

    /// # 契約
    /// - 拒む: I/O が無い資源やプロセスを指していれば `IoOnce` などの違反 @test(audit_detects_an_io_pointing_at_nothing)
    /// - 後: I/O は生きている持ち主と資源だけを指す @inv(IO-1)
    fn audit_ios(&self) -> Result<(), Violation> {
        for (_, io) in self.ios.iter() {
            let alive = self.processes.contains(io.process)
                && [io.target, io.notify].into_iter().flatten().all(|object| self.objects.contains(object));
            ensure(alive, Invariant::IoOnce, "I/O が、存在しないプロセスまたは資源を指している")?;
        }
        Ok(())
    }

    /// 予約しているはずの `Effect` の席を状態から数え直す。
    ///
    /// # 契約
    /// - 後: 状態から数え直した、予約しているはずの `Effect` の席の数
    pub(crate) fn expected_promises(&self) -> u64 {
        let processes: u64 = self
            .processes
            .iter()
            .map(|(_, process)| match process.life {
                Life::Alive | Life::Exiting(_) => 2u64,
                Life::Draining(_) => 1,
            })
            .fold(0u64, u64::saturating_add);
        let threads: u64 = self
            .threads
            .iter()
            // 終了の通知と中断の要求の席はいつも持ち、待っている間は待機の結果の席も持つ。中断の要求の
            // 席は、要求をキューへ出しても予約に残る (`Effects`)。
            .map(|(_, thread)| match &thread.run {
                Run::Blocked(_) => 3u64,
                Run::Running { .. } | Run::Ready | Run::Servicing => 2,
            })
            .fold(0u64, u64::saturating_add);
        let ios: u64 =
            self.ios.iter().map(|(_, io)| u64::from(io.state.promises())).fold(0u64, u64::saturating_add);
        processes
            .saturating_add(threads)
            .saturating_add(ios)
            .saturating_add(u64::from(self.objects.len()))
            .saturating_add(u64::from(self.backings.len()))
    }

    /// # 契約
    /// - 拒む: 予約の数が状態から数えた数と違うか、上限を超えていれば `EffectsKept` の違反 @test(audit_detects_a_lost_effect_promise)
    /// - 後: 予約の数は受理した操作が出しうる `Effect` の数と一致する @inv(FX-1)
    fn audit_effects(&self) -> Result<(), Violation> {
        ensure(
            u64::from(self.effects.promised()) == self.expected_promises(),
            Invariant::EffectsKept,
            "Effect の予約数が、状態から数えた数と一致しない",
        )?;
        ensure(self.effects.within_limit(), Invariant::EffectsKept, "Effect のキューと予約が上限を超えている")?;
        self.audit_queued_interrupts()
    }

    /// キューの中の中断の要求を数え直し、どれもいま実行中の実行を指すことを確かめる。
    ///
    /// # 契約
    /// - 拒む: キューの中の中断の要求の数が数えている値と違うか、実行中でない実行・中断を求めていない実行・違う worker を指す要求があれば `EffectsKept` の違反 @test(audit_detects_a_lost_effect_promise)
    /// - 後: キューの中の中断の要求は、どれも中断を求めた実行中の実行を指し、数は数えている値と一致する @inv(FX-1) @inv(RUN-1)
    fn audit_queued_interrupts(&self) -> Result<(), Violation> {
        let mut queued = 0u64;
        for effect in (0..=usize::MAX).map_while(|at| self.effects.peek(at)) {
            let Effect::Interrupt { worker, thread, run } = effect else { continue };
            queued = queued.saturating_add(1);
            let current = self.threads.get(thread).is_some_and(|entry| {
                entry.run_gen == run.get()
                    && matches!(entry.run, Run::Running { worker: lent, interrupted: true, .. } if lent == worker)
            });
            ensure(current, Invariant::EffectsKept, "キューの中の中断の要求が、中断を求めた実行中の実行を指していない")?;
        }
        ensure(
            queued == u64::from(self.effects.interrupts()),
            Invariant::EffectsKept,
            "キューの中の中断の要求の数が、数えている値と一致しない",
        )
    }
}

