//! 型付き ID と、世代を持つ表。
//!
//! 内部 ID はスロット番号と世代番号を持つ。種類は型引数で区別するので、プロセスの ID を
//! スレッドの ID として渡すとコンパイルできない。スロットを再利用するたびに世代を進め、
//! 古い ID が新しい資源を指さないようにする (台帳 ID-1)。世代が表現の上限に達した
//! スロットは退役させ、二度と再利用しない。
//!
//! ID は発行元の実行インスタンスも持つ。別の `Kernel` が発行した ID は、スロットと世代が
//! たまたま一致しても資源を指さず、[`Error::Foreign`] になる。写しから復元した状態は、
//! 復元元が写しの時点までに発行した ID を引き継ぐ (資源を発行元ごと写すため)。復元の後に
//! 復元元が発行した ID は、復元先の資源を指さない。
//!
//! ゲストの HANDLE や fd の数値は Personality の表が内部 ID へ対応づける。ゲスト OS が
//! 許す数値の再利用と、ここでの世代管理は別の契約である。
//!
//! 種類の違う ID は代入できない。下の二つは型名だけが違う。
//!
//! ```
//! fn f(process: kome::ProcessId) { let _same: kome::ProcessId = process; }
//! ```
//!
//! ```compile_fail
//! fn f(process: kome::ProcessId) { let _thread: kome::ThreadId = process; }
//! ```
//!
//! ```compile_fail
//! // ID を数値から作る入口は無い。
//! let _ = kome::ThreadId { slot: 0, generation: 1 };
//! ```

use crate::save::{LoadError, Persist, Restore, Writer, persist_record, record, variant};
use core::fmt;
use core::marker::PhantomData;
use core::num::NonZeroU32;

use crate::error::{Error, Resource};
use crate::kernel::InstanceId;
use crate::store::{List, TryClone};

mod sealed {
    pub trait Sealed {}
}

/// ID の種類。kome の外では実装できない。
pub trait Kind: sealed::Sealed {
    /// 種類の名前。
    const TAG: Tag;
    /// この種類の表が満杯のときに報告する資源。
    const RESOURCE: Resource;
}

/// ID の種類の名前。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tag {
    /// プロセス。
    Process,
    /// スレッド。
    Thread,
    /// 待機可能な資源。
    Object,
    /// メモリの実体。
    Backing,
    /// タイマ。
    Timer,
    /// I/O 要求。
    Io,
    /// 通信路。
    Channel,
}

/// ID の種類を表す型。値は持たない。
pub mod kind {
    use super::{Kind, Resource, Tag, sealed};

    macro_rules! kinds {
        ($($(#[$doc:meta])* $name:ident => $resource:ident;)*) => {$(
            $(#[$doc])*
            #[derive(Clone, Copy, Debug, PartialEq, Eq)]
            pub enum $name {}
            impl sealed::Sealed for $name {}
            impl Kind for $name {
                const TAG: Tag = Tag::$name;
                const RESOURCE: Resource = Resource::$resource;
            }
        )*};
    }

    kinds! {
        /// プロセス。
        Process => Processes;
        /// スレッド。
        Thread => Threads;
        /// 待機可能な資源。
        Object => Objects;
        /// メモリの実体。
        Backing => Backings;
        /// タイマ。
        Timer => Timers;
        /// I/O 要求。
        Io => Ios;
        /// 通信路。
        Channel => Channels;
    }
}

/// プロセスの ID。
pub type ProcessId = Id<kind::Process>;
/// スレッドの ID。
pub type ThreadId = Id<kind::Thread>;
/// 待機可能な資源の ID。
pub type ObjectId = Id<kind::Object>;
/// メモリの実体の ID。
pub type BackingId = Id<kind::Backing>;
/// タイマの ID。
pub type TimerId = Id<kind::Timer>;
/// I/O 要求の ID。
pub type IoId = Id<kind::Io>;
/// 通信路の ID。
pub type ChannelId = Id<kind::Channel>;

/// 種類 `K` の資源を指す ID。
pub struct Id<K: Kind> {
    slot: u32,
    generation: NonZeroU32,
    issuer: InstanceId,
    kind: PhantomData<fn() -> K>,
}

impl<K: Kind> Id<K> {
    /// ホストの保存に書いた三つの値から、書いた ID に戻す。
    ///
    /// ホストの状態は kome の ID を持つので、[`Kernel::save`](crate::Kernel::save) と一緒に保存するときに使う。
    /// 発行されていない値から作った ID は、どの操作も `Stale` か `Foreign` で拒む。
    ///
    /// # 契約
    /// - 前: 三つの値は、同じ種類の一つの ID の `slot`・`generation`・`issuer` である @caller
    /// - 後: 書いた ID と等しい @test(a_host_keeps_its_ids_across_a_save)
    #[must_use]
    pub const fn saved(slot: u32, generation: NonZeroU32, issuer: InstanceId) -> Id<K> {
        Id { slot, generation, issuer, kind: PhantomData }
    }

    /// スロット番号。記録と診断と保存のための値。
    ///
    /// # 契約
    /// - 後: 資源のスロット番号 @test(a_resource_id_from_another_kernel_is_foreign)
    #[must_use]
    pub const fn slot(self) -> u32 {
        self.slot
    }

    /// 世代番号。記録と診断と保存のための値。
    ///
    /// # 契約
    /// - 後: 世代番号 (0 にならない) @test(a_resource_id_from_another_kernel_is_foreign)
    #[must_use]
    pub const fn generation(self) -> u32 {
        self.generation.get()
    }

    /// この ID を発行した実行インスタンス。
    ///
    /// # 契約
    /// - 後: この ID を発行した実行インスタンス @test(a_restored_state_keeps_the_ids_issued_before_the_snapshot_only)
    #[must_use]
    pub const fn issuer(self) -> InstanceId {
        self.issuer
    }
}

impl<K: Kind> Clone for Id<K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<K: Kind> Copy for Id<K> {}
impl<K: Kind> PartialEq for Id<K> {
    fn eq(&self, other: &Self) -> bool {
        self.slot == other.slot && self.generation == other.generation && self.issuer == other.issuer
    }
}
impl<K: Kind> Eq for Id<K> {}
impl<K: Kind> PartialOrd for Id<K> {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl<K: Kind> Ord for Id<K> {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        (self.slot, self.generation, self.issuer.get()).cmp(&(other.slot, other.generation, other.issuer.get()))
    }
}
impl<K: Kind> fmt::Debug for Id<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}#{}.{}@{}", K::TAG, self.slot, self.generation, self.issuer.get())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Entry<T> {
    Live(T),
    Free,
    /// 世代を使い切った。二度と使わない。
    Retired,
}

