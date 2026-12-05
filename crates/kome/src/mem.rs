//! アドレス空間と、メモリの実体 (backing) への参照。
//!
//! アドレス空間は、ゲストが見る仮想アドレスの範囲と、内容を保持する実体の対応を持つ。
//! kome が持つのは範囲・対応・権限・世代であり、内容のバイト列はホスト実装が持つ。
//! `VirtualAlloc` の reserve・commit や `mmap` のフラグの意味は Personality が解釈し、
//! ここでは「予約だけのマッピング」と「実体のあるマッピング」の操作に直して呼ぶ。
//!
//! # 権限の変更と実体の寿命 (台帳 MEM-3、MEM-1)
//!
//! 実体のあるマッピングを外す、または権限を変えるとき、別の worker が古い世代の
//! マッピングで実行中かもしれない。二つの条件を別々に守る。
//!
//! - **変更後の権限を守る**: 変更の時点で実行中だったそのプロセスのスレッドへ中断を
//!   要求し、それらが実行権を返し終えるまで、そのプロセスのどのスレッドにも新しい
//!   実行権を貸さない。変更を要求したスレッドが再開する (変更の完了をゲストが見る)
//!   のは、古いアクセスがすべて止まった後になる。
//! - **使用中の実体を解放しない**: 外したマッピングの実体への参照は、古い世代の実行が
//!   残る間は「保留」として持ち続ける。解放してよいと通知するのは、保持・マッピング・
//!   保留がすべて無くなったときである。
//!
//! 実行器は実行権の世代で検証したマッピングだけを使い、世代が変わったら引き直す。
//!
//! # 基準の経路
//!
//! [`Kernel::translate`] は、範囲外・権限違反・マッピングの境界をまたぐアクセスを
//! 明示的に扱う基準の経路である。高速経路は、同じ結果になることをこの経路と比べて確かめる。

#[cfg(verus_keep_ghost)]
use verus_builtin_macros::{verus_spec, verus_verify};

use crate::addr::{Access, AddrWidth, BackingOffset, GuestAddr, GuestRange, PageSize, Prot};
use crate::effect::Effect;
use crate::error::{Error, Invariant, Refusal, Resource};
use crate::id::{BackingId, ProcessId};
use crate::kernel::Kernel;
use crate::process::{Metered, wide};
use crate::lookup;
use crate::store::{List, TryClone, plain_try_clone};
use crate::thread::Run;

/// アドレス空間の世代。マッピングが変わるたびに進む。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MapGen(u64);

impl MapGen {
    /// 記録と診断のための数値。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 世代の数値 @test(the_map_generation_counts_changes)
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// マッピングの中身。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapSource {
    /// 範囲を占有するだけで、実体が無い。どのアクセスも失敗する。
    Reserved,
    /// 実体の `offset` から先を見せる。同じ実体を複数の範囲へ見せてよい (別名)。
    Backing {
        /// 内容を持つ実体。
        backing: BackingId,
        /// 範囲の先頭に対応する実体の中の位置。
        offset: BackingOffset,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mapping {
    pub(crate) start: u64,
    /// 最後のバイトのアドレス。
    pub(crate) last: u64,
    pub(crate) prot: Prot,
    pub(crate) source: MapSource,
}

impl Mapping {
    /// 先頭のアドレス。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 先頭のアドレス @verus(start)
    #[cfg_attr(verus_keep_ghost, verus_verify(external_body), verus_spec(start => ensures start == crate::lookup::start_of(*self)))]
    pub(crate) const fn start(&self) -> u64 {
        self.start
    }

    /// 最後のバイトのアドレス。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 最後のバイトのアドレス @verus(last)
    #[cfg_attr(verus_keep_ghost, verus_verify(external_body), verus_spec(last => ensures last == crate::lookup::last_of(*self)))]
    pub(crate) const fn last(&self) -> u64 {
        self.last
    }

    /// `from` (このマッピングの中のアドレス) から後ろだけを残したもの。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `from` がこのマッピングの外か、実体の位置が `u64` を超えれば `None`
    /// - 後: `from` から最後までを、同じ権限・同じ実体の対応する位置で見せるマッピング @test(unmap_splits_and_keeps_offsets)
    fn tail_from(self, from: u64) -> Option<Mapping> {
        let skipped = from.checked_sub(self.start)?;
        let source = match self.source {
            MapSource::Reserved => MapSource::Reserved,
            MapSource::Backing { backing, offset } => {
                MapSource::Backing { backing, offset: BackingOffset::new(offset.get().checked_add(skipped)?) }
            }
        };
        (from <= self.last).then_some(Mapping { start: from, last: self.last, prot: self.prot, source })
    }

    /// `next` がすぐ後ろに並び、同じ権限で、同じ実体の続きを見せているか (一つの項目で表せるか)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `next` がすぐ後ろに並び、同じ権限で、同じ実体の続きを見せるときちょうど真 @test(protect_round_trips_do_not_fragment_a_mapping)
    fn continues_into(self, next: Mapping) -> bool {
        let adjacent = self.last.checked_add(1) == Some(next.start);
        let same_source = match (self.source, next.source) {
            (MapSource::Backing { backing, offset }, MapSource::Backing { backing: other, offset: follows }) => {
                let skipped = next.start.checked_sub(self.start);
                backing == other && skipped.and_then(|skipped| offset.get().checked_add(skipped)) == Some(follows.get())
            }
            (MapSource::Reserved, MapSource::Reserved | MapSource::Backing { .. })
            | (MapSource::Backing { .. }, MapSource::Reserved) => false,
        };
        adjacent && self.prot == next.prot && same_source
    }

    /// `range` の中に入る部分に、権限 `prot` を付けたもの。
    ///
    /// # 契約
    /// - 前: `start` から `last` はこのマッピングと重なる
    /// - 拒む: 重ならなければ `None`
    /// - 後: 重なる部分に権限 `prot` を付けたもの @test(protect_counts_the_mappings_left_after_merging)
    fn piece_within(self, start: u64, last: u64, prot: Prot) -> Option<Mapping> {
        let mut piece = self.tail_from(self.start.max(start))?;
        piece.last = piece.last.min(last);
        piece.prot = prot;
        Some(piece)
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: 予約だけなら `None`
    /// - 後: 見せている実体
    const fn backing(self) -> Option<BackingId> {
        match self.source {
            MapSource::Reserved => None,
            MapSource::Backing { backing, .. } => Some(backing),
        }
    }
}

/// [`Kernel::plan_protect`] の結果。
#[derive(Debug)]
pub(crate) enum Protecting {
    /// 範囲の全体が既にその権限: 何も変えず、今の世代を返す。
    Unchanged(MapGen),
    /// 変える計画。
    Change(ProtectPlan),
}

/// 権限の変更の計画 ([`Kernel::plan_protect`])。確定 ([`Kernel::protect`]) はこの値だけを使う。
#[derive(Debug)]
pub(crate) struct ProtectPlan {
    /// 範囲の最初と最後の番地。
    start: u64,
    last: u64,
    /// 範囲に掛かる最初と最後のマッピングの位置。
    first: usize,
    end: usize,
    /// 範囲の先頭で分けて、新しい権限にする部分 (最初のマッピングが範囲より前から始まるとき)。
    middle: Option<Mapping>,
    /// 範囲の末尾で分けて、元の権限で残る部分 (最後のマッピングが範囲より後まで続くとき)。
    right: Option<Mapping>,
    /// 分割で参照が一つ増える実体と、分けた直後の権限。
    grown: [Option<(BackingId, Prot)>; 2],
    /// 確定の後のマッピングの数 (割り当ての判定に使う)。
    pub(crate) count: usize,
    /// 権限が減る部分があるか。
    reduces: bool,
}

impl ProtectPlan {
    /// 範囲の端での分割で増える項目の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 先頭と末尾のうち、分ける部分がある側の数 (0 から 2) @test(protect_needs_full_coverage_and_splits_at_both_ends)
    fn splits(middle: Option<&Mapping>, right: Option<&Mapping>) -> usize {
        usize::from(middle.is_some()).saturating_add(usize::from(right.is_some()))
    }
}

/// 一つのマッピングの内容。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappingInfo {
    range: GuestRange,
    prot: Prot,
    source: MapSource,
}

impl MappingInfo {
    /// マッピングの範囲。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: マッピングの範囲 @test(translate_follows_mappings_and_reports_the_first_fault)
    #[must_use]
    pub const fn range(&self) -> GuestRange {
        self.range
    }

    /// 権限。予約だけのマッピングでは [`Prot::NONE`]。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 権限 (予約だけなら `NONE`) @test(protect_needs_full_coverage_and_splits_at_both_ends)
    #[must_use]
    pub const fn prot(&self) -> Prot {
        self.prot
    }

    /// 中身。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 中身 @test(unmap_splits_and_keeps_offsets)
    #[must_use]
    pub const fn source(&self) -> MapSource {
        self.source
    }
}

/// アクセスできる、実体の中の連続した区間。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    backing: BackingId,
    offset: BackingOffset,
    len: u64,
}

impl Span {
    /// 内容を持つ実体。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 内容を持つ実体 @test(translate_follows_mappings_and_reports_the_first_fault)
    #[must_use]
    pub const fn backing(&self) -> BackingId {
        self.backing
    }

