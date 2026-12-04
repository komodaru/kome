//! 待機可能な資源。
//!
//! kome が持つのは「数」と、待機が成立したときにその数を消費するかどうかだけである。
//! 手動・自動リセットのイベント、セマフォ、mutex の所有、放棄といった個々の OS の意味は
//! Personality がこの上に定義する。
//!
//! 参照は二種類ある。**保持** (`handles`) はプロセスが持つ参照で、ゲストがハンドルを
//! 閉じれば減る。**固定** (`pins`) は kome 自身の使用中の印で、待機・タイマ・未完了 I/O・
//! 生きているスレッドやプロセスの終了通知が持つ。両方が 0 になったとき初めて破棄する。

use crate::effect::Effect;
use crate::error::{Error, Invariant, Refusal, Resource};
use crate::id::{ObjectId, ProcessId, ThreadId};
use crate::kernel::Kernel;
use crate::process::Metered;
use crate::store::{Queue, TryClone};
use crate::thread::Run;
use crate::wait::WaitMode;

/// 待機が成立したときの扱い。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalMode {
    /// 数を変えない。数が 1 以上の間、すべての待機が成立する。
    Keep,
    /// 成立した待機一つにつき数を 1 減らす。
    Consume,
}

/// 待機可能な資源の定義。
///
/// 上限と最初の数は、一つずつ渡す。下の二つは、渡し方だけが違う。
///
/// ```
/// let _ = kome::SignalSpec::new(kome::SignalMode::Consume, 4).starting_at(1);
/// ```
///
/// ```compile_fail
/// let _ = kome::SignalSpec::new(kome::SignalMode::Consume, 1, 4);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignalSpec {
    mode: SignalMode,
    initial: u64,
    max: u64,
}

impl SignalSpec {
    /// 0 から始まり `max` を超えない数を持つ資源。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 待機の扱いが `mode`、最初の数が 0、上限が `max` の定義 @test(spec_must_be_consistent)
    #[must_use]
    pub const fn new(mode: SignalMode, max: u64) -> SignalSpec {
        SignalSpec { mode, initial: 0, max }
    }

    /// 作った直後の数を `initial` にしたもの。上限と並べて一度に渡す形にしないのは、同じ型の数が
    /// 二つ並ぶと、取り違えてもコンパイルが通るからである。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 最初の数だけを `initial` にした定義 @test(an_initial_count_may_equal_the_maximum)
    #[must_use]
    pub const fn starting_at(self, initial: u64) -> SignalSpec {
        SignalSpec { initial, ..self }
    }

    /// 待機が成立したときに数を減らすか。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 待機が成立したときの扱い @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn mode(&self) -> SignalMode {
        self.mode
    }

    /// 作った直後の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 作った直後の数 @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn initial(&self) -> u64 {
        self.initial
    }

    /// 数の上限。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数の上限 @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn max(&self) -> u64 {
        self.max
    }
}

/// 数の変更。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalOp {
    /// 数を増やす。上限を超えるなら何も変えずに拒否する。
    Add(u64),
    /// 数を置き換える。上限を超える値は拒否する。
    Set(u64),
}