#[derive(Debug, PartialEq, Eq)]
struct Slot<T> {
    generation: NonZeroU32,
    /// いまの世代の資源を発行した実行インスタンス。
    issuer: InstanceId,
    cell: Entry<T>,
}

impl<T: TryClone> TryClone for Slot<T> {
    fn try_clone(&self) -> Result<Slot<T>, Error> {
        let cell = match &self.cell {
            Entry::Live(value) => Entry::Live(value.try_clone()?),
            Entry::Free => Entry::Free,
            Entry::Retired => Entry::Retired,
        };
        Ok(Slot { generation: self.generation, issuer: self.issuer, cell })
    }
}

impl<K: Kind> TryClone for Id<K> {
    fn try_clone(&self) -> Result<Id<K>, Error> {
        Ok(*self)
    }
}

impl<K: Kind, T: TryClone> TryClone for Arena<K, T> {
    fn try_clone(&self) -> Result<Arena<K, T>, Error> {
        let Arena { slots, free, live, limit, first_generation, issuer, kind } = self;
        Ok(Arena {
            slots: slots.try_clone()?,
            free: free.try_clone()?,
            issuer: *issuer,
            live: *live,
            limit: *limit,
            first_generation: *first_generation,
            kind: *kind,
        })
    }
}

/// 実行インスタンスと、復元元をさかのぼった祖先の列。ID の発行元がこの系列にあるかを判定する。
/// 保存から読んだ表の中身。[`Arena::assemble`] が表にする。
pub(crate) struct SavedArena<T> {
    slots: List<Slot<T>>,
    free: List<u32>,
}

/// 上限、発行元、生きている数は書かない。
impl<K: Kind, T: Persist> Persist for Arena<K, T> {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        let Arena { slots, free, live: _, limit: _, first_generation: _, issuer: _, kind: _ } = self;
        out.field(1, slots)?;
        out.field(2, free)
    }
}

impl<T: Restore> Restore for SavedArena<T> {
    fn load(input: &[u8]) -> Result<SavedArena<T>, LoadError> {
        let [slots, free] = record(input, [1, 2])?;
        Ok(SavedArena { slots: Restore::load(slots)?, free: Restore::load(free)? })
    }
}

impl<T: Persist> Persist for Slot<T> {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        let Slot { generation, issuer, cell } = self;
        out.field(1, generation)?;
        out.field(2, issuer)?;
        out.field(3, cell)
    }
}

impl<T: Restore> Restore for Slot<T> {
    fn load(input: &[u8]) -> Result<Slot<T>, LoadError> {
        let [generation, issuer, cell] = record(input, [1, 2, 3])?;
        Ok(Slot { generation: Restore::load(generation)?, issuer: Restore::load(issuer)?, cell: Restore::load(cell)? })
    }
}

impl<T: Persist> Persist for Entry<T> {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        match self {
            Entry::Live(value) => out.field(1, value),
            Entry::Free => out.field(2, &None::<u32>),
            Entry::Retired => out.field(3, &None::<u32>),
        }
    }
}

impl<T: Restore> Restore for Entry<T> {
    fn load(input: &[u8]) -> Result<Entry<T>, LoadError> {
        match variant(input)? {
            (1, value) => T::load(value).map(Entry::Live),
            (2, []) => Ok(Entry::Free),
            (3, []) => Ok(Entry::Retired),
            (2 | 3, [..]) => Err(LoadError::Malformed),
            (0 | 4..=u64::MAX, [..]) => Err(LoadError::Newer),
        }
    }
}

impl<K: Kind> Persist for Id<K> {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        let Id { slot, generation, issuer, kind: _ } = self;
        out.field(1, slot)?;
        out.field(2, generation)?;
        out.field(3, issuer)
    }
}

impl<K: Kind> Restore for Id<K> {
    fn load(input: &[u8]) -> Result<Id<K>, LoadError> {
        let [slot, generation, issuer] = record(input, [1, 2, 3])?;
        Ok(Id { slot: Restore::load(slot)?, generation: Restore::load(generation)?, issuer: Restore::load(issuer)?, kind: PhantomData })
    }
}

persist_record!(Lineage { 1 => instance, 2 => ancestors });

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Lineage {
    instance: InstanceId,
    /// 復元元の実行インスタンス。古い順。
    ancestors: List<InstanceId>,
}

impl Lineage {
    /// # 契約
    /// - 後: 祖先の無い、実行インスタンス `instance` の系列
    pub(crate) const fn new(instance: InstanceId) -> Lineage {
        Lineage { instance, ancestors: List::new() }
    }