    /// 要求した範囲の先頭に対応する、実体の中の位置。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 範囲の先頭に対応する実体の中の位置 @test(translate_follows_mappings_and_reports_the_first_fault)
    #[must_use]
    pub const fn offset(&self) -> BackingOffset {
        self.offset
    }

    /// 連続してアクセスできるバイト数 (1 以上)。要求より短ければ、続きを引き直す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 連続してアクセスできるバイト数 (1 以上) @test(translate_follows_mappings_and_reports_the_first_fault)
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.len
    }
}

/// ゲストのメモリアクセスの失敗。ゲストへ例外として渡すかどうかは Personality が決める。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemFault {
    addr: GuestAddr,
    kind: MemFaultKind,
}

impl MemFault {
    /// 実行器が自分で見つけた失敗を表す ([`crate::Stop::Fault`])。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: アドレスと種類が渡したものの失敗 @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn new(addr: GuestAddr, kind: MemFaultKind) -> MemFault {
        MemFault { addr, kind }
    }

    /// 失敗した最初のアドレス。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 失敗した最初のアドレス @test(translate_follows_mappings_and_reports_the_first_fault)
    #[must_use]
    pub const fn addr(&self) -> GuestAddr {
        self.addr
    }

    /// 失敗の種類。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 失敗の種類 @test(translate_follows_mappings_and_reports_the_first_fault)
    #[must_use]
    pub const fn kind(&self) -> MemFaultKind {
        self.kind
    }
}

/// メモリアクセスの失敗の種類。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemFaultKind {
    /// マッピングが無い。
    Unmapped,
    /// 予約だけで実体が無い。
    Reserved,
    /// 権限が無い。
    Denied,
}

plain_try_clone!(Mapping, Backing);