impl TryClone for Object {
    fn try_clone(&self) -> Result<Object, Error> {
        let Object { mode, count, max, handles, pins, driven, waiters, sweep, all_waiters } = self;
        Ok(Object {
            mode: *mode,
            count: *count,
            max: *max,
            handles: *handles,
            pins: *pins,
            driven: *driven,
            waiters: waiters.try_clone()?,
            sweep: *sweep,
            all_waiters: *all_waiters,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Object {
    pub(crate) mode: SignalMode,
    /// 今の数。書き換えは [`Kernel::set_count`] だけ (この型の外からは書けない)。数が 0 と 0 でないの間を移るとき、
    /// 「すべて」の待機が持つ数 0 の対象の数も直すためである (自前レビュー e1d5472 §P2)。
    count: u64,
    pub(crate) max: u64,
    pub(crate) handles: u32,
    pub(crate) pins: u32,
    /// 数を kome が決める資源 (終了の通知、通信路の通知)。外からの [`Kernel::signal`] も、タイマと I/O の通知も受け付けない。
    pub(crate) driven: bool,
    /// この資源を対象に持つ待機中のスレッド。登録順。
    pub(crate) waiters: Queue<ThreadId>,
    /// [`Kernel::settle`] の間だけ: 別の資源の通知で確定した待機が、この資源の待機列に残した跡の数と、
    /// 跡を持つ次の資源。settle が最後にまとめて詰める。操作の外では `None` (監査が確かめる)。
    pub(crate) sweep: Option<Sweep>,
    /// この資源を対象に含む、登録中の「すべて」の待機の数。0 なら、数が 0 と 0 でないの間を移っても待機を見ない
    /// ([`Kernel::set_count`]。自前レビュー e1d5472 §P2)。
    pub(crate) all_waiters: u32,
}

/// 待機列にまとめて詰める跡 ([`Object::sweep`])。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sweep {
    /// 跡 (確定した待機のスレッド) の数。
    pub(crate) stale: u32,
    /// 跡を持つ次の資源。
    pub(crate) next: Option<ObjectId>,
}

impl Object {
    /// 今の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 今の数
    pub(crate) const fn count(&self) -> u64 {
        self.count
    }

    /// 数を直に書き換える。検査が、数と待機の食い違いを検出できることを確かめる試験のための入口。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数が `count` になる (待機は直さない)
    /// - 変える: self.count
    #[cfg(test)]
    pub(crate) fn corrupt_count(&mut self, count: u64) {
        self.count = count;
    }

    /// 作ったプロセスが一つ保持する、数を Personality が決める資源 ([`Kernel::create_object`] だけが作る)。
    ///
    /// 保持と固定の数を引数で受け取らない。kome が数を決める資源 (終了の通知、通信路の通知) を、
    /// 外から数を変えられる形で作る入口を無くすためである (レビュー 38ccff8 §E1)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数が `spec` の最初の数で、保持 1、固定 0、待機者の無い、外から数を変えられる資源
    pub(crate) const fn guest(spec: SignalSpec) -> Object {
        Object { mode: spec.mode, count: spec.initial, max: spec.max, handles: 1, pins: 0, driven: false, waiters: Queue::new(), sweep: None, all_waiters: 0 }
    }

    /// kome が数を決める資源: スレッドとプロセスの終了の通知、通信路の読める・書けるの通知。数は 0 か 1 で、
    /// 待機が成立しても変わらない。作った者 (スレッド、プロセス、通信路) が一つ固定する。`signal` でも、
    /// タイマや I/O の通知先としても数を変えられない ([`Refusal::DrivenObject`])。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数が `on` なら 1、でなければ 0 で、上限 1、固定 1 の、kome が数を決める資源
    pub(crate) const fn driven(on: bool) -> Object {
        Object { mode: SignalMode::Keep, count: if on { 1 } else { 0 }, max: 1, handles: 0, pins: 1, driven: true, waiters: Queue::new(), sweep: None, all_waiters: 0 }
    }

    /// 固定を一つ足す。足してよいかは [`Kernel::can_pin`] で確かめてある。
    ///
    /// # 契約
    /// - 前: `can_pin` が成功した @caller
    /// - 拒む: 固定の数が `u32` を超えれば `Broken(ObjectRefs)` で、何も変えない
    /// - 後: 固定が一つ増える
    /// - 変える: self.pins
    /// - 失敗: 何も変えない
    pub(crate) fn add_pin(&mut self) -> Result<(), Error> {
        self.pins = self.pins.checked_add(1).ok_or(Error::Broken(Invariant::ObjectRefs))?;
        Ok(())
    }

    /// 固定を一つ外し、保持も固定も無くなったか (破棄すべきか) を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 固定の数が 0 なら `Broken(ObjectRefs)` で、何も変えない
    /// - 後: 固定が一つ減る。保持も固定も無くなればちょうど真 @test(a_closed_object_lives_until_its_waiters_leave)
    /// - 変える: self.pins
    /// - 失敗: 何も変えない
    pub(crate) fn drop_pin(&mut self) -> Result<bool, Error> {
        self.drop_pins(1)
    }

    /// 固定を `count` 個外し、保持も固定も無くなったか (破棄すべきか) を返す ([`Kernel::settle`] が、確定した
    /// 待機の固定をまとめて外す)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 固定の数が `count` より少なければ `Broken(ObjectRefs)` で、何も変えない
    /// - 後: 固定が `count` 減る。保持も固定も無くなればちょうど真 @test(a_closed_object_lives_until_its_waiters_leave) @test(a_satisfied_wait_leaves_every_queue_while_blocked_ones_keep_their_order)
    /// - 変える: self.pins
    /// - 失敗: 何も変えない
    pub(crate) fn drop_pins(&mut self, count: u32) -> Result<bool, Error> {
        self.pins = self.pins.checked_sub(count).ok_or(Error::Broken(Invariant::ObjectRefs))?;
        Ok(self.handles == 0 && self.pins == 0)
    }
}

impl Kernel {
    /// 待機可能な資源を作る。`process` が最初の保持者になる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 上限が 0 か最初の数が上限を超えれば `Refused(BadSignalSpec)`。`process` が生きていなければ `Stale`/`Foreign`、終了中なら `Refused`。保持の割り当て・資源の表・`Effect` の席が尽きれば `Exhausted(..)` @test(spec_must_be_consistent) @test(limits_are_refusals)
    /// - 後: `process` が一つ保持する、数が最初の数の新しい資源を返す @test(a_satisfied_wait_does_not_register)
    /// - 変える: self.objects, self.processes, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @test(a_full_effect_queue_refuses_before_accepting) @frame
    /// - 順序: 資源は保持と固定が全て外れたときに一度だけ `ObjectReclaimed` を出して消える @test(a_closed_object_lives_until_its_waiters_leave)
    /// - 不変: 保持の数と保持者の数が一致する @inv(OBJ-1) @inv(FX-1)
    pub fn create_object(&mut self, process: ProcessId, spec: SignalSpec) -> Result<ObjectId, Error> {
        if spec.max == 0 || spec.initial > spec.max {
            return Err(Error::Refused(Refusal::BadSignalSpec));
        }
        let ceiling = self.ceiling(process, Metered::Holdings);
        let owner = self.alive_mut(process)?;
        owner.objects.room_for_new(ceiling)?;
        self.objects.reserve()?;
        self.effects.promise(1)?;
        let object = self.objects.insert_reserved(Object::guest(spec))?;
        let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        owner.objects.add_new(object)?;
        Ok(object)
    }

    /// `process` の保持を一つ増やす。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `object` か `process` が生きていなければ `Stale`/`Foreign`。保持の数が `u32` を超えれば `Refused(HoldOverflow)`。`process` の割り当てが尽きれば `Exhausted(..)`
    /// - 後: `process` の保持と資源の保持の数が一つずつ増える @test(exit_signal_outlives_the_thread_while_someone_holds_it)
    /// - 変える: self.objects, self.processes
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: なし
    /// - 不変: 保持の数と保持者の数が一致する @inv(OBJ-1)
    pub fn retain_object(&mut self, process: ProcessId, object: ObjectId) -> Result<(), Error> {
        let ceiling = self.ceiling(process, Metered::Holdings);
        let handles = self.objects.find(object, &self.lineage)?.handles;
        let handles = handles.checked_add(1).ok_or(Error::Refused(Refusal::HoldOverflow))?;
        let owner = self.alive_mut(process)?;
        owner.objects.add(object, ceiling)?;
        self.objects.get_mut(object).ok_or(Error::Broken(Invariant::ObjectRefs))?.handles = handles;
        Ok(())
    }

    /// `process` の保持を一つ減らす。保持も固定も無くなれば破棄する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `object` か `process` が生きていなければ `Stale`/`Foreign`。`process` が `object` を保持していなければ `Refused`
    /// - 後: 保持が一つ減る。保持も固定も無くなれば資源を破棄し、`ObjectReclaimed` を出す @test(a_closed_object_lives_until_its_waiters_leave)
    /// - 変える: self.objects, self.processes, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 待機者がいる間は固定が残るので、破棄は待機者が去った後になる @test(a_closed_object_lives_until_its_waiters_leave)
    /// - 不変: 使用中の資源を破棄しない @inv(OBJ-1) @inv(FX-1)
    pub fn release_object(&mut self, process: ProcessId, object: ObjectId) -> Result<(), Error> {
        self.objects.find(object, &self.lineage)?;
        let owner = self.processes.find_mut(process, &self.lineage)?;
        owner.objects.sub(object)?;
        self.drop_handle(object)
    }

    /// 数を変更し、成立した待機を登録順に確定する。変更前の数を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `object` か `process` が生きていなければ `Stale`/`Foreign`。`process` が `object` を保持していなければ `Refused(NotHeld)` @test(only_a_holder_may_name_a_resource)。kome が数を決める資源なら `Refused(DrivenObject)`。新しい数が上限を超えれば `Refused(SignalOverflow)` @test(limits_are_refusals)
    /// - 後: 変更前の数を返し、数を変え、成立した待機を登録順に確定する @test(waiters_are_woken_in_registration_order) @test(wait_all_takes_everything_at_once_or_nothing)
    /// - 変える: self.objects, self.threads, self.due, self.effects, self.timers
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 成立した待機は登録順に起きる @test(waiters_are_woken_in_registration_order)
    /// - 不変: 成立した待機を登録したまま残さない @inv(WAIT-2) @inv(WAIT-1)
    pub fn signal(&mut self, process: ProcessId, object: ObjectId, op: SignalOp) -> Result<u64, Error> {
        // 資源の引き当ては一度だけ (表は別の欄なので、プロセスの保持を同時に読める)。
        let entry = self.objects.find_mut(object, &self.lineage)?;
        self.processes.find(process, &self.lineage)?.objects.require(object)?;
        if entry.driven {
            return Err(Error::Refused(Refusal::DrivenObject));
        }
        let previous = entry.count;
        let next = match op {
            SignalOp::Add(amount) => previous.checked_add(amount).filter(|next| *next <= entry.max),
            SignalOp::Set(value) => Some(value).filter(|next| *next <= entry.max),
        };
        self.set_count(object, next.ok_or(Error::Refused(Refusal::SignalOverflow))?)?;
        self.settle(object)?;
        Ok(previous)
    }

    /// 現在の数。読むだけでも、名指したプロセスが保持している資源に限る (自前レビュー e1d5472 §S2)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `object` が生きていなければ `Stale`/`Foreign`、`process` が生きていなければ `Stale`/`Foreign`、`process` が `object` を保持していなければ `Refused(NotHeld)` @test(reading_a_resource_needs_a_hold_like_naming_it)
    /// - 後: 現在の数 @test(a_satisfied_wait_does_not_register)
    /// - 順序: なし
    pub fn signal_count(&self, process: ProcessId, object: ObjectId) -> Result<u64, Error> {
        let entry = self.objects.find(object, &self.lineage)?;
        self.processes.find(process, &self.lineage)?.objects.require(object)?;
        Ok(entry.count)
    }

    /// 現在の数。保持を確かめない ([`crate::Observe`] だけが使う)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `object` が生きていなければ `Stale`/`Foreign`
    /// - 後: 現在の数 @test(reading_a_resource_needs_a_hold_like_naming_it)
    /// - 順序: なし
    pub(crate) fn count_unheld(&self, object: ObjectId) -> Result<u64, Error> {
        Ok(self.objects.find(object, &self.lineage)?.count)
    }

    /// 資源の数を `next` にする。数を書くのはここだけ (lint `unset-targets`)。0 と 0 でないの間を移り、この資源を
    /// 「すべて」で待つ待機があれば、待機列を一度たどって各待機の「数が 0 の対象の数」を直す (自前レビュー e1d5472
    /// §P2)。たどるのは移ったときだけで、手数はこの資源の待機列の長さに比例する。待機を確定はしない (呼んだ側が
    /// 必要なら settle を呼ぶ)。確保しない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `object` が無ければ `Broken(WaitOnce)`。待機列のスレッドが無いか、数が 0 の対象の数が溢れれば `Broken(WaitOnce)`
    /// - 後: 数が `next` になり、この資源を対象に含む登録中の「すべて」の待機の、数が 0 の対象の数が今の数と合う @test(a_waiter_for_all_counts_its_unset_targets) @test(counted_rechecks_wake_exactly_like_full_rechecks)
    /// - 変える: self.objects, self.threads
    /// - 失敗: 変えうる self.objects, self.threads — 待機列のスレッドが食い違えば、それまでの待機を直したまま `Broken` を返す (内部の障害で、状態はもう信用できない)
    /// - 不変: 「すべて」の待機の、数が 0 の対象の数は、対象の今の数と一致する @inv(WAIT-2)
    #[inline(always)]
    pub(crate) fn set_count(&mut self, object: ObjectId, next: u64) -> Result<(), Error> {
        let entry = self.objects.get_mut(object).ok_or(Error::Broken(Invariant::WaitOnce))?;
        let moved = (entry.count != 0) != (next != 0);
        entry.count = next;
        if moved && entry.all_waiters != 0 {
            return self.recount_unset(object, next != 0);
        }
        Ok(())
    }

    /// 数が 0 と 0 でないの間を移った資源の待機列をたどり、「すべて」の待機の数が 0 の対象の数を一つずつ直す
    /// ([`Kernel::set_count`] の続き。通知のたびの手数を増やさないよう、呼ぶ側に展開しない)。
    ///
    /// # 契約
    /// - 前: `object` の数が、`now` なら 0 から 0 でない数へ、でなければ 0 でない数から 0 へ移ったところ
    /// - 拒む: `object` か待機列のスレッドが無いか、数が 0 の対象の数が溢れれば `Broken(WaitOnce)`
    /// - 後: この資源を対象に含む登録中の「すべて」の待機の、数が 0 の対象の数が今の数と合う @test(a_waiter_for_all_counts_its_unset_targets)
    /// - 変える: self.threads
    /// - 失敗: 変えうる self.threads — 待機列のスレッドが食い違えば、それまでの待機を直したまま `Broken` を返す (内部の障害で、状態はもう信用できない)
    /// - 不変: 「すべて」の待機の、数が 0 の対象の数は、対象の今の数と一致する @inv(WAIT-2)
    #[cold]
    #[inline(never)]
    fn recount_unset(&mut self, object: ObjectId, now: bool) -> Result<(), Error> {
        let Kernel { objects, threads, .. } = self;
        let entry = objects.get(object).ok_or(Error::Broken(Invariant::WaitOnce))?;
        // 待機列には、待機中のスレッドが一度ずつと、settle の途中なら確定した待機の跡 (もう待機中でない) がある。
        for waiter in entry.waiters.iter() {
            let thread = threads.get_mut(*waiter).ok_or(Error::Broken(Invariant::WaitOnce))?;
            if let Run::Blocked(wait) = &mut thread.run
                && wait.mode == WaitMode::All
            {
                let unset = if now { wait.unset.checked_sub(1) } else { wait.unset.checked_add(1) };
                wait.unset = unset.ok_or(Error::Broken(Invariant::WaitOnce))?;
            }
        }
        Ok(())
    }

    /// 数を 1 増やす (上限で止まる)。kome 自身の通知 (タイマ、I/O、終了) に使う。
    ///
    /// # 契約
    /// - 前: `object` は生きている (kome 自身の通知先として固定してある)
    /// - 拒む: `object` が無ければ `Broken(ObjectRefs)`。待機の確定で内部の食い違いがあれば `Broken(..)`
    /// - 後: 数が 1 増え (上限で止まる)、成立した待機を登録順に確定する
    /// - 変える: self.objects, self.threads, self.due, self.effects, self.timers
    /// - 失敗: 何も変えない
    /// - 不変: 成立した待機を登録したまま残さない @inv(WAIT-2)
    pub(crate) fn raise(&mut self, object: ObjectId) -> Result<(), Error> {
        let entry = self.objects.get(object).ok_or(Error::Broken(Invariant::ObjectRefs))?;
        self.set_count(object, entry.count.saturating_add(1).min(entry.max))?;
        self.settle(object)
    }

    /// `extra` 個の固定を追加できるか。受理前の検査。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `object` が生きていなければ `Stale`/`Foreign`。固定の数が `u32` を超えるなら `Exhausted(Pins)`
    /// - 後: `extra` 個の固定を足せる
    pub(crate) fn can_pin(&self, process: ProcessId, object: ObjectId, extra: u32) -> Result<(), Error> {
        let entry = self.objects.find(object, &self.lineage)?;
        self.processes.find(process, &self.lineage)?.objects.require(object)?;
        entry.pins.checked_add(extra).map(|_| ()).ok_or(Error::Exhausted(Resource::Pins))
    }

    /// `process` が持つ `object` の保持の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` か `object` が生きていなければ `Stale`/`Foreign`
    /// - 後: `process` が持つ `object` の保持の数 (持っていなければ 0) @test(only_a_holder_may_name_a_resource)
    /// - 順序: なし
    pub fn object_holds(&self, process: ProcessId, object: ObjectId) -> Result<u32, Error> {
        self.objects.find(object, &self.lineage)?;
        Ok(self.processes.find(process, &self.lineage)?.objects.count_of(object))
    }

    /// kome が数を増やす通知先 (タイマ、I/O) として、`extra` 個の固定を追加できるか。
    /// 数を kome が決める資源 (終了の通知、通信路の通知) は、通知先にできない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `object` が生きていなければ `Stale`/`Foreign`。kome が数を決める資源なら `Refused(DrivenObject)`。固定の数が `u32` を超えるなら `Exhausted(Pins)`
    /// - 後: `object` を kome が数を増やす通知先にでき、`extra` 個の固定を足せる
    pub(crate) fn can_notify(&self, process: ProcessId, object: ObjectId, extra: u32) -> Result<(), Error> {
        if self.objects.find(object, &self.lineage)?.driven {
            return Err(Error::Refused(Refusal::DrivenObject));
        }
        self.can_pin(process, object, extra)
    }

    /// 固定を一つ追加する。[`Kernel::can_pin`] で確かめた後に呼ぶ。
    ///
    /// # 契約
    /// - 前: `can_pin(object, 1)` が成功した
    /// - 拒む: `object` が無いか固定の数が `u32` を超えれば `Broken(ObjectRefs)`
    /// - 後: 固定が一つ増える
    /// - 変える: self.objects
    /// - 失敗: 何も変えない
    /// - 不変: 固定の数と固定している者の数が一致する @inv(OBJ-1)
    pub(crate) fn pin(&mut self, object: ObjectId) -> Result<(), Error> {
        self.objects.get_mut(object).ok_or(Error::Broken(Invariant::ObjectRefs))?.add_pin()
    }

    /// 固定を一つ外す。保持も固定も無くなれば破棄する。
    ///
    /// # 契約
    /// - 前: `object` を固定している者が一つ外す
    /// - 拒む: `object` が無いか固定が無ければ `Broken(ObjectRefs)`。破棄で内部の食い違いがあれば `Broken(..)`
    /// - 後: 固定が一つ減る。保持も固定も無くなれば破棄し、`ObjectReclaimed` を出す
    /// - 変える: self.objects, self.effects
    /// - 失敗: 何も変えない
    /// - 不変: 固定の数と固定している者の数が一致する @inv(OBJ-1)
    pub(crate) fn unpin(&mut self, object: ObjectId) -> Result<(), Error> {
        if self.objects.get_mut(object).ok_or(Error::Broken(Invariant::ObjectRefs))?.drop_pin()? {
            self.reclaim_object(object)?;
        }
        Ok(())
    }

    /// 待機していたスレッドを資源の待機列から外し、待機の固定を外す。保持も固定も無くなれば破棄する。
    /// 待機列から外すのと固定を外すのを、資源の一度の引き当てで済ませる。
    ///
    /// # 契約
    /// - 前: `thread` は `object` を対象にした待機を一つ持っている
    /// - 拒む: `object` が無いか待機列に `thread` が無ければ `Broken(WaitOnce)`、固定の数が 0 なら `Broken(ObjectRefs)`
    /// - 後: 待機列から `thread` が一つ外れ、固定が一つ減る。保持も固定も無くなれば資源を破棄し `ObjectReclaimed` を出す @test(a_closed_object_lives_until_its_waiters_leave)
    /// - 変える: self.objects, self.effects
    /// - 失敗: 変えうる self.objects — 待機列から外した後に固定の数が食い違えば、外したまま `Broken` を返す (内部の障害で、状態はもう信用できない)
    /// - 不変: 待機列と待機の対象は一致し、固定の数と固定している者の数が一致する @inv(WAIT-1) @inv(OBJ-1)
    pub(crate) fn leave_wait(&mut self, object: ObjectId, thread: ThreadId) -> Result<(), Error> {
        let entry = self.objects.get_mut(object).ok_or(Error::Broken(Invariant::WaitOnce))?;
        entry.waiters.remove_first(|waiter| *waiter == thread).ok_or(Error::Broken(Invariant::WaitOnce))?;
        if entry.drop_pin()? {
            self.reclaim_object(object)?;
        }
        Ok(())
    }

    /// 保持を一つ外す。プロセス側の記録は呼び出し側が既に減らしている。
    ///
    /// # 契約
    /// - 前: プロセス側の保持の記録は呼ぶ側が既に減らしてある
    /// - 拒む: `object` が無いか保持が無ければ `Broken(ObjectRefs)`。破棄で内部の食い違いがあれば `Broken(..)`
    /// - 後: 保持が一つ減る。保持も固定も無くなれば破棄し、`ObjectReclaimed` を出す
    /// - 変える: self.objects, self.effects
    /// - 失敗: 何も変えない
    /// - 不変: 保持の数と保持者の数が一致する @inv(OBJ-1)
    pub(crate) fn drop_handle(&mut self, object: ObjectId) -> Result<(), Error> {
        let entry = self.objects.get_mut(object).ok_or(Error::Broken(Invariant::ObjectRefs))?;
        entry.handles = entry.handles.checked_sub(1).ok_or(Error::Broken(Invariant::ObjectRefs))?;
        if entry.handles == 0 && entry.pins == 0 {
            self.reclaim_object(object)?;
        }
        Ok(())
    }

    /// 保持も固定も無くなった資源を破棄する。呼ぶ側は、保持か固定を外した同じ引き当てで、どちらも
    /// 無くなったことを見てから呼ぶ (もう一度の引き当てで判定し直さない)。
    ///
    /// # 契約
    /// - 前: `object` の保持も固定も 0 である @caller
    /// - 拒む: `object` が無ければ `Broken(ObjectRefs)`。保持か固定が残っていれば `Broken(ObjectRefs)` (前の条件が破れた)。待機者が残っていれば `Broken(WaitOnce)`。`Effect` の席が予約されていなければ `Broken(EffectsKept)`
    /// - 後: 資源を破棄して `ObjectReclaimed` を出す
    /// - 変える: self.objects, self.effects
    /// - 失敗: 何も変えない
    /// - 不変: 使用中の資源を破棄しない @inv(OBJ-1) @inv(FX-1)
    pub(crate) fn reclaim_object(&mut self, object: ObjectId) -> Result<(), Error> {
        let entry = self.objects.get(object).ok_or(Error::Broken(Invariant::ObjectRefs))?;
        if entry.handles != 0 || entry.pins != 0 {
            return Err(Error::Broken(Invariant::ObjectRefs));
        }
        if !entry.waiters.is_empty() {
            return Err(Error::Broken(Invariant::WaitOnce));
        }
        self.objects.remove(object).ok_or(Error::Broken(Invariant::ObjectRefs))?;
        self.effects.emit(Effect::ObjectReclaimed { object })
    }
}