    /// # 契約
    /// - 後: この系列の実行インスタンス
    pub(crate) const fn instance(&self) -> InstanceId {
        self.instance
    }

    /// この系列を引き継ぐ、実行インスタンス `instance` の系列。
    ///
    /// # 契約
    /// - 前: `instance` はこの系列に含まれない (呼ぶ側の `Snapshot::restore` が確かめる)
    /// - 拒む: 祖先の列を確保できなければ `Exhausted(HostMemory)`
    /// - 後: 実行インスタンスが `instance` で、祖先がこの系列の祖先と実行インスタンスを古い順に並べた系列
    pub(crate) fn succeeded_by(&self, instance: InstanceId) -> Result<Lineage, Error> {
        let mut ancestors = List::new();
        ancestors.reserve_total(self.ancestors.len().saturating_add(1))?;
        for ancestor in self.ancestors.iter() {
            ancestors.push(*ancestor)?;
        }
        ancestors.push(self.instance)?;
        Ok(Lineage { instance, ancestors })
    }

    /// 同じ系列の写し。
    ///
    /// # 契約
    /// - 拒む: 祖先の列を写せなければ `Exhausted(HostMemory)`
    /// - 後: この系列と等しい写し
    pub(crate) fn same(&self) -> Result<Lineage, Error> {
        Ok(Lineage { instance: self.instance, ancestors: self.ancestors.try_clone()? })
    }

    /// `issuer` が、この実行インスタンスか、その祖先か。
    ///
    /// # 契約
    /// - 後: `issuer` がこの実行インスタンスか祖先のときちょうど真
    pub(crate) fn includes(&self, issuer: InstanceId) -> bool {
        issuer == self.instance || self.ancestors.iter().any(|ancestor| *ancestor == issuer)
    }

    /// 表に無かった ID の失敗。発行元がこの系列なら、解放済みの古い ID である。
    /// そうでなければ、別の実行インスタンスの ID である。
    ///
    /// # 契約
    /// - 前: `id` は表に無かった
    /// - 後: 発行元がこの系列なら `Stale(K::TAG)`、そうでなければ `Foreign`
    pub(crate) fn missing<K: Kind>(&self, id: Id<K>) -> Error {
        if self.includes(id.issuer) { Error::Stale(K::TAG) } else { Error::Foreign }
    }
}

/// 世代を持つ表。
#[derive(Debug)]
#[cfg_attr(flux, flux::refined_by(live: int, limit: int))]
#[cfg_attr(flux, flux::invariant(live <= limit))]
pub(crate) struct Arena<K: Kind, T> {
    slots: List<Slot<T>>,
    /// 再利用できるスロット。後入れ先出し。容量は常に `slots` の長さ以上を確保してある。
    free: List<u32>,
    #[cfg_attr(flux, flux::field(u32[live]))]
    live: u32,
    #[cfg_attr(flux, flux::field({u32[limit] | live <= limit}))]
    limit: u32,
    first_generation: NonZeroU32,
    /// これから作る資源の発行元。
    issuer: InstanceId,
    kind: PhantomData<fn() -> K>,
}

impl<K: Kind, T: PartialEq> PartialEq for Arena<K, T> {
    fn eq(&self, other: &Self) -> bool {
        self.slots == other.slots
            && self.free == other.free
            && self.live == other.live
            && self.limit == other.limit
            && self.issuer == other.issuer
    }
}
impl<K: Kind, T: Eq> Eq for Arena<K, T> {}

impl<K: Kind, T> Arena<K, T> {
    /// # 契約
    /// - 後: 空で、上限が `limit`、発行元が `issuer` の表 @flux
    #[cfg_attr(flux, flux::spec(fn(issuer: InstanceId, limit: u32) -> Arena<K, T>[0, limit]))]
    pub(crate) const fn new(issuer: InstanceId, limit: u32) -> Arena<K, T> {
        Arena::starting_at(issuer, limit, NonZeroU32::MIN)
    }

    /// 新しいスロットの最初の世代を指定して作る。世代の使い切りを試験・証明するための入口。
    ///
    /// # 契約
    /// - 後: 空で、上限が `limit`、新しいスロットの最初の世代が `first_generation` の表 @flux
    #[cfg_attr(flux, flux::spec(fn(issuer: InstanceId, limit: u32, first_generation: NonZeroU32) -> Arena<K, T>[0, limit]))]
    pub(crate) const fn starting_at(issuer: InstanceId, limit: u32, first_generation: NonZeroU32) -> Arena<K, T> {
        Arena { slots: List::new(), free: List::new(), live: 0, limit, first_generation, issuer, kind: PhantomData }
    }

    /// これから作る資源の発行元を変える。写しを別の実行インスタンスとして復元するときに使う。
    /// 既にある資源の発行元は変えない (それらの ID は復元の前に配られている)。
    ///
    /// # 契約
    /// - 後: これから作る資源の発行元が `issuer`。既にある資源の発行元は変わらない
    /// - 変える: self.issuer
    pub(crate) const fn reissue(&mut self, issuer: InstanceId) {
        self.issuer = issuer;
    }

    /// # 契約
    /// - 後: 生きている資源の数 (上限以下) @flux
    #[cfg_attr(flux, flux::spec(fn(&Arena<K, T>[@arena]) -> u32[arena.live]))]
    pub(crate) fn len(&self) -> u32 {
        self.live
    }