impl TryClone for Space {
    /// # 契約
    /// - 前: なし
    /// - 拒む: 表を写す容量が取れなければ `Exhausted(..)`
    /// - 後: 等しい写し @test(a_restored_state_behaves_like_the_original)
    fn try_clone(&self) -> Result<Space, Error> {
        let Space { width, page, maps, backed, generation, limbo } = self;
        Ok(Space {
            width: *width,
            page: *page,
            maps: maps.try_clone()?,
            backed: *backed,
            generation: *generation,
            limbo: limbo.try_clone()?,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Space {
    pub(crate) width: AddrWidth,
    pub(crate) page: PageSize,
    /// 先頭アドレスの昇順で、重ならない。
    pub(crate) maps: List<Mapping>,
    /// 実体つきで対応づけているバイト数。`maps` を数え直した値と一致する (台帳 MEM-2)。
    /// 対応づけのたびに表の全体を数えないために持つ。割り当て ([`crate::Quota::mapped_bytes`]) が
    /// 上限なので、`u64` に収まる。
    pub(crate) backed: u64,
    pub(crate) generation: u64,
    /// 外したが、古い世代の実行が残るので参照を持ち続けている実体。一つの実体は一度だけ入る。
    pub(crate) limbo: List<BackingId>,
}

impl Space {
    /// # 契約
    /// - 前: なし
    /// - 後: 幅と粒度が渡したもので、マッピングも保留も無い世代 0 の空間。確保しない
    pub(crate) const fn new(width: AddrWidth, page: PageSize) -> Space {
        Space { width, page, maps: List::new(), backed: 0, generation: 0, limbo: List::new() }
    }

    /// # 契約
    /// - 前: なし
    /// - 後: いまの世代
    pub(crate) const fn generation(&self) -> MapGen {
        MapGen(self.generation)
    }

    /// 実体つきで対応づけているバイト数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実体つきで対応づけているバイト数の記録
    pub(crate) const fn mapped_bytes(&self) -> u64 {
        self.backed
    }

    /// 実体つきで対応づけているバイト数を、表から数え直す。検査が使う。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実体つきのマッピングの長さを表から数え直した合計 @test(audit_names_every_violation_it_can_report)
    pub(crate) fn count_mapped_bytes(&self) -> u64 {
        let mut total = 0u64;
        for mapping in self.maps.iter() {
            if let MapSource::Backing { .. } = mapping.source {
                total = total.saturating_add(mapping.last.saturating_sub(mapping.start)).saturating_add(1);
            }
        }
        total
    }

    /// 範囲が粒度に揃い、幅に収まるか。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 範囲の端が粒度に揃っていなければ `Refused(Misaligned)`、幅を超えれば `Refused(OutOfSpace)` @test(map_refuses_bad_placements_without_changing_state)
    /// - 後: 範囲は粒度に揃い、幅に収まる
    fn check(&self, range: GuestRange) -> Result<(), Error> {
        if !self.page.divides(range.start().get()) || !self.page.divides(range.last().get().wrapping_add(1)) {
            return Err(Error::Refused(Refusal::Misaligned));
        }
        if range.last() > self.width.last() {
            return Err(Error::Refused(Refusal::OutOfSpace));
        }
        Ok(())
    }

    /// 範囲を確かめ、最初と最後のアドレスと、範囲に掛かりうる最初のマッピングの位置を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `Space::check` と同じ
    /// - 後: 範囲の最初と最後のアドレスと、範囲に掛かりうる最初のマッピングの位置 @verus(first_ending_at_or_after)
    fn locate(&self, range: GuestRange) -> Result<(u64, u64, usize), Error> {
        self.check(range)?;
        let (start, last) = (range.start().get(), range.last().get());
        Ok((start, last, self.first_ending_at_or_after(start)))
    }

    /// `addr` 以降に終わる最初のマッピングの位置。
    ///
    /// # 契約
    /// - 前: マッピングの表は昇順で重ならない @inv(MEM-2)
    /// - 後: その位置より前のマッピングは全て `addr` より前に終わり、以降は全て `addr` 以降に終わる @verus(first_ending_at_or_after)
    fn first_ending_at_or_after(&self, addr: u64) -> usize {
        lookup::first_ending_at_or_after(self.maps.as_slice(), addr)
    }

    /// # 契約
    /// - 前: マッピングの表は昇順で重ならない @inv(MEM-2)
    /// - 拒む: `addr` を含むマッピングが無ければ `None`
    /// - 後: `addr` を含むマッピング @verus(containing)
    fn at(&self, addr: u64) -> Option<&Mapping> {
        lookup::containing(self.maps.as_slice(), addr).and_then(|at| self.maps.get(at))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Backing {
    pub(crate) len: u64,
    /// 作ったプロセス。長さは、回収されるまでこのプロセスの割り当て ([`crate::Quota::backing_bytes`]) に数える。
    pub(crate) owner: ProcessId,
    /// プロセスが持つ保持の合計。
    pub(crate) holds: u32,
    /// この実体を見せているマッピングの数。
    pub(crate) maps: u32,
    /// そのうち、実行できる権限で見せているマッピングの数。0 なら、書いてもどの変換済みのコードも
    /// 変わらないので、[`Kernel::executable_views`] は全てのプロセスのマッピングを見ない (自前レビュー 538391c P3)。
    pub(crate) executable: u32,
    /// 保留しているアドレス空間の数 (一つの空間は一つの実体を一度だけ保留する)。
    pub(crate) limbo: u32,
    /// 通信路のメッセージが運んでいる保持の数。
    pub(crate) transit: u32,
}

/// `backing` を権限 `prot` で写すマッピングが一つ減ったことを記録する。
///
/// # 契約
/// - 前: なし
/// - 拒む: 実体が無いか見せているマッピングが 0 なら `Broken(MemBackingAlive)`
/// - 後: 実体を見せているマッピングの数が一つ減り、`prot` が実行を許すなら実行できる写しの数も一つ減る
/// - 変える: backings
/// - 失敗: 何も変えない
fn one_map_less(backings: &mut crate::id::Arena<crate::id::kind::Backing, Backing>, backing: BackingId, prot: Prot) -> Result<(), Error> {
    let entry = backings.get_mut(backing).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
    let maps = entry.maps.checked_sub(1).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
    let executable = entry.executable.checked_sub(u32::from(prot.allows(Access::Execute))).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
    entry.maps = maps;
    entry.executable = executable;
    Ok(())
}

/// `backing` を権限 `prot` で写すマッピングが一つ増えたことを記録する。
///
/// # 契約
/// - 前: 増やせることは確かめてある (マッピングの数が溢れない) @caller
/// - 拒む: 実体が無いか数が溢れれば `Broken(MemBackingAlive)`
/// - 後: 実体を見せているマッピングの数が一つ増え、`prot` が実行を許すなら実行できる写しの数も一つ増える
/// - 変える: backings
/// - 失敗: 何も変えない
fn one_map_more(backings: &mut crate::id::Arena<crate::id::kind::Backing, Backing>, backing: BackingId, prot: Prot) -> Result<(), Error> {
    let entry = backings.get_mut(backing).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
    let maps = entry.maps.checked_add(1).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
    let executable = entry.executable.checked_add(u32::from(prot.allows(Access::Execute))).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
    entry.maps = maps;
    entry.executable = executable;
    Ok(())
}

/// `backing` を写すマッピング一つの権限が `old` から `new` に変わったことを記録する。
///
/// # 契約
/// - 前: なし
/// - 拒む: 実体が無いか数が食い違えば `Broken(MemBackingAlive)`
/// - 後: 実行の許可が変わったなら、実行できる写しの数がその向きに一つ変わる
/// - 変える: backings
/// - 失敗: 何も変えない
fn one_map_reprotected(backings: &mut crate::id::Arena<crate::id::kind::Backing, Backing>, backing: BackingId, old: Prot, new: Prot) -> Result<(), Error> {
    let entry = backings.get_mut(backing).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
    entry.executable = match (old.allows(Access::Execute), new.allows(Access::Execute)) {
        (false, true) => entry.executable.checked_add(1),
        (true, false) => entry.executable.checked_sub(1),
        (true, true) | (false, false) => Some(entry.executable),
    }
    .filter(|executable| *executable <= entry.maps)
    .ok_or(Error::Broken(Invariant::MemBackingAlive))?;
    Ok(())
}

/// `value` を `align` (2 の冪) の倍数へ切り上げる。
///
/// # 契約
/// - 前: `align` は 2 の冪
/// - 拒む: `align` が 0 か、切り上げが `u64` を超えれば `None`
/// - 後: `value` 以上で最小の `align` の倍数 @test(find_free_returns_the_lowest_aligned_gap)
fn align_up(value: u64, align: u64) -> Option<u64> {
    let mask = align.checked_sub(1)?;
    Some(value.checked_add(mask)? & !mask)
}

impl Kernel {
    /// 長さ `len` の実体を登録する。`process` が最初の保持者になる。
    ///
    /// 内容の確保はホスト実装の仕事である。確保できなければ保持を手放せばよい。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `len` が 0 なら `Refused(EmptyBacking)`。合計が上限を超えれば `Exhausted(BackingBytes)`。`process` が生きていなければ `Stale`/`Foreign`、終了中なら `Refused`。`process` が作った回収されていない実体の長さの合計が割り当てを超えれば `Exhausted(BackingBytes)` @test(a_quota_bounds_the_timers_and_bytes_a_process_creates)。保持の割り当て・表・`Effect` の席が取れなければ `Exhausted(..)` @test(map_refuses_bad_placements_without_changing_state) @test(limits_are_refusals)
    /// - 後: `process` が一つ保持する長さ `len` の実体を返す @test(a_mapped_backing_outlives_its_last_hold)
    /// - 変える: self.backings, self.backing_bytes, self.processes, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 実体は保持・マッピング・保留・運ばれている保持が全て無くなったとき一度だけ `BackingReclaimed` を出して消える @test(a_mapped_backing_outlives_its_last_hold) @tla(MemBarrier:NothingLeaks)
    /// - 不変: 使用中の実体を解放しない @inv(MEM-1) @inv(FX-1)
    pub fn create_backing(&mut self, process: ProcessId, len: u64) -> Result<BackingId, Error> {
        if len == 0 {
            return Err(Error::Refused(Refusal::EmptyBacking));
        }
        let total = self
            .backing_bytes
            .checked_add(len)
            .filter(|total| *total <= self.limits.backing_bytes())
            .ok_or(Error::Exhausted(Resource::BackingBytes))?;
        let ceiling = self.ceiling(process, Metered::Holdings);
        let before = self.alive(process)?.charged.backing_bytes;
        let charged = before.checked_add(len).ok_or(Error::Exhausted(Resource::BackingBytes))?;
        self.ceiling(process, Metered::BackingBytes).admit(before, charged, Resource::BackingBytes)?;
        let owner = self.alive_mut(process)?;
        owner.backings.room_for_new(ceiling)?;
        self.backings.reserve()?;
        self.effects.promise(1)?;
        let backing = self.backings.insert_reserved(Backing { len, owner: process, holds: 1, maps: 0, executable: 0, limbo: 0, transit: 0 })?;
        let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        owner.backings.add_new(backing)?;
        owner.charged.backing_bytes = charged;
        self.backing_bytes = total;
        Ok(backing)
    }

    /// `process` の保持を一つ増やす。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `backing` か `process` が生きていなければ `Stale`/`Foreign`、終了中なら `Refused`。数が溢れれば `Refused(HoldOverflow)`。割り当てが尽きれば `Exhausted(..)`
    /// - 後: `process` と実体の保持が一つずつ増える @test(a_mapped_backing_outlives_its_last_hold)
    /// - 変える: self.backings, self.processes
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: なし
    /// - 不変: 保持の数は保持者の数と一致する @inv(MEM-1)
    pub fn retain_backing(&mut self, process: ProcessId, backing: BackingId) -> Result<(), Error> {
        let ceiling = self.ceiling(process, Metered::Holdings);
        let holds = self.backings.find(backing, &self.lineage)?.holds;
        let holds = holds.checked_add(1).ok_or(Error::Refused(Refusal::HoldOverflow))?;
        let owner = self.alive_mut(process)?;
        owner.backings.add(backing, ceiling)?;
        self.backings.get_mut(backing).ok_or(Error::Broken(Invariant::MemBackingAlive))?.holds = holds;
        Ok(())
    }

    /// `process` の保持を一つ減らす。マッピングや保留が残る間、実体は解放されない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `backing` か `process` が生きていなければ `Stale`/`Foreign`、保持していなければ `Refused(NotHeld)`
    /// - 後: 保持が一つ減る。保持・マッピング・保留・運ばれている保持が全て無くなれば実体を回収して `BackingReclaimed` を出す @test(a_mapped_backing_outlives_its_last_hold)
    /// - 変える: self.processes, self.backings, self.backing_bytes, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: マッピングや保留が残る間は回収しない @test(a_mapped_backing_outlives_its_last_hold) @tla(MemBarrier:NoFreeInUse)
    /// - 不変: 使用中の実体を解放しない @inv(MEM-1) @inv(FX-1)
    pub fn release_backing(&mut self, process: ProcessId, backing: BackingId) -> Result<(), Error> {
        self.backings.find(backing, &self.lineage)?;
        let owner = self.processes.find_mut(process, &self.lineage)?;
        owner.backings.sub(backing)?;
        self.drop_backing_hold(backing)
    }

    /// `process` が実体つきで対応づけているバイト数 ([`crate::Quota::mapped_bytes`] が数える量)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Stale`/`Foreign`
    /// - 後: 実体つきで対応づけているバイト数 @test(a_quota_bounds_one_process_and_leaves_the_others_alone)
    /// - 順序: なし
    pub fn mapped_bytes(&self, process: ProcessId) -> Result<u64, Error> {
        Ok(self.processes.find(process, &self.lineage)?.space.mapped_bytes())
    }

    /// 実体の長さ。読むだけでも、名指したプロセスが保持している実体に限る (自前レビュー e1d5472 §S2)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `backing` が無ければ `Stale`/`Foreign`、`process` が生きていなければ `Stale`/`Foreign`、`process` が `backing` を保持していなければ `Refused(NotHeld)` @test(reading_a_resource_needs_a_hold_like_naming_it)
    /// - 後: 実体の長さ @test(a_mapped_backing_outlives_its_last_hold)
    /// - 順序: なし
    pub fn backing_len(&self, process: ProcessId, backing: BackingId) -> Result<u64, Error> {
        let entry = self.backings.find(backing, &self.lineage)?;
        self.processes.find(process, &self.lineage)?.backings.require(backing)?;
        Ok(entry.len)
    }

    /// 実体の長さ。保持を確かめない ([`crate::Observe`] だけが使う)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `backing` が無ければ `Stale`/`Foreign`
    /// - 後: 実体の長さ @test(reading_a_resource_needs_a_hold_like_naming_it)
    /// - 順序: なし
    pub(crate) fn len_unheld(&self, backing: BackingId) -> Result<u64, Error> {
        Ok(self.backings.find(backing, &self.lineage)?.len)
    }

    /// 空いている範囲へマッピングを置く。既存のマッピングと重なれば拒否する。
    ///
    /// 予約だけのマッピングの権限は常に [`Prot::NONE`] になる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が生きていなければ `Stale`/`Foreign`、終了中なら `Refused`。範囲が揃っていないか幅を超えれば `Refused(Misaligned)`/`Refused(OutOfSpace)`、重なれば `Refused(Overlap)`。実体が無ければ `Stale`/`Foreign`、`process` が実体を保持していなければ `Refused(NotHeld)` @test(only_a_holder_may_name_a_resource)、位置が揃っていなければ `Refused(Misaligned)`、実体を超えれば `Refused(BeyondBacking)`。マッピングの数・実体の参照・対応づけのバイト数・世代が尽きれば `Exhausted(..)` @test(map_refuses_bad_placements_without_changing_state) @test(a_mapping_must_end_inside_its_backing)
    /// - 後: 空いた範囲にマッピングが入り、世代が一つ進んで返る。予約だけなら権限は `NONE` @test(translate_follows_mappings_and_reports_the_first_fault) @test(the_map_generation_counts_changes)
    /// - 変える: self.processes, self.backings
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @test(map_refuses_bad_placements_without_changing_state)
    /// - 順序: 世代はマッピングが変わるたびに進む @test(the_map_generation_counts_changes)
    /// - 不変: マッピングは揃い、重ならず、幅に収まる @inv(MEM-2) @verus(inserting_into_a_gap_keeps_the_order) @inv(MEM-1)
    pub fn map(
        &mut self,
        process: ProcessId,
        range: GuestRange,
        source: MapSource,
        prot: Prot,
    ) -> Result<MapGen, Error> {
        let owner = self.alive(process)?;
        let space = &owner.space;
        let (start, last, place) = space.locate(range)?;
        if !lookup::free_at(space.maps.as_slice(), place, last) {
            return Err(Error::Refused(Refusal::Overlap));
        }
        let count = wide(space.maps.len());
        self.ceiling(process, Metered::Mappings).admit(count, count.saturating_add(1), Resource::Mappings)?;
        let generation = space.generation.checked_add(1).ok_or(Error::Exhausted(Resource::Identifiers))?;
        let (prot, mapped) = match source {
            MapSource::Reserved => (Prot::NONE, None),
            MapSource::Backing { backing, offset } => {
                let entry = self.backings.find(backing, &self.lineage)?;
                // 写すプロセスが実体を保持していること。別のプロセスへ写すときは、先にそのプロセスに保持させる。
                if owner.backings.count_of(backing) == 0 {
                    return Err(Error::Refused(Refusal::NotHeld));
                }
                if !space.page.divides(offset.get()) {
                    return Err(Error::Refused(Refusal::Misaligned));
                }
                let span = last.checked_sub(start).ok_or(Error::Broken(Invariant::MemLayout))?;
                if !offset.get().checked_add(span).is_some_and(|end| end < entry.len) {
                    return Err(Error::Refused(Refusal::BeyondBacking));
                }
                entry.maps.checked_add(1).ok_or(Error::Exhausted(Resource::Pins))?;
                let total = space.mapped_bytes().checked_add(span).and_then(|total| total.checked_add(1));
                let total = total.ok_or(Error::Exhausted(Resource::MappedBytes))?;
                self.ceiling(process, Metered::MappedBytes).admit(space.mapped_bytes(), total, Resource::MappedBytes)?;
                (prot, Some((backing, total)))
            }
        };
        let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        owner.space.maps.insert(place, Mapping { start, last, prot, source }, Invariant::MemLayout)?;
        owner.space.generation = generation;
        if let Some((backing, total)) = mapped {
            owner.space.backed = total;
            one_map_more(&mut self.backings, backing, prot)?;
        }
        Ok(MapGen(generation))
    }

    /// 範囲の中のマッピングをすべて外す。範囲の端をまたぐマッピングは分割する。
    /// 外したバイト数を返す (`u64` に収まらなければ `u64::MAX`)。何も無ければ 0 で、
    /// 状態は変わらない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が生きていなければ `Stale`/`Foreign`、終了中なら `Refused`。範囲が揃っていないか幅を超えれば拒む。分割でマッピングの数か実体の参照が尽きれば `Exhausted(..)` @test(a_split_may_fill_the_mapping_limit_exactly)
    /// - 後: 範囲の中のマッピングを外し、端をまたぐものは位置を保って分割し、外したバイト数を返す。何も無ければ 0 で何も変えない。実体つきを外したなら、実行中の古い世代を数えて中断を求め、残る間は外した実体を保留する @test(unmap_splits_and_keeps_offsets) @test(unmapping_a_reservation_interrupts_nobody) @test(unmapping_the_same_backing_again_and_again_holds_it_once)
    /// - 変える: self.processes, self.backings, self.backing_bytes, self.threads, self.ready, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence)
    /// - 順序: 外した実体は、古い世代の実行が全て止まるまで解放しない @tla(MemBarrier:NoFreeInUse) @tla(MemBarrier:LimboOnlyBehind) @test(a_reducing_change_bars_the_process_until_old_runs_stop)
    /// - 不変: マッピングは揃い、重ならない。古い世代の実行が残る間はそのプロセスへ貸さない @inv(MEM-2) @inv(MEM-3) @inv(MEM-1) @verus(removing_keeps_the_order) @verus(splitting_keeps_the_order) @verus(narrowing_keeps_the_order)
    pub fn unmap(&mut self, process: ProcessId, range: GuestRange) -> Result<u64, Error> {
        let owner = self.alive(process)?;
        let space = &owner.space;
        let (start, last, first) = space.locate(range)?;
        // 計画: 何を外し、いくつ増え、いくつ保留が要るか。
        let mut bytes = 0u64;
        let mut cut_bytes = 0u64;
        let mut cut_backed = 0u32;
        let mut split = false;
        for mapping in space.maps.iter().skip(first).take_while(|mapping| mapping.start <= last) {
            let from = mapping.start.max(start);
            let to = mapping.last.min(last);
            let piece = to.checked_sub(from).ok_or(Error::Broken(Invariant::MemLayout))?;
            bytes = bytes.saturating_add(piece).saturating_add(1);
            if mapping.start < start && mapping.last > last {
                split = true;
            }
            if let Some(backing) = mapping.backing() {
                cut_bytes = cut_bytes
                    .checked_add(piece)
                    .and_then(|cut| cut.checked_add(1))
                    .ok_or(Error::Broken(Invariant::MemLayout))?;
                cut_backed = cut_backed.checked_add(1).ok_or(Error::Exhausted(Resource::Pins))?;
                let entry = self.backings.get(backing).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
                // 分割で増えるマッピングと、保留の最大数を先に確かめる。
                if entry.maps == u32::MAX || entry.limbo.checked_add(cut_backed).is_none() {
                    return Err(Error::Exhausted(Resource::Pins));
                }
            }
        }
        if bytes == 0 {
            return Ok(0);
        }
        let generation = space.generation.checked_add(1).ok_or(Error::Exhausted(Resource::Identifiers))?;
        let backed = space.backed.checked_sub(cut_bytes).ok_or(Error::Broken(Invariant::MemLayout))?;
        // 割り当ては増える変更だけを拒む (Ceiling::refuses)。外す変更で数が増えるのは、一つのマッピングの内側を
        // 外して二つに分けるときだけで、そのとき外れる項目は無い (一つ増える)。それ以外は増えない。
        let count = space.maps.len().saturating_add(usize::from(split));
        self.ceiling(process, Metered::Mappings).admit(wide(space.maps.len()), wide(count), Resource::Mappings)?;
        let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        owner.space.maps.reserve(usize::from(split))?;
        owner.space.limbo.reserve(usize::try_from(cut_backed).map_err(|_| Error::Exhausted(Resource::HostMemory))?)?;
        // 確定。権限が減るなら、先に古い世代の実行を数えて中断を要求する。
        let hold_old = cut_backed > 0 && self.reduce(process)?;
        let mut at = first;
        loop {
            let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
            let maps = &mut owner.space.maps;
            let Some(mapping) = maps.get(at).copied().filter(|mapping| mapping.start <= last) else { break };
            let keep_left = mapping.start < start;
            let right = last.checked_add(1).and_then(|from| mapping.tail_from(from));
            let mut more_maps = false;
            match (keep_left, right) {
                (false, None) => {
                    maps.remove(at).ok_or(Error::Broken(Invariant::MemLayout))?;
                }
                (true, None) => {
                    let entry = maps.get_mut(at).ok_or(Error::Broken(Invariant::MemLayout))?;
                    entry.last = start.checked_sub(1).ok_or(Error::Broken(Invariant::MemLayout))?;
                    at = at.saturating_add(1);
                }
                (false, Some(right)) => {
                    *maps.get_mut(at).ok_or(Error::Broken(Invariant::MemLayout))? = right;
                    at = at.saturating_add(1);
                }
                (true, Some(right)) => {
                    let entry = maps.get_mut(at).ok_or(Error::Broken(Invariant::MemLayout))?;
                    entry.last = start.checked_sub(1).ok_or(Error::Broken(Invariant::MemLayout))?;
                    maps.insert_within(at.saturating_add(1), right, Invariant::MemLayout)?;
                    at = at.saturating_add(2);
                    more_maps = true;
                }
            }
            let Some(backing) = mapping.backing() else { continue };
            // 保留は、一つの空間につき一つの実体を一度だけ持つ。古い世代の実行が残る間に同じ実体を
            // 何度外しても、記録は増えない。
            let hold = hold_old && !owner.space.limbo.iter().any(|held| *held == backing);
            if hold {
                owner.space.limbo.push_within(backing).map_err(|_| Error::Broken(Invariant::MemBackingAlive))?;
            }
            let entry = self.backings.get_mut(backing).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
            if hold {
                entry.limbo = entry.limbo.checked_add(1).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
            }
            if more_maps {
                one_map_more(&mut self.backings, backing, mapping.prot)?;
            } else if !keep_left && mapping.last <= last {
                one_map_less(&mut self.backings, backing, mapping.prot)?;
            }
            self.reclaim_backing_if_unused(backing)?;
        }
        let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        owner.space.generation = generation;
        owner.space.backed = backed;
        Ok(bytes)
    }

    /// 権限の変更の計画: 範囲を確かめ、分割で増える項目と、変更の後にまとまる項目を数える。何も変えない。
    /// [`Kernel::protect`] はこの計画の数で割り当てを判定してから確定する。試験は、確定の後に残った数が計画の
    /// 数と一致することを確かめる (自前レビュー 282563c §R2-1: 確定の結合が計画より先まで進み、数がずれていた)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: [`Kernel::protect`] と同じ (割り当てと世代の尽きを除く)
    /// - 後: 全体が既に `prot` なら今の世代。そうでなければ、分けた部分、増える実体の参照、確定の後のマッピングの数 @test(the_mapping_quota_is_judged_by_the_count_the_change_leaves)
    pub(crate) fn plan_protect(&self, process: ProcessId, range: GuestRange, prot: Prot) -> Result<Protecting, Error> {
        let owner = self.alive(process)?;
        let space = &owner.space;
        let (start, last, first) = space.locate(range)?;
        let mut end = first;
        let mut expected = start;
        let mut changes = false;
        let mut reduces = false;
        loop {
            let mapping = space.maps.get(end).ok_or(Error::Refused(Refusal::NotMapped))?;
            if mapping.start > expected {
                return Err(Error::Refused(Refusal::NotMapped));
            }
            if mapping.backing().is_none() {
                return Err(Error::Refused(Refusal::NotBacked));
            }
            changes = changes || mapping.prot != prot;
            reduces = reduces || !prot.covers(mapping.prot);
            if mapping.last >= last {
                break;
            }
            expected = mapping.last.checked_add(1).ok_or(Error::Broken(Invariant::MemLayout))?;
            end = end.saturating_add(1);
        }
        if !changes {
            return Ok(Protecting::Unchanged(space.generation()));
        }
        let head = *space.maps.get(first).ok_or(Error::Broken(Invariant::MemLayout))?;
        let tail = *space.maps.get(end).ok_or(Error::Broken(Invariant::MemLayout))?;
        let middle = if head.start < start { head.tail_from(start) } else { None };
        let right = last.checked_add(1).and_then(|from| tail.tail_from(from));
        let extra = ProtectPlan::splits(middle.as_ref(), right.as_ref());
        // 分割で増えるマッピングの数を、実体ごとに先に確かめる。分けた直後の権限は元のマッピングのもの。
        let grown = [middle.and_then(|middle| middle.backing().map(|backing| (backing, head.prot))), right.and_then(|right| right.backing().map(|backing| (backing, tail.prot)))];
        for (at, grew) in grown.iter().enumerate() {
            let Some((backing, _)) = grew else { continue };
            let earlier = u32::from(grown.iter().take(at).any(|other| other.is_some_and(|(other, _)| other == *backing)));
            let entry = self.backings.get(*backing).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
            if entry.maps.checked_add(earlier).and_then(|maps| maps.checked_add(1)).is_none() {
                return Err(Error::Exhausted(Resource::Pins));
            }
        }
        // 変更の後にまとまる項目の数。範囲の中の部分と、その両隣 (分割で残る部分、無ければ隣の項目) を
        // 順に並べ、続いているものを数える。
        let before = match start.checked_sub(1) {
            Some(kept) if head.start < start => Some(Mapping { last: kept, ..head }),
            Some(_) | None => first.checked_sub(1).and_then(|at| space.maps.get(at).copied()),
        };
        let after = right.or_else(|| space.maps.get(end.saturating_add(1)).copied());
        let covered = end.saturating_sub(first).saturating_add(1);
        let mut merges = 0usize;
        let mut previous = before;
        for mapping in space.maps.iter().skip(first).take(covered) {
            let piece = mapping.piece_within(start, last, prot).ok_or(Error::Broken(Invariant::MemLayout))?;
            merges = merges.saturating_add(usize::from(previous.is_some_and(|earlier| earlier.continues_into(piece))));
            previous = Some(piece);
        }
        if let (Some(piece), Some(after)) = (previous, after) {
            merges = merges.saturating_add(usize::from(piece.continues_into(after)));
        }
        let count = space.maps.len().saturating_add(extra).saturating_sub(merges);
        Ok(Protecting::Change(ProtectPlan { start, last, first, end, middle, right, grown, count, reduces }))
    }

    /// 範囲の権限を変える。範囲のすべてが実体のあるマッピングでなければ、何も変えずに
    /// 拒否する。範囲の端をまたぐマッピングは分割し、変更の後、隣り合う項目が同じ権限で
    /// 同じ実体の続きを見せていれば一つにまとめる。
    ///
    /// 範囲の全体が既に `prot` なら、何も変えずに今の世代を返す (分割も中断の要求もしない)。
    /// 権限が減る部分が無い変更 (増やすだけ) は、世代を進めるが、実行中のスレッドを止めない。
    /// 古い世代で検証したマッピングは、変更の前より狭い権限しか持たないからである。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が生きていなければ `Stale`/`Foreign`、終了中なら `Refused`。範囲が揃っていないか幅を超えれば拒む。範囲に隙間があれば `Refused(NotMapped)`、予約だけの部分があれば `Refused(NotBacked)`。マッピングの数・実体の参照・世代が尽きれば `Exhausted(..)` @test(protect_needs_full_coverage_and_splits_at_both_ends) @test(protect_counts_the_mappings_left_after_merging)
    /// - 後: 全体が既に `prot` なら何も変えずに今の世代を返す。そうでなければ端を分割して権限を変え、続いている項目をまとめ、世代を一つ進めて返す。減らす変更なら実行中の古い世代に中断を求める @test(protect_needs_full_coverage_and_splits_at_both_ends) @test(protecting_to_the_same_protection_changes_nothing) @test(protect_round_trips_do_not_fragment_a_mapping) @test(only_a_change_that_takes_a_permission_away_stops_running_threads)
    /// - 変える: self.processes, self.backings, self.threads, self.ready, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence)
    /// - 順序: 減らす変更の後、古い世代の実行が残る間はそのプロセスへ貸さない @tla(MemBarrier:NoLendBehindBarrier) @tla(MemBarrier:StaleAreAsked)
    /// - 不変: マッピングは揃い、重ならない @inv(MEM-2) @inv(MEM-3) @verus(splitting_keeps_the_order) @verus(joining_keeps_the_order)
    pub fn protect(&mut self, process: ProcessId, range: GuestRange, prot: Prot) -> Result<MapGen, Error> {
        let plan = match self.plan_protect(process, range, prot)? {
            Protecting::Unchanged(generation) => return Ok(generation),
            Protecting::Change(plan) => plan,
        };
        let ProtectPlan { start, last, first, end, middle, right, grown, count, reduces } = plan;
        let extra = ProtectPlan::splits(middle.as_ref(), right.as_ref());
        // 計画は `self` を借りたまま作った。確定までに変わったものは無く、前の数と世代はそのまま読める。
        let space = &self.alive(process)?.space;
        let (before, generation) = (space.maps.len(), space.generation);
        self.ceiling(process, Metered::Mappings).admit(wide(before), wide(count), Resource::Mappings)?;
        let generation = generation.checked_add(1).ok_or(Error::Exhausted(Resource::Identifiers))?;
        let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        let maps = &mut owner.space.maps;
        maps.reserve(extra)?;
        // 確定。後ろの分割を先に行い、前の位置がずれないようにする。
        if let Some(right) = right {
            maps.get_mut(end).ok_or(Error::Broken(Invariant::MemLayout))?.last = last;
            maps.insert_within(end.saturating_add(1), right, Invariant::MemLayout)?;
        }
        let mut from = first;
        if let Some(mut middle) = middle {
            // 範囲が一つのマッピングの内側なら、後ろの分割で末尾が縮んでいる。
            middle.last = middle.last.min(last);
            maps.get_mut(first).ok_or(Error::Broken(Invariant::MemLayout))?.last =
                start.checked_sub(1).ok_or(Error::Broken(Invariant::MemLayout))?;
            from = first.saturating_add(1);
            maps.insert_within(from, middle, Invariant::MemLayout)?;
        }
        for (backing, grew_with) in grown.into_iter().flatten() {
            one_map_more(&mut self.backings, backing, grew_with)?;
        }
        for mapping in maps.iter_mut().skip(from).take_while(|mapping| mapping.start <= last) {
            let backing = mapping.backing().ok_or(Error::Broken(Invariant::MemLayout))?;
            one_map_reprotected(&mut self.backings, backing, mapping.prot, prot)?;
            mapping.prot = prot;
        }
        owner.space.generation = generation;
        // 続いている項目をまとめる。範囲の一つ手前から始め、範囲の直後の番地 (範囲が空間の末尾までなら無い) から
        // 始まる項目との組までで終える。割り当ては、この組までの結合を数えて判定した (`merges`)。その先の項目どうし
        // が続いていても (対応づけは隣と結合しない) まとめない。まとめると、残る数が判定に使った数より少なくなる
        // (自前レビュー 282563c §R2-1)。
        let beyond = last.checked_add(1);
        let mut at = from.saturating_sub(1);
        loop {
            let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
            let maps = &mut owner.space.maps;
            let following = at.saturating_add(1);
            let (Some(current), Some(next)) = (maps.get(at).copied(), maps.get(following).copied()) else { break };
            if beyond.is_some_and(|beyond| next.start > beyond) {
                break;
            }
            if !current.continues_into(next) {
                at = following;
                continue;
            }
            maps.get_mut(at).ok_or(Error::Broken(Invariant::MemLayout))?.last = next.last;
            maps.remove(following).ok_or(Error::Broken(Invariant::MemLayout))?;
            let backing = next.backing().ok_or(Error::Broken(Invariant::MemLayout))?;
            one_map_less(&mut self.backings, backing, next.prot)?;
        }
        if reduces {
            self.reduce(process)?;
        }
        Ok(MapGen(generation))
    }

    /// 範囲の先頭から連続してアクセスできる実体の区間を引く。基準の経路。
    ///
    /// 外側の失敗は kome の呼び出しの失敗、内側の失敗はゲストのアクセスの失敗である。
    /// 返す区間が範囲より短いときは、マッピングの境界をまたいでいる。続きを引き直す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Stale`/`Foreign`
    /// - 後: 先頭を含むマッピングが無ければ `Unmapped`、予約だけなら `Reserved`、権限が無ければ `Denied`。そうでなければ先頭から同じマッピングの中で続く実体の区間 @test(translate_follows_mappings_and_reports_the_first_fault) @test(every_protection_allows_exactly_its_own_accesses) @verus(containing)
    /// - 順序: なし
    pub fn translate(
        &self,
        process: ProcessId,
        range: GuestRange,
        access: Access,
    ) -> Result<Result<Span, MemFault>, Error> {
        let space = &self.processes.find(process, &self.lineage)?.space;
        let addr = range.start();
        let fault = |kind| Ok(Err(MemFault { addr, kind }));
        let Some(mapping) = space.at(addr.get()) else { return fault(MemFaultKind::Unmapped) };
        let MapSource::Backing { backing, offset } = mapping.source else { return fault(MemFaultKind::Reserved) };
        if !mapping.prot.allows(access) {
            return fault(MemFaultKind::Denied);
        }
        let broken = Error::Broken(Invariant::MemLayout);
        let skipped = addr.get().checked_sub(mapping.start).ok_or(broken)?;
        let offset = BackingOffset::new(offset.get().checked_add(skipped).ok_or(broken)?);
        let until = mapping.last.min(range.last().get());
        let len = until.checked_sub(addr.get()).and_then(|span| span.checked_add(1)).ok_or(broken)?;
        Ok(Ok(Span { backing, offset, len }))
    }

    /// 速い経路が一つの頁を埋めるための、一度の引き当て。アドレス空間の世代と、`addr` を含むマッピングを
    /// 返す。マッピングは [`Kernel::translate`] と同じ判定 (無い、予約だけ、権限が無い) を通ったもの
    /// である。プロセスを一度だけ引き、マッピングを一度だけ探す (埋めるたびに通る道なので)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Stale`/`Foreign`
    /// - 後: 今の世代と、`translate` が `addr` から 1 バイトを引くときと同じ失敗か、`addr` を含む実体つきのマッピング @test(a_fill_fails_exactly_as_the_reference_path_does) @test(a_table_that_missed_a_change_empties_itself_before_it_is_used)
    /// - 順序: なし
    pub(crate) fn fast_lookup(&self, process: ProcessId, addr: GuestAddr, access: Access) -> Result<(MapGen, Result<MappingInfo, MemFault>), Error> {
        let space = &self.processes.find(process, &self.lineage)?.space;
        let generation = MapGen(space.generation);
        let fault = |kind| Ok((generation, Err(MemFault { addr, kind })));
        let Some(mapping) = space.at(addr.get()) else { return fault(MemFaultKind::Unmapped) };
        if let MapSource::Reserved = mapping.source {
            return fault(MemFaultKind::Reserved);
        }
        if !mapping.prot.allows(access) {
            return fault(MemFaultKind::Denied);
        }
        let range = GuestRange::spanning(GuestAddr::new(mapping.start), GuestAddr::new(mapping.last)).ok_or(Error::Broken(Invariant::MemLayout))?;
        Ok((generation, Ok(MappingInfo { range, prot: mapping.prot, source: mapping.source })))
    }

    /// `addr` を含むマッピング。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Stale`/`Foreign`
    /// - 後: `addr` を含むマッピング。無ければ `None` @test(protect_needs_full_coverage_and_splits_at_both_ends)
    /// - 順序: なし
    pub fn mapping_at(&self, process: ProcessId, addr: GuestAddr) -> Result<Option<MappingInfo>, Error> {
        Ok(self.next_mapping(process, addr)?.filter(|mapping| mapping.range.contains(addr)))
    }

    /// `from` 以降で最初のマッピング (`from` を含むものを含む)。アドレス空間を順に列挙するのに使う。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Stale`/`Foreign`
    /// - 後: `from` 以降で最初に終わるマッピング。無ければ `None` @test(a_foreign_id_is_refused_in_every_position) @verus(first_ending_at_or_after)
    /// - 順序: なし
    pub fn next_mapping(&self, process: ProcessId, from: GuestAddr) -> Result<Option<MappingInfo>, Error> {
        let space = &self.processes.find(process, &self.lineage)?.space;
        let Some(mapping) = space.maps.get(space.first_ending_at_or_after(from.get())) else { return Ok(None) };
        let range = GuestRange::spanning(GuestAddr::new(mapping.start), GuestAddr::new(mapping.last))
            .ok_or(Error::Broken(Invariant::MemLayout))?;
        Ok(Some(MappingInfo { range, prot: mapping.prot, source: mapping.source }))
    }

    /// 実体 `backing` の `offset` から `len` バイトのどこかを、実行できる権限で見せているマッピングを
    /// 全て `visit` へ渡す。渡すのは、プロセスと、その部分を見せているゲストの範囲である。
    ///
    /// 同じ実体は、複数の範囲と複数のプロセスへ見せられる (別名)。書き込んだ側の範囲に実行の権限が
    /// 無くても、別の範囲から実行されるコードが変わる。変換済みのコードを捨てる側は、これで全ての
    /// 見せ方を知る。実体を実行できる権限で見せているマッピングが一つも無ければ一手で返る。あれば全ての
    /// プロセスのマッピングを見るので、手数はマッピングの総数に比例する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `backing` が無ければ `Stale`/`Foreign`
    /// - 後: 実体のその部分を実行できる権限で見せている全てのマッピングについて、プロセスと重なる部分のゲストの範囲を `visit` へ一度ずつ渡す。`len` が 0 なら何も渡さない @test(a_write_through_another_view_drops_the_code_of_every_executable_view)
    /// - 順序: なし
    pub fn executable_views(
        &self,
        backing: BackingId,
        offset: BackingOffset,
        len: u64,
        mut visit: impl FnMut(ProcessId, GuestRange),
    ) -> Result<(), Error> {
        // 実行できる写しが一つも無ければ、全てのマッピングを見るまでもなく渡すものは無い。
        if self.backings.find(backing, &self.lineage)?.executable == 0 {
            return Ok(());
        }
        let Some(written_last) = len.checked_sub(1).and_then(|tail| offset.get().checked_add(tail)) else {
            return Ok(());
        };
        for (process, entry) in self.processes.iter() {
            for mapping in entry.space.maps.iter() {
                let MapSource::Backing { backing: shown, offset: shown_from } = mapping.source else { continue };
                if shown != backing || !mapping.prot.allows(Access::Execute) {
                    continue;
                }
                let size = mapping.last.checked_sub(mapping.start).ok_or(Error::Broken(Invariant::MemLayout))?;
                let shown_last = shown_from.get().checked_add(size).ok_or(Error::Broken(Invariant::MemLayout))?;
                let (first, last) = (shown_from.get().max(offset.get()), shown_last.min(written_last));
                if first > last {
                    continue;
                }
                // 実体の中の位置を、このマッピングのゲストのアドレスへ戻す。
                let at = |position: u64| {
                    position.checked_sub(shown_from.get()).and_then(|skipped| mapping.start.checked_add(skipped))
                };
                let range = at(first).zip(at(last)).and_then(|(start, last)| {
                    GuestRange::spanning(GuestAddr::new(start), GuestAddr::new(last))
                });
                visit(process, range.ok_or(Error::Broken(Invariant::MemLayout))?);
            }
        }
        Ok(())
    }

    /// `within` の中で、`len` バイトが入る最も低い空き範囲の先頭。`align` と空間の粒度の
    /// 大きい方に揃える。置く方針 (下から、上から、決まった基底) は Personality が
    /// `within` で表す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Stale`/`Foreign`
    /// - 後: `within` と幅の中で、`align` と粒度の大きい方に揃い、`len` バイトが入る最も低い空きの先頭。無いか `len` が 0 なら `None` @test(find_free_returns_the_lowest_aligned_gap)
    /// - 順序: なし
    pub fn find_free(
        &self,
        process: ProcessId,
        len: u64,
        align: PageSize,
        within: GuestRange,
    ) -> Result<Option<GuestAddr>, Error> {
        let space = &self.processes.find(process, &self.lineage)?.space;
        let Some(tail) = len.checked_sub(1) else { return Ok(None) };
        let align = align.bytes().max(space.page.bytes());
        let ceiling = within.last().get().min(space.width.last().get());
        let mut candidate = within.start().get();
        let mut at = space.first_ending_at_or_after(candidate);
        loop {
            let Some(start) = align_up(candidate, align) else { return Ok(None) };
            let Some(last) = start.checked_add(tail).filter(|last| *last <= ceiling) else { return Ok(None) };
            match space.maps.get(at) {
                Some(next) if next.start <= last => {
                    let Some(after) = next.last.checked_add(1) else { return Ok(None) };
                    candidate = after.max(candidate);
                    at = at.saturating_add(1);
                }
                Some(_) | None => return Ok(Some(GuestAddr::new(start))),
            }
        }
    }

    /// アドレス空間の世代。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Stale`/`Foreign`
    /// - 後: アドレス空間の世代 @test(the_map_generation_counts_changes)
    /// - 順序: 値は減らない @test(the_map_generation_counts_changes)
    pub fn map_generation(&self, process: ProcessId) -> Result<MapGen, Error> {
        Ok(self.processes.find(process, &self.lineage)?.space.generation())
    }

    /// マッピングの数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Stale`/`Foreign`
    /// - 後: マッピングの数 @test(protect_round_trips_do_not_fragment_a_mapping)
    /// - 順序: なし
    pub fn mapping_count(&self, process: ProcessId) -> Result<usize, Error> {
        Ok(self.processes.find(process, &self.lineage)?.space.maps.len())
    }


    /// 権限を減らす変更に伴い、いま実行中のこのプロセスのスレッドを「古い世代」と数え、
    /// 中断を要求する。古い世代の実行が残っているかを返す。確保しない。
    ///
    /// # 契約
    /// - 前: 権限を減らす変更を確定するところ
    /// - 拒む: 実行中の記録とスレッドが食い違えば `Broken(RunOnePermit)`、プロセスが無ければ `Broken(ProcessTree)`。他は呼んだ関数の `Broken`
    /// - 後: いま実行中のこのプロセスのスレッドを古い世代と数えて中断を一度ずつ求め、残っていればプロセスのスレッドを列から外す。残っているかを返す。確保しない @test(a_reducing_change_bars_the_process_until_old_runs_stop)
    /// - 変える: self.threads, self.processes, self.ready, self.effects
    /// - 失敗: 何も変えない
    /// - 不変: 古い世代の実行が残る間はそのプロセスへ貸さない @inv(MEM-3) @inv(RUN-2) @tla(MemBarrier:StaleAreAsked)
    fn reduce(&mut self, process: ProcessId) -> Result<bool, Error> {
        let mut newly = 0u32;
        let mut at = 0usize;
        while let Some(lent) = self.running.get(at).copied() {
            at = at.saturating_add(1);
            let thread = self.threads.get_mut(lent.thread).ok_or(Error::Broken(Invariant::RunOnePermit))?;
            if thread.process != process {
                continue;
            }
            match &mut thread.run {
                Run::Running { stale, .. } => {
                    if !*stale {
                        *stale = true;
                        newly = newly.saturating_add(1);
                    }
                }
                Run::Ready | Run::Servicing | Run::Blocked(_) => return Err(Error::Broken(Invariant::RunOnePermit)),
            }
            self.interrupt(lent.thread)?;
        }
        let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        owner.stale_runners = owner.stale_runners.checked_add(newly).ok_or(Error::Broken(Invariant::MemBarrier))?;
        let barred = owner.stale_runners > 0;
        if barred {
            // 残っている間は、このプロセスのスレッドへ実行権を貸さない (台帳 MEM-3)。
            self.hold_back(process)?;
        }
        Ok(barred)
    }

    /// 古い世代の実行が無くなったので、保留していた参照を手放す。
    ///
    /// # 契約
    /// - 前: `process` に古い世代の実行が残っていない
    /// - 拒む: 記録が食い違えば `Broken(..)`
    /// - 後: 保留していた実体の参照を全て手放し、使われなくなった実体を回収する @test(unmapping_the_same_backing_again_and_again_holds_it_once)
    /// - 変える: self.processes, self.backings, self.backing_bytes, self.effects
    /// - 失敗: 何も変えない
    /// - 不変: 保留は古い世代の実行が残る間だけ @inv(MEM-1) @tla(MemBarrier:LimboOnlyBehind)
    pub(crate) fn flush_limbo(&mut self, process: ProcessId) -> Result<(), Error> {
        loop {
            let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
            let Some(backing) = owner.space.limbo.pop() else { return Ok(()) };
            let entry = self.backings.get_mut(backing).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
            entry.limbo = entry.limbo.checked_sub(1).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
            self.reclaim_backing_if_unused(backing)?;
        }
    }

    /// 終了するプロセスのマッピングをすべて外す。スレッドはもう無いので保留は要らない。
    ///
    /// # 契約
    /// - 前: `process` は終了し、スレッドも保留も無い
    /// - 拒む: 保留が残っていれば `Broken(MemBarrier)`。他は記録の食い違いの `Broken`
    /// - 後: マッピングが全て外れ、使われなくなった実体を回収する。確保しない @test(process_exit_releases_holds_and_mappings)
    /// - 変える: self.processes, self.backings, self.backing_bytes, self.effects
    /// - 失敗: 何も変えない
    /// - 不変: 終了したプロセスはマッピングを持たない @inv(PROC-1) @inv(MEM-1)
    pub(crate) fn clear_space(&mut self, process: ProcessId) -> Result<(), Error> {
        loop {
            let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
            if !owner.space.limbo.is_empty() {
                return Err(Error::Broken(Invariant::MemBarrier));
            }
            let Some(mapping) = owner.space.maps.pop() else {
                owner.space.backed = 0;
                return Ok(());
            };
            let Some(backing) = mapping.backing() else { continue };
            one_map_less(&mut self.backings, backing, mapping.prot)?;
            self.reclaim_backing_if_unused(backing)?;
        }
    }

    /// `process` が持つ `backing` の保持の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` か `backing` が生きていなければ `Stale`/`Foreign`
    /// - 後: `process` が持つ `backing` の保持の数 (持っていなければ 0) @test(only_a_holder_may_name_a_resource)
    /// - 順序: なし
    pub fn backing_holds(&self, process: ProcessId, backing: BackingId) -> Result<u32, Error> {
        self.backings.find(backing, &self.lineage)?;
        Ok(self.processes.find(process, &self.lineage)?.backings.count_of(backing))
    }

    /// 保持を一つ外す。プロセス側の記録は呼び出し側が既に減らしている。
    ///
    /// # 契約
    /// - 前: プロセス側の保持の記録は呼んだ側が減らしてある
    /// - 拒む: 実体が無いか保持が 0 なら `Broken(MemBackingAlive)`
    /// - 後: 保持が一つ減り、使われなくなった実体は回収される @test(a_mapped_backing_outlives_its_last_hold)
    /// - 変える: self.backings, self.backing_bytes, self.effects, self.processes
    /// - 失敗: 何も変えない
    /// - 不変: 使用中の実体を解放しない @inv(MEM-1)
    pub(crate) fn drop_backing_hold(&mut self, backing: BackingId) -> Result<(), Error> {
        let entry = self.backings.get_mut(backing).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
        entry.holds = entry.holds.checked_sub(1).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
        self.reclaim_backing_if_unused(backing)
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: 実体が無いか合計が食い違えば `Broken(MemBackingAlive)`
    /// - 後: 保持・マッピング・保留・運ばれている保持が全て 0 なら記録を消して `BackingReclaimed` を出し、そうでなければ何もしない @test(a_mapped_backing_outlives_its_last_hold)
    /// - 変える: self.backings, self.backing_bytes, self.effects, self.processes
    /// - 失敗: 何も変えない
    /// - 不変: 使用中の実体を解放せず、回収の通知は一度だけ @inv(MEM-1) @inv(FX-1)
    pub(crate) fn reclaim_backing_if_unused(&mut self, backing: BackingId) -> Result<(), Error> {
        let entry = self.backings.get(backing).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
        if entry.holds != 0 || entry.maps != 0 || entry.limbo != 0 || entry.transit != 0 {
            return Ok(());
        }
        let (len, maker) = (entry.len, entry.owner);
        self.backings.remove(backing).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
        self.backing_bytes = self.backing_bytes.checked_sub(len).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
        if let Some(maker) = self.processes.get_mut(maker) {
            maker.charged.backing_bytes = maker.charged.backing_bytes.checked_sub(len).ok_or(Error::Broken(Invariant::MemBackingAlive))?;
        }
        self.effects.emit(Effect::BackingReclaimed { backing })
    }
}