    /// 次の [`Arena::insert`] が成功することを保証する。
    ///
    /// # 契約
    /// - 拒む: 上限に達していれば `Exhausted(K::RESOURCE)`、スロット番号が尽きていれば `Exhausted(Identifiers)`、確保に失敗すれば `Exhausted(HostMemory)`
    /// - 後: 次の `insert` が成功する @flux
    /// - 変える: self.slots, self.free @capacity
    /// - 失敗: 変えうる self.slots — 確保済みの容量だけが増え、要素も比較される状態も変わらない
    #[cfg_attr(flux, flux::spec(fn(self: &mut Arena<K, T>[@arena]) -> Result<(), Error>{ok: ok => arena.live < arena.limit}))]
    pub(crate) fn reserve(&mut self) -> Result<(), Error> {
        if self.live >= self.limit {
            return Err(Error::Exhausted(K::RESOURCE));
        }
        if self.free.is_empty() {
            if u32::try_from(self.slots.len()).is_err() {
                return Err(Error::Exhausted(Resource::Identifiers));
            }
            self.slots.reserve(1)?;
            self.free.reserve_total(self.slots.len().saturating_add(1))?;
        }
        Ok(())
    }

    /// 続く `count` 回の [`Arena::insert`] が成功することを保証する。
    ///
    /// # 契約
    /// - 拒む: 生きている数と `count` の和が上限を超えれば `Exhausted(K::RESOURCE)`、スロット番号が足りなければ `Exhausted(Identifiers)`、確保に失敗すれば `Exhausted(HostMemory)`
    /// - 後: 続く `count` 回の `insert` が成功する @flux
    /// - 変える: self.slots, self.free @capacity
    /// - 失敗: 変えうる self.slots — 確保済みの容量だけが増え、要素も比較される状態も変わらない
    #[cfg_attr(flux, flux::spec(fn(self: &mut Arena<K, T>[@arena], count: u32) -> Result<(), Error>{ok: ok => arena.live + count <= arena.limit}))]
    pub(crate) fn reserve_many(&mut self, count: u32) -> Result<(), Error> {
        match self.live.checked_add(count) {
            Some(after) if after <= self.limit => {}
            Some(_) | None => return Err(Error::Exhausted(K::RESOURCE)),
        }
        let fresh = usize::try_from(count).unwrap_or(usize::MAX).saturating_sub(self.free.len());
        let total = self.slots.len().checked_add(fresh).filter(|total| u32::try_from(*total).is_ok());
        let total = total.ok_or(Error::Exhausted(Resource::Identifiers))?;
        self.slots.reserve(fresh)?;
        self.free.reserve_total(total)
    }

    /// # 契約
    /// - 拒む: `reserve` と同じ条件で `Exhausted(..)`。空きスロットの列が実在しないスロットを指していれば `Broken(IdFresh)`
    /// - 後: `value` を指す新しい ID を返し、生きている数が一つ増える。返した ID の世代は、そのスロットのどの古い ID とも違う @flux @kani(a_removed_id_never_resolves_again)
    /// - 変える: self.slots, self.free, self.live
    /// - 失敗: 変えうる self.slots, self.free — `Exhausted` のときは容量だけが増える。`Broken` は空きスロットの列が壊れているときだけで、そのとき取り出した空きを失う
    /// - 不変: 古い ID が新しい資源を指さない @inv(ID-1)
    #[cfg_attr(flux, flux::spec(fn(self: &strg Arena<K, T>[@arena], value: T) -> Result<Id<K>, Error>[#ok] ensures self: Arena<K, T>[if ok { arena.live + 1 } else { arena.live }, arena.limit]))]
    pub(crate) fn insert(&mut self, value: T) -> Result<Id<K>, Error> {
        self.reserve()?;
        let id = match self.free.pop() {
            Some(slot) => {
                let entry = usize::try_from(slot).ok().and_then(|at| self.slots.get_mut(at));
                let Some(entry) = entry else {
                    return Err(Error::Broken(crate::error::Invariant::IdFresh));
                };
                entry.cell = Entry::Live(value);
                entry.issuer = self.issuer;
                Id { slot, generation: entry.generation, issuer: self.issuer, kind: PhantomData }
            }
            None => {
                let slot =
                    u32::try_from(self.slots.len()).map_err(|_| Error::Exhausted(Resource::Identifiers))?;
                self.slots.push(Slot { generation: self.first_generation, issuer: self.issuer, cell: Entry::Live(value) })?;
                Id { slot, generation: self.first_generation, issuer: self.issuer, kind: PhantomData }
            }
        };
        self.live = self.live.saturating_add(1);
        Ok(id)
    }

    /// 確保なしで、次の [`Arena::insert`] が入れる場所があるか。上限は見ない: 上限に達していれば、続く `insert`
    /// が `Exhausted` で拒み、[`Arena::insert_reserved`] はそれを `Broken` にする (ここで上限も見ると、同じ判定が
    /// 二か所に分かれ、片方を誤っても結果が変わらない。自前レビュー 282563c の週次の変異試験)。
    ///
    /// # 契約
    /// - 後: 空きのスロットがあるか、確保なしで新しいスロットとその空きの列の場所を足せるときちょうど真 @test(an_insert_into_a_reserved_place_never_fails_but_an_unreserved_one_is_broken) @test(a_reserved_place_needs_both_a_slot_and_room_in_the_free_list)
    fn has_room(&self) -> bool {
        let fresh = self.slots.len() < self.slots.capacity()
            && u32::try_from(self.slots.len()).is_ok()
            && self.free.capacity() > self.slots.len();
        !self.free.is_empty() || fresh
    }

    /// 前もって [`Arena::reserve`] か [`Arena::reserve_many`] で取った場所へ入れる。取った場所があれば失敗しない
    /// (確保もしない) ので、作る操作は、予約の後の挿入で失敗しない (レビュー e1a4c2c §2.7)。
    ///
    /// # 契約
    /// - 拒む: 場所を取っていなければ、何も変えずに `Broken(IdFresh)`。空きスロットの列が実在しないスロットを指していれば `Broken(IdFresh)` @test(an_insert_into_a_reserved_place_never_fails_but_an_unreserved_one_is_broken)
    /// - 後: [`Arena::insert`] と同じ。確保しない @test(an_insert_into_a_reserved_place_never_fails_but_an_unreserved_one_is_broken)
    /// - 変える: self.slots, self.free, self.live
    /// - 失敗: 変えうる self.free — 空きスロットの列が壊れているとき (`Broken`) だけ、取り出した空きを失う
    /// - 不変: 古い ID が新しい資源を指さない @inv(ID-1)
    pub(crate) fn insert_reserved(&mut self, value: T) -> Result<Id<K>, Error> {
        if !self.has_room() {
            return Err(Error::Broken(crate::error::Invariant::IdFresh));
        }
        self.insert(value).map_err(|_| Error::Broken(crate::error::Invariant::IdFresh))
    }

    /// Flux が誤りを見つけることを確かめるための、わざと誤った定義。`scripts/ci/flux.sh` だけが有効にする。
    #[cfg(flux_broken)]
    #[cfg_attr(flux, flux::spec(fn(self: &strg Arena<K, T>[@arena], value: T) -> Result<Id<K>, Error> ensures self: Arena<K, T>[arena.live + 1, arena.limit]))]
    fn flux_broken_insert(&mut self, value: T) -> Result<Id<K>, Error> {
        self.insert(value)
    }

    /// # 契約
    /// - 拒む: スロットが無いか、世代か発行元が違えば `None`
    /// - 後: `id` のスロット (資源が生きているとは限らない)
    fn slot(&self, id: Id<K>) -> Option<&Slot<T>> {
        let slot = self.slots.get(usize::try_from(id.slot).ok()?)?;
        (slot.generation == id.generation && slot.issuer == id.issuer).then_some(slot)
    }

    /// 公開の操作が受け取った ID を引く。無ければ、発行元がこの系列かどうかで
    /// [`Error::Stale`] と [`Error::Foreign`] に分ける。
    ///
    /// # 契約
    /// - 拒む: `id` が生きている資源を指さなければ、発行元がこの系列なら `Stale`、そうでなければ `Foreign`
    /// - 後: `id` の資源への参照
    pub(crate) fn find<'a>(&'a self, id: Id<K>, lineage: &Lineage) -> Result<&'a T, Error> {
        self.get(id).ok_or_else(|| lineage.missing(id))
    }

    /// [`Arena::find`] の、書き換えられる版。
    ///
    /// # 契約
    /// - 拒む: `id` が生きている資源を指さなければ、発行元がこの系列なら `Stale`、そうでなければ `Foreign`
    /// - 後: `id` の資源への書き換えられる参照。生きている資源の集まりは変えない
    /// - 変える: self.slots
    /// - 失敗: 何も変えない
    pub(crate) fn find_mut<'a>(&'a mut self, id: Id<K>, lineage: &Lineage) -> Result<&'a mut T, Error> {
        self.get_mut(id).ok_or_else(|| lineage.missing(id))
    }

    /// 公開の操作が受け取った ID の資源を取り除く。
    ///
    /// # 契約
    /// - 拒む: `id` が生きている資源を指さなければ、発行元がこの系列なら `Stale`、そうでなければ `Foreign`
    /// - 後: `id` の資源を取り除いて返す (`remove` と同じ)
    /// - 変える: self.slots, self.free, self.live
    /// - 失敗: 何も変えない @test(stale_id_resolves_nothing_after_reuse)
    pub(crate) fn take(&mut self, id: Id<K>, lineage: &Lineage) -> Result<T, Error> {
        self.remove(id).ok_or_else(|| lineage.missing(id))
    }

    /// # 契約
    /// - 拒む: `id` が生きている資源を指さなければ `None`
    /// - 後: `id` の資源への参照
    pub(crate) fn get(&self, id: Id<K>) -> Option<&T> {
        match &self.slot(id)?.cell {
            Entry::Live(value) => Some(value),
            Entry::Free | Entry::Retired => None,
        }
    }

    /// # 契約
    /// - 拒む: `id` が生きている資源を指さなければ `None` で、何も変えない @test(stale_id_resolves_nothing_after_reuse)
    /// - 後: `id` の資源への書き換えられる参照。生きている資源の集まりは変えない
    /// - 変える: self.slots
    pub(crate) fn get_mut(&mut self, id: Id<K>) -> Option<&mut T> {
        let slot = self.slots.get_mut(usize::try_from(id.slot).ok()?)?;
        if slot.generation != id.generation || slot.issuer != id.issuer {
            return None;
        }
        match &mut slot.cell {
            Entry::Live(value) => Some(value),
            Entry::Free | Entry::Retired => None,
        }
    }

    /// # 契約
    /// - 後: `id` が生きている資源を指すときちょうど真
    pub(crate) fn contains(&self, id: Id<K>) -> bool {
        self.get(id).is_some()
    }

    /// 資源を取り除く。スロットの世代を進め、進められなければ退役させる。確保しない。
    ///
    /// # 契約
    /// - 拒む: `id` が生きている資源を指さなければ `None` で、何も変えない @test(a_retired_slot_stays_retired_in_a_copy) @rollback(a_refused_remove_puts_back_what_it_took_out)
    /// - 後: 資源を返し、生きている数が一つ減る。スロットの世代を進め (使い切ったら退役させ)、`id` は二度と資源を指さない。確保しない @flux @kani(a_removed_id_never_resolves_again) @kani(an_exhausted_slot_is_retired)
    /// - 変える: self.slots, self.free, self.live
    /// - 不変: 解放済みの ID は資源を指さない @inv(ID-1)
    #[must_use = "取り除けなかったこと (None) を呼び出し側が扱う"]
    #[cfg_attr(flux, flux::spec(fn(self: &strg Arena<K, T>[@arena], id: Id<K>) -> Option<T>[#some] ensures self: Arena<K, T>{after: after.limit == arena.limit && after.live <= arena.live && arena.live <= after.live + 1 && (some && arena.live > 0 => after.live == arena.live - 1)}))]
    pub(crate) fn remove(&mut self, id: Id<K>) -> Option<T> {
        let slot = self.slots.get_mut(usize::try_from(id.slot).ok()?)?;
        if slot.generation != id.generation || slot.issuer != id.issuer {
            return None;
        }
        let value = match core::mem::replace(&mut slot.cell, Entry::Retired) {
            Entry::Live(value) => value,
            // 世代を使い切って退役したスロットは、最後の ID と同じ世代のまま残る。そのままにする。
            other @ (Entry::Free | Entry::Retired) => {
                slot.cell = other;
                return None;
            }
        };
        // 容量は insert が確保してある。万一無ければ退役のままにする (再利用しないだけで安全)。
        if let Some(next) = slot.generation.checked_add(1) && self.free.push_within(id.slot).is_ok() {
            slot.generation = next;
            slot.cell = Entry::Free;
        }
        self.live = self.live.saturating_sub(1);
        Some(value)
    }

    /// 生きている資源をスロット順に返す。
    ///
    /// # 契約
    /// - 後: 生きている資源をスロット順に、ID と組で返す @test(iter_is_in_slot_order)
    pub(crate) fn iter(&self) -> impl Iterator<Item = (Id<K>, &T)> {
        self.iter_from(0)
    }

    /// スロット番号が `first` 以上の生きている資源をスロット順に返す。
    ///
    /// # 契約
    /// - 後: スロット番号が `first` 以上の生きている資源をスロット順に返す @test(iteration_can_start_at_a_slot)
    pub(crate) fn iter_from(&self, first: u32) -> impl Iterator<Item = (Id<K>, &T)> {
        let skipped = usize::try_from(first).unwrap_or(usize::MAX);
        (first..=u32::MAX).zip(self.slots.iter().skip(skipped)).filter_map(|(slot, entry)| match &entry.cell {
            Entry::Live(value) => {
                Some((Id { slot, generation: entry.generation, issuer: entry.issuer, kind: PhantomData }, value))
            }
            Entry::Free | Entry::Retired => None,
        })
    }

    /// 取り除いたスロットの番号を戻すための容量があるか。[`Arena::remove`] は確保しない。
    ///
    /// # 契約
    /// - 後: 空きスロットの列が、全てのスロットを戻せる容量を持つときちょうど真
    pub(crate) fn reserved(&self) -> bool {
        self.free.capacity() >= self.slots.len()
    }

    /// 空きスロットの列の余った容量を捨てる。検査が違反を検出できることを確かめる試験のための入口。
    #[cfg(test)]
    pub(crate) fn corrupt_capacity(&mut self) {
        self.free.corrupt_capacity();
    }

    /// 生存数を書き換える。検査が違反を検出できることを確かめる試験のための入口。
    #[cfg(test)]
    pub(crate) fn corrupt_live(&mut self, live: u32) {
        self.live = live;
    }

    /// 読み込んだスロットと空き一覧から表を作る。上限と発行元は読み込み先のもの。
    ///
    /// # 契約
    /// - 拒む: 生きている数が上限を超えれば `Exhausted`、空き一覧の容量を確保できなければ `Exhausted(HostMemory)`
    /// - 後: 同じ中身の表で、次に作る項目は `issuer` が発行する
    pub(crate) fn assemble(saved: SavedArena<T>, issuer: InstanceId, limit: u32) -> Result<Arena<K, T>, Error> {
        let SavedArena { slots, mut free } = saved;
        let live = u32::try_from(slots.iter().filter(|slot| matches!(slot.cell, Entry::Live(_))).count()).map_err(|_| Error::Exhausted(Resource::Identifiers))?;
        if live > limit {
            return Err(Error::Exhausted(K::RESOURCE));
        }
        free.reserve_total(slots.len().saturating_add(1))?;
        Ok(Arena { slots, free, live, limit, first_generation: NonZeroU32::MIN, issuer, kind: PhantomData })
    }

    /// # 契約
    /// - 拒む: 無ければ `None`
    /// - 後: スロット `first` 以降で最初の生きている項目の ID
    pub(crate) fn next_from(&self, first: u32) -> Option<Id<K>> {
        self.iter_from(first).next().map(|(id, _)| id)
    }

    /// # 契約
    /// - 後: 生きている項目の発行元が全て `lineage` にあれば真
    pub(crate) fn issued_within(&self, lineage: &Lineage) -> bool {
        self.iter().all(|(id, _)| lineage.includes(id.issuer))
    }

    /// 表の内部が一貫しているか。空きスロットの列と生存数を数え直す。
    ///
    /// # 契約
    /// - 後: 空きスロットの列が空きのスロットをちょうど一度ずつ指し、生きている数が数え直した数と一致し、上限以下のときちょうど真 @test(audit_detects_a_corrupt_free_list)
    pub(crate) fn consistent(&self) -> bool {
        let mut live = 0u32;
        let mut free = 0usize;
        for entry in self.slots.iter() {
            match entry.cell {
                Entry::Live(_) => live = live.saturating_add(1),
                Entry::Free => free = free.saturating_add(1),
                Entry::Retired => {}
            }
        }
        let listed_free = self.free.iter().all(|slot| {
            usize::try_from(*slot)
                .ok()
                .and_then(|at| self.slots.get(at))
                .is_some_and(|entry| matches!(entry.cell, Entry::Free))
        });
        let unique = self.free.iter().enumerate().all(|(at, slot)| {
            self.free.as_slice().get(..at).is_some_and(|before| !before.contains(slot))
        });
        live == self.live && free == self.free.len() && listed_free && unique && live <= self.limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Things = Arena<kind::Object, u32>;

    /// 世代を使い切ったスロットは退役する。古い ID では読めず、書けず、取り除けず、写しにも退役のまま写る。
    /// 世代を使い切って退役したスロットは、読み込んだ後も使い回さない。
    #[test]
    fn a_retired_slot_stays_retired_after_loading() {
        let issuer = InstanceId::new(1);
        let mut things = Things::starting_at(issuer, 2, NonZeroU32::MAX);
        let old = things.insert(1).unwrap();
        assert_eq!(things.remove(old), Some(1));
        let mut out = Writer::new();
        things.save(&mut out).unwrap();
        let mut loaded = Things::assemble(SavedArena::load(out.as_slice()).unwrap(), issuer, 2).unwrap();
        assert_eq!(loaded, things);
        assert_eq!(loaded.insert(2).unwrap().slot(), 1);
        assert_eq!(loaded.get(old), None);
        // 空きと退役に中身は無く、4 番の種類は知らない。
        for tag in [2, 3] {
            assert!(matches!(Entry::<u32>::load(&[tag, 1, 0]), Err(LoadError::Malformed)));
        }
        assert!(matches!(Entry::<u32>::load(&[4, 0]), Err(LoadError::Newer)));
    }

    #[test]
    fn a_retired_slot_stays_retired_in_a_copy() {
        let mut arena: Things = Arena::starting_at(InstanceId::new(1), 2, NonZeroU32::MAX);
        let old = arena.insert(10).unwrap();
        assert_eq!(arena.remove(old), Some(10));
        assert_eq!((arena.get(old).is_none(), arena.get_mut(old).is_none(), arena.remove(old)), (true, true, None));
        let mut copy = arena.try_clone().unwrap();
        assert!(copy == arena);
        assert_eq!((copy.get(old).is_none(), copy.get_mut(old).is_none(), copy.remove(old)), (true, true, None));
        // 退役したスロットは使い回さない。次の資源は別のスロットに入る。
        let new = copy.insert(20).unwrap();
        assert_ne!(new.slot(), old.slot());
        assert_eq!(copy.get(new), Some(&20));
    }

    /// 生きていない資源を指す ID での取り除きは、取り出した区画を戻し、表を元のとおりに残す。退役した
    /// スロット (世代を使い切った) は ID の世代と一致するので、区画を取り出してから戻す経路を通る。
    #[test]
    fn a_refused_remove_puts_back_what_it_took_out() {
        let mut arena: Things = Arena::starting_at(InstanceId::new(1), 2, NonZeroU32::MAX);
        let retired = arena.insert(10).unwrap();
        let live = arena.insert(11).unwrap();
        assert_eq!(arena.remove(retired), Some(10));
        let before = arena.try_clone().unwrap();
        assert_eq!(arena.remove(retired), None);
        assert!(arena == before);
        assert_eq!(arena.get(live), Some(&11));
        assert_eq!(arena.len(), 1);
        // 空きのスロットの世代と一致する ID (表の外では作れない) でも、空きのまま残す。
        let mut arena = Things::new(InstanceId::new(1), 2);
        let freed = arena.insert(20).unwrap();
        assert_eq!(arena.remove(freed), Some(20));
        let next = freed.generation.checked_add(1).unwrap();
        let on_free = Id { slot: freed.slot, generation: next, issuer: freed.issuer, kind: PhantomData };
        let before = arena.try_clone().unwrap();
        assert_eq!(arena.remove(on_free), None);
        assert!(arena == before);
        assert_eq!(arena.insert(21).map(|id| id.slot), Ok(freed.slot));
    }

    /// 予約した場所への挿入は失敗せず確保もしない。予約していない挿入と、上限に達した表への挿入は、
    /// 何も変えずに内部の誤りとして拒む (レビュー e1a4c2c §2.7)。
    #[test]
    fn an_insert_into_a_reserved_place_never_fails_but_an_unreserved_one_is_broken() {
        let mut arena = Things::new(InstanceId::new(1), 2);
        assert_eq!(arena.insert_reserved(1), Err(Error::Broken(crate::error::Invariant::IdFresh)));
        assert_eq!(arena.len(), 0);
        arena.reserve_many(2).unwrap();
        let capacity = (arena.slots.capacity(), arena.free.capacity());
        let first = arena.insert_reserved(1).unwrap();
        arena.insert_reserved(2).unwrap();
        // 予約した場所への挿入は確保しない。
        assert_eq!((arena.slots.capacity(), arena.free.capacity()), capacity);
        // 上限に達していれば、空きの容量があっても拒む。
        assert_eq!(arena.insert_reserved(3), Err(Error::Broken(crate::error::Invariant::IdFresh)));
        assert_eq!(arena.len(), 2);
        // 取り除いた資源の空きは、予約なしで使える場所である。
        assert_eq!(arena.remove(first), Some(1));
        let again = arena.insert_reserved(4).unwrap();
        assert_eq!((again.slot(), arena.get(again)), (first.slot(), Some(&4)));
    }

    /// 予約の無い挿入は、場所の一部だけがあっても確保せずに拒む: スロットの容量だけ、空きの列の容量だけ、
    /// 両方。上限を超える予約は拒む。
    #[test]
    fn a_reserved_place_needs_both_a_slot_and_room_in_the_free_list() {
        let broken = Err(Error::Broken(crate::error::Invariant::IdFresh));
        // スロットの容量だけがある。
        let mut arena = Things::new(InstanceId::new(1), 4);
        arena.slots.reserve(1).unwrap();
        assert!(arena.slots.capacity() > arena.slots.len() && arena.free.capacity() <= arena.slots.len());
        assert_eq!(arena.insert_reserved(1), broken);
        // 空きの列の容量だけがある。
        let mut arena = Things::new(InstanceId::new(1), 4);
        arena.free.reserve_total(4).unwrap();
        assert!(arena.slots.capacity() == arena.slots.len() && arena.free.capacity() > arena.slots.len());
        assert_eq!(arena.insert_reserved(1), broken);
        assert_eq!((arena.len(), arena.slots.len()), (0, 0), "拒んだ挿入が何かを足した");
        // 両方あれば、確保せずに入れる。
        arena.slots.reserve(1).unwrap();
        let capacity = (arena.slots.capacity(), arena.free.capacity());
        assert!(arena.insert_reserved(1).is_ok());
        assert_eq!((arena.slots.capacity(), arena.free.capacity()), capacity);
        // 上限を超える数の予約は拒み、上限ちょうどは受け付ける。
        let mut arena = Things::new(InstanceId::new(1), 2);
        assert_eq!(arena.reserve_many(3), Err(Error::Exhausted(Resource::Objects)));
        assert_eq!(arena.reserve_many(2), Ok(()));
        arena.insert_reserved(1).unwrap();
        assert_eq!(arena.reserve_many(2), Err(Error::Exhausted(Resource::Objects)));
        assert_eq!(arena.reserve_many(1), Ok(()));
    }

    #[test]
    fn iteration_can_start_at_a_slot() {
        let mut arena = Things::new(InstanceId::new(1), 4);
        let ids = [10, 20, 30].map(|value| arena.insert(value).unwrap());
        assert!(arena.remove(ids[1]).is_some());
        let from = |first: u32| arena.iter_from(first).map(|(id, value)| (id.slot(), *value)).collect::<Vec<_>>();
        assert_eq!(from(0), [(0, 10), (2, 30)]);
        assert_eq!(from(1), [(2, 30)]);
        assert_eq!(from(2), [(2, 30)]);
        assert_eq!(from(3), []);
        assert_eq!(from(u32::MAX), []);
    }

    #[test]
    fn arenas_are_equal_only_when_everything_matches() {
        let build = |limit: u32, value: u32| {
            let mut arena = Things::new(InstanceId::new(1), limit);
            arena.insert(value).unwrap();
            arena
        };
        assert!(build(4, 1) == build(4, 1));
        // 中身だけが違う。
        assert!(build(4, 1) != build(4, 2));
        // 上限だけが違う。
        assert!(build(4, 1) != build(5, 1));
        // 空きスロットの有無だけが違う (生存数と上限は同じ)。
        let mut reused = build(4, 1);
        let extra = reused.insert(9).unwrap();
        assert!(reused.remove(extra).is_some());
        assert!(reused != build(4, 1));
    }

    #[test]
    fn stale_id_resolves_nothing_after_reuse() {
        let mut arena = Things::new(InstanceId::new(1), 4);
        let old = arena.insert(10).unwrap();
        assert_eq!(arena.remove(old), Some(10));
        let new = arena.insert(20).unwrap();
        assert_eq!(new.slot(), old.slot());
        assert_ne!(new, old);
        assert_eq!(arena.get(old), None);
        assert_eq!(arena.remove(old), None);
        // 古い ID で書き換えられる参照を求めても、取り除こうとしても、表は変わらない。
        let before = arena.try_clone().unwrap();
        assert!(arena.get_mut(old).is_none());
        assert!(arena.remove(old).is_none());
        assert!(arena == before);
        assert_eq!(arena.get(new), Some(&20));
        assert!(arena.consistent());
    }

    #[test]
    fn limit_is_a_refusal_not_a_panic() {
        let mut arena = Things::new(InstanceId::new(1), 1);
        let id = arena.insert(1).unwrap();
        assert_eq!(arena.insert(2), Err(Error::Exhausted(Resource::Objects)));
        assert!(arena.remove(id).is_some());
        assert!(arena.insert(3).is_ok());
    }

    #[test]
    fn exhausted_generation_retires_the_slot() {
        let mut arena = Things::starting_at(InstanceId::new(1), 4, NonZeroU32::MAX);
        let last = arena.insert(1).unwrap();
        assert_eq!(last.generation(), u32::MAX);
        assert_eq!(arena.remove(last), Some(1));
        let next = arena.insert(2).unwrap();
        assert_ne!(next.slot(), last.slot(), "世代を使い切ったスロットを再利用した");
        assert_eq!(arena.get(last), None);
        assert!(arena.consistent());
    }

    #[test]
    fn iter_is_in_slot_order() {
        let mut arena = Things::new(InstanceId::new(1), 8);
        let a = arena.insert(1).unwrap();
        let b = arena.insert(2).unwrap();
        let c = arena.insert(3).unwrap();
        assert!(arena.remove(b).is_some());
        let seen: Vec<_> = arena.iter().map(|(id, v)| (id, *v)).collect();
        assert_eq!(seen, vec![(a, 1), (c, 3)]);
    }

    #[test]
    fn debug_names_the_kind() {
        let mut arena = Things::new(InstanceId::new(1), 1);
        let id = arena.insert(1).unwrap();
        assert_eq!(format!("{id:?}"), "Object#0.1@1");
    }
}
