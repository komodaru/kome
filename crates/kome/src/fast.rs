//! ゲストのメモリへの速い経路: 実体を一つの線形領域に置く台帳と、変換したコードが直接読む表。
//!
//! 基準の経路 ([`crate::guest_read`]、[`crate::guest_write`]) は、アクセスのたびにマッピングを引く。
//! 変換したコード (JIT) がそれを毎回呼ぶと、実行時間の大半がメモリの呼び出しになる。ここにあるのは、
//! 同じ結果を、表を一度引くだけで得るための部品である。
//!
//! - [`LinearLayout`] は、実体 ([`BackingId`]) を、ホストが持つ一つの連続した領域 (Wasm なら線形メモリ) の
//!   中の位置へ置く台帳である。[`LinearContents`] は、その領域を [`Contents`] として見せる。
//! - [`SoftTlb`] は、プロセスごとの、ゲストの頁から線形領域の中の位置への覚え書きである。項目
//!   ([`TlbEntry`]) の並びは決まっていて (`#[repr(C)]`)、変換したコードは表の番地を埋め込んで直接読む。
//!   外れたら [`SoftTlb::fill`] が基準の経路と同じ判定で埋める。
//! - [`CodePages`] は、変換したコードの元になった実体の頁を持つ。そこへの書き込みは速い経路に載せず、
//!   [`crate::guest_write_watched`] へ落とす (どの別名から書いても、コードを捨てさせるため)。
//!   頁の大きさ (粒度) は [`CodePages`] が一つ決め、速い経路に載せるのは、表の頁の大きさがその粒度と
//!   同じで、実体の中の位置がその粒度に揃った頁だけである。だから実体の頁 ([`BackingPage`]) は実体を
//!   重ならずに分けたものになり、「同じバイトを含む」と「同じ頁である」が一致する。
//!
//! # 変換したコードが行う照合
//!
//! 頁の大きさを `P`、項目の数を `N` (どちらも 2 の冪) とする。アドレス `a` の読み出しは次のとおり。
//! 書き込みは `read` の代わりに `write` を見る。
//!
//! ```
//! /// 項目は (read, write, addend) の三語。当たれば線形領域の中の位置、外れれば `None` (遅い経路)。
//! fn read_position(entries: &[[u32; 3]; 1024], a: u32) -> Option<u32> {
//!     const P: u32 = 4096;
//!     let [read, _write, addend] = entries[usize::try_from((a / P) & 1023).unwrap()];
//!     if a & !(P - 1) == read { Some(a.wrapping_add(addend)) } else { None }
//! }
//!
//! // ゲストの 0x5000 の頁が、線形領域の 0x9000 にある。ほかの項目は空 (read が 1)。
//! let mut entries = [[1u32, 1, 0]; 1024];
//! entries[5] = [0x5000, 1, 0x9000u32.wrapping_sub(0x5000)];
//! assert_eq!(read_position(&entries, 0x5123), Some(0x9123));
//! assert_eq!(read_position(&entries, 0x6123), None);
//! // 項目の位置が同じ別の頁 (1024 頁ぶん先) にも当たらない。
//! assert_eq!(read_position(&entries, 0x5123 + 1024 * 4096), None);
//! ```
//!
//! 許可の無い側の値は [`TlbWord::NEVER`] (1) で、頁の先頭の番地 (`P` の倍数、`P >= 2`) とは決して
//! 一致しない。だから一度の比較で、頁の一致と許可を同時に確かめられる。頁をまたぐアクセスは、
//! 変換したコードの側で遅い経路へ落とす。[`SoftTlb::probe`] は、この照合を Rust で書いたものである。
//!
//! # 守ること
//!
//! - 表は、アドレス空間の変更の通知 ([`SpaceObserver`]) で消す。[`crate::map_observed`] などへ
//!   [`SoftTlb`] を受け取り手として渡す。
//! - 実行を始めるたびに、変換したコードが表を読む前に [`SoftTlb::sync`] を呼ぶ。表は最後に合わせた
//!   実行インスタンスと世代を覚えていて、通知を取りこぼした (観測の無い変更、飛んだ世代)、写しから
//!   復元した、プロセスが無いときは全てを空にする。[`SoftTlb::fill`] は自分で合わせてから埋める。
//! - 項目の列は、[`SoftTlb`] を作った時に一度だけ確保し、その後は動かさない。[`SoftTlb`] の値を
//!   移しても、列の番地は変わらない。
//! - 速い経路の結果は、基準の経路と同じでなければならない。決定的な試験が、当たった項目の位置と許可を
//!   毎回 [`Kernel::translate`] と比べる。

use crate::addr::{Access, BackingOffset, GuestAddr, GuestRange, PageSize};
use crate::backend::{Contents, MapChange, SpaceObserver};
use crate::error::{Error, Invariant, Refusal, Resource};
use crate::id::{BackingId, ProcessId};
use crate::io::HostError;
use crate::kernel::{InstanceId, Kernel};
use crate::mem::{MapGen, MapSource, MappingInfo, MemFault};
use crate::sched::RunPermit;
use crate::store::List;

/// 線形領域の中の位置 (先頭からのバイト数)。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LinearOffset(u64);

impl LinearOffset {
    /// 数値から作る。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `get` が `value` を返す位置 @test(the_layout_places_first_fit_on_the_alignment_and_reuses_a_gap)
    #[must_use]
    pub const fn new(value: u64) -> LinearOffset {
        LinearOffset(value)
    }

    /// 先頭からのバイト数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 作った数値 @test(the_layout_places_first_fit_on_the_alignment_and_reuses_a_gap)
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// 実体を線形領域へ置けなかった理由。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotPlaced {
    /// 連続した空きが足りない。
    Full,
    /// その実体は、もう置いてある。
    Twice,
    /// 長さが 0 か、揃えると表せない。
    BadLength,
    /// 台帳を伸ばせなかった。
    HostMemory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Placed {
    backing: BackingId,
    start: u64,
    /// 実体の長さ。
    len: u64,
    /// 占める長さ (揃えた後)。
    room: u64,
}

/// 実体を、一つの連続した領域の中へ重ならないように置く台帳。内容は持たない。
///
/// 置く位置と占める長さは、作る時に決めた粒度に揃える。空きは先頭から探す。
#[derive(Debug, PartialEq, Eq)]
pub struct LinearLayout {
    capacity: u64,
    align: PageSize,
    /// 位置の昇順 (空きを先頭から探す)。
    placed: List<Placed>,
    /// `placed` と同じものを実体の ID の昇順に並べた索引。表を埋めるたびに実体を引くので、二分探索で引く。
    by_backing: List<Placed>,
}

impl LinearLayout {
    /// `capacity` バイトの領域の台帳を作る。位置と長さは `align` に揃える。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 大きさ `capacity`、粒度 `align` の、何も置いていない台帳 @test(the_layout_places_first_fit_on_the_alignment_and_reuses_a_gap)
    #[must_use]
    pub const fn new(capacity: u64, align: PageSize) -> LinearLayout {
        LinearLayout { capacity, align, placed: List::new(), by_backing: List::new() }
    }

    /// 領域の大きさ。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 作る時に渡した大きさ @test(what_the_table_cannot_hold_goes_to_the_slow_path)
    #[must_use]
    pub const fn capacity(&self) -> u64 {
        self.capacity
    }

    /// `backing` を、長さ `len` で置く。置いた位置を返す。内容は変えない (消すのはホスト、
    /// [`LinearContents::zero`])。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 置いてあれば `Twice`、長さが 0 か揃えると溢れれば `BadLength`、連続した空きが無ければ `Full`、台帳を伸ばせなければ `HostMemory`
    /// - 後: 粒度に揃った、他のどの実体とも重ならず領域に収まる最も前の位置へ置き、その位置を返す @test(the_layout_places_first_fit_on_the_alignment_and_reuses_a_gap)
    /// - 変える: self.placed, self.by_backing
    /// - 失敗: 何も変えない @test(the_layout_places_first_fit_on_the_alignment_and_reuses_a_gap)
    pub fn place(&mut self, backing: BackingId, len: u64) -> Result<LinearOffset, NotPlaced> {
        let Err(indexed) = self.by_backing.as_slice().binary_search_by(|placed| placed.backing.cmp(&backing)) else {
            return Err(NotPlaced::Twice);
        };
        let mask = self.align.bytes().wrapping_sub(1);
        let room = len.checked_add(mask).map(|padded| padded & !mask).filter(|room| *room != 0).ok_or(NotPlaced::BadLength)?;
        // 先頭から、前の実体の終わりと次の実体の始まりの間を見る。
        let mut free_from = 0u64;
        let mut at = 0usize;
        for placed in self.placed.iter() {
            if placed.start.saturating_sub(free_from) >= room {
                break;
            }
            free_from = placed.start.saturating_add(placed.room);
            at = at.saturating_add(1);
        }
        if at == self.placed.len() && self.capacity.saturating_sub(free_from) < room {
            return Err(NotPlaced::Full);
        }
        // 二つの台帳を伸ばしてから入れる (片方だけに入った状態を残さない)。
        self.placed.reserve(1).map_err(|_| NotPlaced::HostMemory)?;
        self.by_backing.reserve(1).map_err(|_| NotPlaced::HostMemory)?;
        let entry = Placed { backing, start: free_from, len, room };
        self.placed.insert_within(at, entry, Invariant::MemFastPath).map_err(|_| NotPlaced::HostMemory)?;
        self.by_backing.insert_within(indexed, entry, Invariant::MemFastPath).map_err(|_| NotPlaced::HostMemory)?;
        Ok(LinearOffset(free_from))
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: `backing` を置いていなければ `None`
    /// - 後: `backing` の置き場所
    fn find(&self, backing: BackingId) -> Option<&Placed> {
        let at = self.by_backing.as_slice().binary_search_by(|placed| placed.backing.cmp(&backing)).ok()?;
        self.by_backing.get(at)
    }

    /// `backing` の位置と長さ。置いていなければ `None`。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `backing` を置いていなければ `None` @test(the_layout_places_first_fit_on_the_alignment_and_reuses_a_gap)
    /// - 後: `backing` を置いた位置と、実体の長さ (揃える前) @test(the_layout_places_first_fit_on_the_alignment_and_reuses_a_gap)
    #[must_use]
    pub fn locate(&self, backing: BackingId) -> Option<(LinearOffset, u64)> {
        self.find(backing).map(|placed| (LinearOffset(placed.start), placed.len))
    }

    /// `backing` を外す。[`crate::Effect::BackingReclaimed`] を受けたホストが呼ぶ。置いていた位置を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `backing` を置いていなければ `None` で、何も変えない @test(the_layout_places_first_fit_on_the_alignment_and_reuses_a_gap)
    /// - 後: `backing` を外し、置いていた位置を返す。空いた場所は次に置く実体が使える @test(the_layout_places_first_fit_on_the_alignment_and_reuses_a_gap)
    /// - 変える: self.placed, self.by_backing
    pub fn release(&mut self, backing: BackingId) -> Option<LinearOffset> {
        // 両方の台帳で位置を見つけてから外す (片方だけから外れた状態を残さない)。
        let at = self.by_backing.as_slice().binary_search_by(|placed| placed.backing.cmp(&backing)).ok()?;
        let start = self.by_backing.get(at)?.start;
        let place = self.placed.as_slice().binary_search_by(|placed| placed.start.cmp(&start)).ok()?;
        self.by_backing.remove(at)?;
        self.placed.remove(place).map(|placed| LinearOffset(placed.start))
    }

    /// 置いてある実体の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 置いてある実体の数 @test(the_layout_places_first_fit_on_the_alignment_and_reuses_a_gap)
    #[must_use]
    pub fn len(&self) -> usize {
        self.placed.len()
    }

    /// 何も置いていないか。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 置いてある実体が無いとき真 @test(the_layout_places_first_fit_on_the_alignment_and_reuses_a_gap)
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.placed.is_empty()
    }

    /// `backing` の `offset` から `len` バイトが、領域のどこにあるか。実体の外へ出るなら `None`。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `backing` を置いていないか、`offset` から `len` バイトが実体の外へ出るか、位置が `usize` に収まらなければ `None`
    /// - 後: その範囲の、領域の中の位置 @test(linear_contents_read_and_write_inside_the_backing_only)
    fn within(&self, backing: BackingId, offset: BackingOffset, len: usize) -> Option<core::ops::Range<usize>> {
        let placed = self.find(backing)?;
        let len = u64::try_from(len).ok()?;
        let end = offset.get().checked_add(len).filter(|end| *end <= placed.len)?;
        let from = usize::try_from(placed.start.checked_add(offset.get())?).ok()?;
        let until = usize::try_from(placed.start.checked_add(end)?).ok()?;
        Some(from..until)
    }
}

/// [`LinearLayout`] の台帳のとおりに、一つの領域を実体の内容として見せる。
#[derive(Debug)]
pub struct LinearContents<'a> {
    layout: &'a LinearLayout,
    bytes: &'a mut [u8],
}

impl<'a> LinearContents<'a> {
    /// 置いていない実体と、実体や領域の外へ出る範囲に返す番号。
    pub const OUTSIDE: HostError = HostError::new(1);

    /// `layout` のとおりに `bytes` を見せる。
    ///
    /// # 契約
    /// - 前: `bytes` は `layout` の領域である @caller
    /// - 後: `layout` のとおりに `bytes` を見せる (`bytes` を借りたまま返し、それを通して書く) @test(linear_contents_read_and_write_inside_the_backing_only)
    /// - 変える: bytes
    #[must_use]
    pub const fn new(layout: &'a LinearLayout, bytes: &'a mut [u8]) -> LinearContents<'a> {
        LinearContents { layout, bytes }
    }

    /// `backing` の内容を 0 にする。置いた直後に呼ぶ (前に置いてあった実体の内容が残っている)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `backing` を置いていないか、実体が `bytes` の外へ出れば `OUTSIDE`
    /// - 後: `backing` の内容の全てが 0 になる @test(linear_contents_read_and_write_inside_the_backing_only)
    /// - 変える: self.bytes
    /// - 失敗: 何も変えない @test(linear_contents_read_and_write_inside_the_backing_only)
    pub fn zero(&mut self, backing: BackingId) -> Result<(), HostError> {
        let (_, len) = self.layout.locate(backing).ok_or(Self::OUTSIDE)?;
        let len = usize::try_from(len).map_err(|_| Self::OUTSIDE)?;
        let range = self.layout.within(backing, BackingOffset::new(0), len).ok_or(Self::OUTSIDE)?;
        self.bytes.get_mut(range).ok_or(Self::OUTSIDE)?.fill(0);
        Ok(())
    }
}

impl Contents for LinearContents<'_> {
    fn read(&self, backing: BackingId, offset: BackingOffset, out: &mut [u8]) -> Result<(), HostError> {
        let range = self.layout.within(backing, offset, out.len()).ok_or(Self::OUTSIDE)?;
        out.copy_from_slice(self.bytes.get(range).ok_or(Self::OUTSIDE)?);
        Ok(())
    }

    fn write(&mut self, backing: BackingId, offset: BackingOffset, data: &[u8]) -> Result<(), HostError> {
        let range = self.layout.within(backing, offset, data.len()).ok_or(Self::OUTSIDE)?;
        self.bytes.get_mut(range).ok_or(Self::OUTSIDE)?.copy_from_slice(data);
        Ok(())
    }
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for u32 {}
    impl Sealed for u64 {}
}

/// 表の項目の一語。変換したコードの語の幅に合わせて `u32` (Wasm32) か `u64` を選ぶ。
pub trait TlbWord: Copy + Eq + core::fmt::Debug + sealed::Sealed {
    /// 頁の先頭の番地とは決して一致しない値。許可の無い側と、空の項目に入れる。
    const NEVER: Self;
    /// 0。
    const ZERO: Self;

    /// `value` がこの幅に収まれば、その値。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `value` がこの幅に収まらなければ `None`
    /// - 後: `value` と同じ値 @kani(a_tlb_entry_of_u32_hits_exactly_its_page) @kani(a_tlb_entry_of_u64_hits_exactly_its_page)
    fn narrow(value: u64) -> Option<Self>;

    /// `u64` へ広げる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 同じ値の `u64`。`narrow` の逆である @kani(a_tlb_entry_of_u32_hits_exactly_its_page) @kani(a_tlb_entry_of_u64_hits_exactly_its_page)
    fn widen(self) -> u64;

    /// 折り返しの足し算。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: この幅で折り返した和 @kani(a_tlb_entry_of_u32_hits_exactly_its_page) @kani(a_tlb_entry_of_u64_hits_exactly_its_page)
    #[must_use]
    fn wrapping_add(self, other: Self) -> Self;

    /// 折り返しの引き算。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: この幅で折り返した差 @kani(a_tlb_entry_of_u32_hits_exactly_its_page) @kani(a_tlb_entry_of_u64_hits_exactly_its_page)
    #[must_use]
    fn wrapping_sub(self, other: Self) -> Self;
}

impl TlbWord for u32 {
    const NEVER: u32 = 1;
    const ZERO: u32 = 0;

    fn narrow(value: u64) -> Option<u32> {
        u32::try_from(value).ok()
    }

    fn widen(self) -> u64 {
        u64::from(self)
    }

    fn wrapping_add(self, other: u32) -> u32 {
        u32::wrapping_add(self, other)
    }

    fn wrapping_sub(self, other: u32) -> u32 {
        u32::wrapping_sub(self, other)
    }
}

impl TlbWord for u64 {
    const NEVER: u64 = 1;
    const ZERO: u64 = 0;

    fn narrow(value: u64) -> Option<u64> {
        Some(value)
    }

    fn widen(self) -> u64 {
        self
    }

    fn wrapping_add(self, other: u64) -> u64 {
        u64::wrapping_add(self, other)
    }

    fn wrapping_sub(self, other: u64) -> u64 {
        u64::wrapping_sub(self, other)
    }
}

/// 表の一項目。並びは `read`、`write`、`addend` の順で、詰め物は無い (`u32` なら 12 バイト)。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TlbEntry<W> {
    read: W,
    write: W,
    addend: W,
}

const _: () = assert!(core::mem::size_of::<TlbEntry<u32>>() == 12 && core::mem::align_of::<TlbEntry<u32>>() == 4);
const _: () = assert!(core::mem::size_of::<TlbEntry<u64>>() == 24 && core::mem::align_of::<TlbEntry<u64>>() == 8);
const _: () = assert!(core::mem::offset_of!(TlbEntry<u32>, write) == 4 && core::mem::offset_of!(TlbEntry<u32>, addend) == 8);
const _: () = assert!(core::mem::offset_of!(TlbEntry<u64>, write) == 8 && core::mem::offset_of!(TlbEntry<u64>, addend) == 16);

impl<W: TlbWord> TlbEntry<W> {
    /// どのアドレスにも当たらない項目。
    pub const EMPTY: TlbEntry<W> = TlbEntry { read: W::NEVER, write: W::NEVER, addend: W::ZERO };

    /// 頁 `page` (先頭の番地と線形領域の中の位置) を写す項目。許さない側は当たらない値にする。
    /// 頁の先頭が頁の大きさに揃っていることと、頁の全体の位置が語に収まることは、[`TlbPage::new`] が
    /// 確かめてある (型が前提を持つ)。
    ///
    /// # 契約
    /// - 前: なし (前提は `TlbPage` が持つ) @type
    /// - 後: 許した側は `page` の頁の全てのアドレスで当たり、位置は頁の位置に頁の中の位置を足したもの。許さない側はどのアドレスでも当たらない @kani(a_tlb_entry_of_u32_hits_exactly_its_page) @kani(a_tlb_entry_of_u64_hits_exactly_its_page)
    pub(crate) fn filled(page: TlbPage<W>, readable: bool, writable: bool) -> TlbEntry<W> {
        let read = if readable { page.tag } else { W::NEVER };
        let write = if writable { page.tag } else { W::NEVER };
        TlbEntry { read, write, addend: page.position.wrapping_sub(page.tag) }
    }

    /// 読める頁の先頭の番地。読めなければ [`TlbWord::NEVER`]。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 読める頁の先頭の番地か `NEVER` @test(a_filled_page_is_hit_with_the_position_of_the_reference_path)
    #[must_use]
    pub const fn read(&self) -> W {
        self.read
    }

    /// 速い経路で書ける頁の先頭の番地。書けなければ [`TlbWord::NEVER`]。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 速い経路で書ける頁の先頭の番地か `NEVER` @test(a_filled_page_is_hit_with_the_position_of_the_reference_path)
    #[must_use]
    pub const fn write(&self) -> W {
        self.write
    }

    /// 線形領域の中の位置から、ゲストの番地を引いたもの (折り返し)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 頁の線形領域の中の位置から、頁の先頭の番地を引いたもの (折り返し) @kani(a_tlb_entry_of_u32_hits_exactly_its_page) @kani(a_tlb_entry_of_u64_hits_exactly_its_page)
    #[must_use]
    pub const fn addend(&self) -> W {
        self.addend
    }
}

/// `addr` を含む頁の先頭の番地。
///
/// # 契約
/// - 前: なし
/// - 後: `addr` を含む `page` の区切りの先頭 @kani(a_code_page_is_the_one_granule_that_holds_the_byte)
pub(crate) const fn page_base(page: PageSize, addr: u64) -> u64 {
    addr & !page.bytes().wrapping_sub(1)
}

/// 表に載せられる頁: 頁の先頭の番地 `tag` は頁の大きさに揃い、線形領域の中の位置 `position` から
/// 頁の終わりまでが語 `W` に収まる。[`TlbEntry::filled`] の前提を、作る時に確かめて持つ。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TlbPage<W> {
    tag: W,
    position: W,
}

impl<W: TlbWord> TlbPage<W> {
    /// 大きさ `page` の頁で、先頭の番地 `guest` が線形領域の位置 `position` にあるもの。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `guest` が `page` に揃っていないか、`guest` か頁の全体の位置 (`position` から `position + page - 1`) が語に収まらなければ `None` @test(a_table_page_is_made_only_from_an_aligned_page_that_fits_the_word) @kani(a_tlb_entry_of_u32_hits_exactly_its_page) @kani(a_tlb_entry_of_u64_hits_exactly_its_page)
    /// - 後: 先頭の番地と位置を語にしたもの @kani(a_tlb_entry_of_u32_hits_exactly_its_page) @kani(a_tlb_entry_of_u64_hits_exactly_its_page)
    pub(crate) fn new(page: PageSize, guest: u64, position: u64) -> Option<TlbPage<W>> {
        if page_base(page, guest) != guest {
            return None;
        }
        let last = position.checked_add(page.bytes().wrapping_sub(1))?;
        W::narrow(last)?;
        Some(TlbPage { tag: W::narrow(guest)?, position: W::narrow(position)? })
    }
}

/// 変換したコードが行うのと同じ照合。`tag` は項目の、アクセスの種類に合う側の値。`addr` の頁の先頭が
/// `tag` と同じなら、`addr` のバイトの位置を返す。
///
/// # 契約
/// - 前: なし
/// - 拒む: `addr` の頁の先頭が `tag` と違うか、`addr` がこの幅に収まらなければ `None`
/// - 後: `addr` に `addend` を足した、線形領域の中の位置 @kani(a_tlb_entry_of_u32_hits_exactly_its_page) @kani(a_tlb_entry_of_u64_hits_exactly_its_page)
pub(crate) fn landing<W: TlbWord>(page: PageSize, tag: W, addend: W, addr: u64) -> Option<W> {
    if W::narrow(page_base(page, addr)) != Some(tag) {
        return None;
    }
    Some(W::narrow(addr)?.wrapping_add(addend))
}

/// 実体の中の一つの頁。別名のどこから見ても同じ頁を指す。
///
/// 位置は、作った [`CodePages`] (または表) の粒度の倍数で、長さはその粒度である。頁は作った時の粒度を
/// 持ち、粒度の違う集まりは受け取らない (`CodePages::protect`)。同じ粒度の頁どうしは、同じバイトを
/// 含むとき、そのときだけ等しい (Kani: `a_code_page_is_the_one_granule_that_holds_the_byte`)。粒度の
/// 違う頁どうしは、[`BackingPage::overlaps`] が同じバイトを含むかを答える。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BackingPage {
    backing: BackingId,
    at: u64,
    granule: PageSize,
}

impl BackingPage {
    /// 実体。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 頁を含む実体 @test(a_page_holding_translated_code_is_never_written_through_the_table)
    #[must_use]
    pub const fn backing(&self) -> BackingId {
        self.backing
    }

    /// 頁の先頭の、実体の中の位置。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 頁の先頭の、実体の中の位置。作った集まりの粒度の倍数である @test(a_page_holding_translated_code_is_never_written_through_the_table)
    #[must_use]
    pub const fn offset(&self) -> BackingOffset {
        BackingOffset::new(self.at)
    }

    /// 頁の大きさ (作った集まりの粒度)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 頁を作った集まりか表の粒度 @test(code_pages_refuse_a_page_of_another_granule)
    #[must_use]
    pub const fn granule(&self) -> PageSize {
        self.granule
    }

    /// `other` と同じ実体の同じバイトを一つでも含むか。粒度が違ってもよい。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 同じ実体で、`[at, at + 粒度)` が重なるとき真 @test(code_pages_refuse_a_page_of_another_granule) @kani(pages_of_any_granules_overlap_exactly_when_they_share_a_byte)
    #[must_use]
    pub fn overlaps(&self, other: &BackingPage) -> bool {
        let end = |page: &BackingPage| page.at.saturating_add(page.granule.bytes());
        self.backing == other.backing && self.at < end(other) && other.at < end(self)
    }
}

/// 昇順の列へ、無ければ入れる。入れたら `true`。
///
/// # 契約
/// - 前: `list` は昇順で重複が無い @caller
/// - 拒む: 列を伸ばせなければ `Exhausted(HostMemory)`
/// - 後: `page` が無ければ順を保って入れて真、あれば何も変えず偽 @test(a_page_holding_translated_code_is_never_written_through_the_table)
/// - 変える: list.items
/// - 失敗: 何も変えない
fn insert_sorted(list: &mut List<BackingPage>, page: BackingPage) -> Result<bool, Error> {
    match list.as_slice().binary_search(&page) {
        Ok(_) => Ok(false),
        Err(at) => {
            list.insert(at, page, Invariant::MemFastPath)?;
            Ok(true)
        }
    }
}

/// 変換したコードの元になった実体の頁の集まり。ここにある頁へは、速い経路で書かせない。
///
/// 頁の大きさ (粒度) を一つ持つ。この集まりと一緒に使う表 ([`SoftTlb`]) は、頁の大きさがこの粒度と
/// 同じでなければ何も載せない ([`SoftTlb::fill`] が [`NotFast::Slow`] を返す)。
///
/// 集まりの識別と、頁を加えた回数 (変更の番号) を持つ。表は最後に合わせた識別と番号を覚え、
/// [`SoftTlb::sync`] と [`SoftTlb::fill`] がどちらかの違いに気づくと、全ての項目の書き込みの側を空ける。
/// 他の表へ [`SoftTlb::bar_writes`] を呼び忘れても、次に合わせたときに変換済みのコードの頁へは書けなくなる
/// (自前レビュー 538391c S5)。番号だけを比べると、別の集まりへ差し替えて同じ番号まで頁を加えたことを
/// 見分けられない (レビュー 3d324ba §2)。集まりは [`Kernel::code_pages`] だけが作り、識別は発行した
/// 実行インスタンスとその中の通し番号なので、二つの集まりが同じ識別を持つことはない。全てのコードを
/// 捨てるときは、作り直さずに [`CodePages::clear`] で空にする (識別と番号は続く)。
///
/// 外から作れないことは、次の試験が確かめる。
///
/// ```compile_fail
/// let _ = kome::CodePages::new(kome::PageSize::new(4096).unwrap());
/// ```
///
/// 頁を加えるのは [`SoftTlb::protect_code`] だけで、実行を確かめずに加える口は外から呼べない
/// (自前レビュー 282563c §N1)。
///
/// ```compile_fail
/// fn add(code: &mut kome::CodePages, page: kome::BackingPage) {
///     let _ = code.protect(page);
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct CodePages {
    granule: PageSize,
    pages: List<BackingPage>,
    /// 集まりの識別。
    set: CodeSet,
    /// 頁を加えた回数。
    changes: u64,
}

/// コードの頁の集まりの識別: 発行した実行インスタンスと、その中の通し番号 ([`Kernel::code_pages`])。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CodeSet {
    instance: InstanceId,
    serial: u64,
}

impl Kernel {
    /// 粒度 `granule` の、空のコードの頁の集まりを作る。集まりは、それまでに発行したどの集まりとも違う
    /// 識別を持つ (表は、合わせた集まりと違う集まりを渡されたことに気づく。レビュー 3d324ba §2)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 発行した数が `u64` で表せなくなれば `Exhausted(Identifiers)` @test(a_table_notices_a_code_set_swapped_for_another_with_the_same_change_number)
    /// - 後: 粒度 `granule` の空の集まり。識別は、この実行インスタンスと、それまでに発行した数より一つ大きい通し番号 @test(a_table_notices_a_code_set_swapped_for_another_with_the_same_change_number)
    /// - 変える: self.code_sets
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: なし
    /// - 不変: 二つの集まりが同じ識別を持たない @inv(MEM-4)
    pub fn code_pages(&mut self, granule: PageSize) -> Result<CodePages, Error> {
        let serial = self.code_sets.checked_add(1).ok_or(Error::Exhausted(Resource::Identifiers))?;
        self.code_sets = serial;
        Ok(CodePages { granule, pages: List::new(), set: CodeSet { instance: self.instance(), serial }, changes: 0 })
    }
}

impl CodePages {
    /// Kani の証明だけが、識別を問わない集まりを作る (頁の区切り方だけを示す)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 粒度 `granule` の空の集まり @kani(a_code_page_is_the_one_granule_that_holds_the_byte)
    #[cfg(kani)]
    pub(crate) const fn of(granule: PageSize) -> CodePages {
        CodePages { granule, pages: List::new(), set: CodeSet { instance: InstanceId::new(1), serial: 0 }, changes: 0 }
    }

    /// 全ての頁を外す (全てのコードを捨てた後)。集まりを作り直さないので、識別と変更の番号は続き、表の
    /// 覚えた番号と合わなくなることはない (外すだけで、書き込みの側を空ける必要は無い)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 頁が一つも無く、識別と変更の番号は変わらない。確保しない @test(clearing_code_pages_keeps_their_identity_and_change_number)
    /// - 変える: self.pages
    pub fn clear(&mut self) {
        self.pages.clear();
    }

    /// 頁の大きさ (粒度)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 作る時に渡した粒度 @test(a_table_with_another_page_size_never_writes_to_translated_code)
    #[must_use]
    pub const fn granule(&self) -> PageSize {
        self.granule
    }

    /// 実体の中の位置 `offset` のバイトを含む頁。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `offset` のバイトを含む、粒度で区切った頁。同じバイトを含むときだけ等しい @kani(a_code_page_is_the_one_granule_that_holds_the_byte)
    #[must_use]
    pub const fn page_of(&self, backing: BackingId, offset: BackingOffset) -> BackingPage {
        BackingPage { backing, at: page_base(self.granule, offset.get()), granule: self.granule }
    }

    /// `page` を加える。新しく加えたら `true`。外からは [`SoftTlb::protect_code`] だけを通す (実行の確かめを
    /// 飛ばして頁を加えさせない。自前レビュー 282563c §N1)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `page` の粒度がこの集まりの粒度と違えば `Refused(Misaligned)` @test(code_pages_refuse_a_page_of_another_granule)。集まりを伸ばせなければ `Exhausted(HostMemory)`。変更の番号が溢れれば `Refused(CodeChangesOverflow)` @test(a_table_notices_code_pages_added_through_another_table)
    /// - 後: `page` が入り、新しく入れたときだけ真で、そのとき変更の番号が一つ進む @test(a_page_holding_translated_code_is_never_written_through_the_table) @test(a_table_notices_code_pages_added_through_another_table)
    /// - 変える: self.pages, self.changes
    /// - 失敗: 何も変えない @test(a_page_holding_translated_code_is_never_written_through_the_table) @test(code_pages_refuse_a_page_of_another_granule)
    pub(crate) fn protect(&mut self, page: BackingPage) -> Result<bool, Error> {
        if page.granule != self.granule {
            return Err(Error::Refused(Refusal::Misaligned));
        }
        let changes = self.changes.checked_add(1).ok_or(Error::Refused(Refusal::CodeChangesOverflow))?;
        let added = insert_sorted(&mut self.pages, page)?;
        if added {
            self.changes = changes;
        }
        Ok(added)
    }

    /// 頁を加えた回数 (変更の番号)。表はこれを覚えて、増えたことに気づく。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 新しく頁を加えた回数 @test(a_table_notices_code_pages_added_through_another_table)
    #[must_use]
    pub const fn changes(&self) -> u64 {
        self.changes
    }

    /// `page` を外す (その頁のコードを全て捨てた後)。入っていたら `true`。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `page` が外れ、入っていたときだけ真。粒度の違う頁は入っていないので、何も外さず偽 @test(a_page_holding_translated_code_is_never_written_through_the_table) @test(code_pages_refuse_a_page_of_another_granule)
    /// - 変える: self.pages
    pub fn release(&mut self, page: BackingPage) -> bool {
        match self.pages.as_slice().binary_search(&page) {
            Ok(at) => self.pages.remove(at).is_some(),
            Err(_) => false,
        }
    }

    /// `backing` の頁を全て外す ([`crate::Effect::BackingReclaimed`] を受けた後)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `backing` の頁が一つも残らず、他の頁は残る @test(a_page_holding_translated_code_is_never_written_through_the_table)
    /// - 変える: self.pages
    pub fn forget(&mut self, backing: BackingId) {
        // 一度の走査で、`backing` の頁だけを外して残りを詰める (頁の数に比例。頁ごとに探し直さない)。
        self.pages.retain(|page| page.backing != backing);
    }

    /// `page` のバイトを一つでも含む頁が入っているか。粒度の違う頁を渡しても、含むバイトで答える
    /// (粒度の大きな頁には、入っている小さな頁のどれかと重なれば真)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `page` と同じバイトを含む頁が入っているとき真 @test(a_page_holding_translated_code_is_never_written_through_the_table) @test(code_pages_refuse_a_page_of_another_granule)
    #[must_use]
    pub fn holds(&self, page: BackingPage) -> bool {
        if page.granule == self.granule {
            return self.pages.as_slice().binary_search(&page).is_ok();
        }
        self.pages.iter().any(|held| held.overlaps(&page))
    }

    /// 入っている頁の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 入っている頁の数 @test(a_page_holding_translated_code_is_never_written_through_the_table)
    #[must_use]
    pub fn len(&self) -> usize {
        self.pages.len()
    }

    /// 空か。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 入っている頁が無いとき真 @test(a_page_holding_translated_code_is_never_written_through_the_table)
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }
}

/// コードを変換する側が、どの実行の中にいるか ([`SoftTlb::protect_code`])。実行権の数だけでは、呼ぶ側の実行と
/// ほかの worker の実行を見分けられない (自前レビュー 282563c §N1)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Translator<'a> {
    /// 貸した実行権の実行の中から変換する。その実行のスレッドは、表のプロセスのものでなければならない。
    Run(&'a RunPermit),
    /// どの実行の中でもない (ホストが実行の合間に変換する)。実行権を一つも貸していないときだけ守れる。
    Idle,
}

/// [`SoftTlb::sync`] が項目をどう変えたか。表の写しを持つ実行器は `Unchanged` のときだけ写しを使い続けてよい。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Synced {
    /// アドレス空間もコードの頁の集まりも覚えたものと同じで、項目を何も変えていない。
    Unchanged,
    /// アドレス空間は同じだが、コードの頁の集まりが変わったので、全ての項目の書き込みの側を空けた。
    WritesBarred,
    /// アドレス空間が覚えたものと違った (通知の取りこぼし、復元、プロセスの終了) ので、全ての項目を空にした。
    Flushed,
}

/// 表を埋められなかった理由。どれも、そのアクセスを基準の経路で行えば正しい結果になる。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotFast {
    /// kome の呼び出しの失敗 (古い ID など)。
    Kernel(Error),
    /// ゲストのアクセスの失敗。基準の経路と同じ失敗である。
    Fault(MemFault),
    /// 速い経路に載せない: 実体が線形領域に無い、位置が語の幅に収まらない、コードの頁への書き込み。
    Slow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Origin {
    /// ゲストの頁の先頭の番地。
    guest: u64,
    page: BackingPage,
    /// マッピングが読み出しを許すか。
    readable: bool,
    /// マッピングが書き込みを許すか。
    writable: bool,
}

/// 表の形が崩れているときの返事 (項目の位置が、項目の数を超えた)。
const BROKEN: NotFast = NotFast::Kernel(Error::Broken(Invariant::MemFastPath));

/// プロセスごとの、ゲストの頁から線形領域の中の位置への覚え書き (直接写像)。
///
/// 項目の列は作る時に一度だけ確保し、動かさない。変換したコードは [`SoftTlb::entries`] の番地を
/// 埋め込んでよい。
#[derive(Debug)]
pub struct SoftTlb<W: TlbWord> {
    process: ProcessId,
    page: PageSize,
    /// 作る時に全ての項目を並べ、その後は数を変えない (番地が動かない)。
    entries: List<TlbEntry<W>>,
    /// 項目ごとの、埋めた元。空の項目は `None`。
    origins: List<Option<Origin>>,
    /// 前に [`SoftTlb::take_dirty`] を呼んでから、速い経路で書けるようにした頁 (昇順)。
    dirty: List<BackingPage>,
    /// 項目が合っているアドレス空間: 実行インスタンスと世代。分からなければ `None` (項目は空)。
    /// 通知の世代が続いていなければ、通知を取りこぼしたので全てを空にする (レビュー 38ccff8 §B)。
    seen: Option<(InstanceId, MapGen)>,
    /// 書き込みの側が合っているコードの頁の集まりの識別と変更の番号 ([`CodePages::changes`])。分からなければ `None`。
    code_seen: Option<(CodeSet, u64)>,
    /// 項目を変えた回数 ([`SoftTlb::edits`])。
    edits: u64,
}

impl<W: TlbWord> SoftTlb<W> {
    /// `process` の表を、頁の大きさ `page`、項目の数 `slots` で作る。
    ///
    /// `slots` は 2 の冪、`page` は 2 バイト以上でなければならない (`Refused(Misaligned)`)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `slots` が 2 の冪でないか、`page` が 2 バイトより小さければ `Refused(Misaligned)`。項目を確保できなければ `Exhausted(HostMemory)` @test(what_the_table_cannot_hold_goes_to_the_slow_path)
    /// - 後: 全ての項目が空で、書かれた頁の覚えも空の表 @test(a_filled_page_is_hit_with_the_position_of_the_reference_path)
    pub fn new(process: ProcessId, page: PageSize, slots: usize) -> Result<SoftTlb<W>, Error> {
        if !slots.is_power_of_two() || page.bytes() < 2 {
            return Err(Error::Refused(Refusal::Misaligned));
        }
        Ok(SoftTlb { process, page, entries: List::filled(TlbEntry::EMPTY, slots)?, origins: List::filled(None, slots)?, dirty: List::new(), seen: None, code_seen: None, edits: 0 })
    }

    /// このプロセスの表である。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 作る時に渡したプロセス @test(a_change_of_the_address_space_empties_exactly_the_pages_it_covers)
    #[must_use]
    pub const fn process(&self) -> ProcessId {
        self.process
    }

    /// 頁の大きさ。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 作る時に渡した頁の大きさ @test(a_table_with_another_page_size_never_writes_to_translated_code)
    #[must_use]
    pub const fn page(&self) -> PageSize {
        self.page
    }

    /// 項目を変えた回数。項目を一つでも変えうる操作は数を進め、何も変えなかった `sync`・通知・`drop_range` は
    /// 進めない。表の写しを持つ実行器は、写した時と同じ数なら写し直さなくてよい。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 項目を変えた回数。同じ数を返した二つの時点の間で、項目は一つも変わっていない @test(a_table_counts_every_edit_of_its_entries)
    #[must_use]
    pub const fn edits(&self) -> u64 {
        self.edits
    }

    /// 項目を変えたことを数える (一周しない: u64)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 項目を変えた回数が一つ進む @test(a_table_counts_every_edit_of_its_entries)
    /// - 変える: self.edits
    fn edited(&mut self) {
        self.edits = self.edits.wrapping_add(1);
    }

    /// 項目の列。変換したコードは、この列の番地と [`TlbEntry`] の並びを使って直接読む。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 項目の列。数と番地は作った時から変わらない @test(a_filled_page_is_hit_with_the_position_of_the_reference_path)
    #[must_use]
    pub fn entries(&self) -> &[TlbEntry<W>] {
        self.entries.as_slice()
    }

    /// `addr` を含む頁の先頭の番地。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `addr` を含む表の頁の先頭 @kani(a_code_page_is_the_one_granule_that_holds_the_byte)
    const fn base(&self, addr: u64) -> u64 {
        page_base(self.page, addr)
    }

    /// `addr` の項目の位置: 頁の番号の下位。公開した式 `(addr / P) & (N - 1)` を、64 ビットのまま
    /// 計算してから `usize` へ移す。マスクした値は項目の数より小さいので、32 ビットの `usize`
    /// (Wasm32) にも必ず収まる。先に `usize` へ移すと、32 ビットを超える頁の番号の下位が失われる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 項目の数から 1 を引いた値が `u64` に収まらなければ `None` (`usize` が 64 ビットを超える対象だけ)
    /// - 後: 項目の数より小さい、`addr` の頁の番号の下位。変換したコードが使う公開した式と同じ値 @test(the_slot_is_the_published_formula_even_above_four_gigabytes) @test(a_filled_page_is_hit_with_the_position_of_the_reference_path)
    fn slot(&self, addr: u64) -> Option<usize> {
        let number = addr.wrapping_shr(self.page.bytes().trailing_zeros());
        let mask = u64::try_from(self.entries.len().wrapping_sub(1)).ok()?;
        usize::try_from(number & mask).ok()
    }

    /// 変換したコードが行うのと同じ照合。当たれば、`addr` のバイトの線形領域の中の位置を返す。
    /// 実行のためのアクセスは、表では扱わない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 実行のためのアクセスか、`addr` の頁の項目の `access` の側が当たらなければ `None` @test(a_filled_page_is_hit_with_the_position_of_the_reference_path)
    /// - 後: 基準の経路が `addr` に届ける実体の位置の、線形領域の中の位置 @inv(MEM-4) @test(every_property_holds_for_any_operation_sequence)
    #[must_use]
    pub fn probe(&self, addr: GuestAddr, access: Access) -> Option<LinearOffset> {
        let entry = self.entries.get(self.slot(addr.get())?)?;
        let tag = match access {
            Access::Read => entry.read,
            Access::Write => entry.write,
            Access::Execute => return None,
        };
        landing(self.page, tag, entry.addend, addr.get()).map(|position| LinearOffset(position.widen()))
    }

    /// `addr` を含む頁の項目を、基準の経路と同じ判定で埋める。`access` が許されなければ、基準の経路と
    /// 同じ失敗を返し、表は変えない。
    ///
    /// 書き込みで埋めた頁は、書かれたものとして覚える ([`SoftTlb::take_dirty`])。読み出しで埋めた
    /// 項目は、その頁がまだ書かれていなければ、書き込みの側を空けておく (最初の書き込みがここへ来る)。
    ///
    /// 表の頁の大きさが `code` の粒度と違うとき、頁の実体の中の位置がその粒度に揃っていないときは、
    /// 載せない ([`NotFast::Slow`])。コードの頁と表の頁が同じ区切りでなければ、同じバイトを含む頁を
    /// 見分けられないからである。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 基準の経路が拒むなら同じ `Kernel` か `Fault`。表に載せられない頁や、コードの頁への書き込みは `Slow` @test(a_fill_fails_exactly_as_the_reference_path_does) @test(what_the_table_cannot_hold_goes_to_the_slow_path)
    /// - 後: `addr` の頁の項目が、基準の経路と同じ実体の位置へ写り、許された側だけが当たる。コードの頁と、まだ書かれていない頁は書き込みの側が当たらない。書き込みで埋めた頁は書かれた頁に入る @inv(MEM-4) @test(a_filled_page_is_hit_with_the_position_of_the_reference_path) @test(a_page_holding_translated_code_is_never_written_through_the_table)
    /// - 変える: self.entries, self.edits, self.origins, self.dirty, self.seen, self.code_seen
    /// - 失敗: 変えうる self.entries, self.edits, self.origins, self.seen, self.code_seen — 項目が今のアドレス空間と合っていなかった (通知を取りこぼした、別の実行インスタンス) なら、拒む前に全てを空にしている。コードの頁の変更の番号が違えば、書き込みの側を空けている。合っていたなら何も変えない @test(a_fill_fails_exactly_as_the_reference_path_does) @test(a_table_that_missed_a_change_empties_itself_before_it_is_used)
    /// - 順序: 埋める前に [`SoftTlb::sync`] で今のアドレス空間と合わせる @test(a_table_that_missed_a_change_empties_itself_before_it_is_used)
    pub fn fill(&mut self, kernel: &Kernel, layout: &LinearLayout, code: &CodePages, addr: GuestAddr, access: Access) -> Result<TlbEntry<W>, NotFast> {
        // 合わせる (`sync`) のと引くのを、プロセスの一度の引き当てで済ませる。
        let (generation, found) = match kernel.fast_lookup(self.process, addr, access) {
            Ok(looked) => looked,
            Err(error) => {
                self.align(None);
                return Err(NotFast::Kernel(error));
            }
        };
        self.align(Some((kernel.instance(), generation)));
        self.align_code(code);
        let (origin, position) = self.resolve(layout, addr, found.map_err(NotFast::Fault)?)?;
        let slot = self.slot(addr.get()).ok_or(BROKEN)?;
        if self.page != code.granule || page_base(code.granule, origin.page.at) != origin.page.at {
            return Err(NotFast::Slow);
        }
        let span = TlbPage::<W>::new(self.page, origin.guest, position).ok_or(NotFast::Slow)?;
        let barred = code.holds(origin.page);
        if access == Access::Write {
            if barred {
                return Err(NotFast::Slow);
            }
            insert_sorted(&mut self.dirty, origin.page).map_err(|_| NotFast::Slow)?;
        }
        let written = self.dirty.as_slice().binary_search(&origin.page).is_ok();
        let entry = TlbEntry::filled(span, origin.readable, origin.writable && !barred && written);
        // 項目の位置は、項目の数より小さい (`slot`)。
        *self.entries.get_mut(slot).ok_or(BROKEN)? = entry;
        *self.origins.get_mut(slot).ok_or(BROKEN)? = Some(origin);
        self.edited();
        Ok(entry)
    }

    /// `addr` を含む頁の元と、頁の先頭の線形領域の中の位置。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 基準の経路が拒むなら同じ `Kernel` か `Fault`。頁の全体が一つのマッピングと線形領域の一つの実体の中に無ければ `Slow`
    /// - 後: `addr` の頁の元と、頁の先頭の線形領域の中の位置 @test(a_fill_fails_exactly_as_the_reference_path_does) @test(what_the_table_cannot_hold_goes_to_the_slow_path)
    fn resolve(&self, layout: &LinearLayout, addr: GuestAddr, mapping: MappingInfo) -> Result<(Origin, u64), NotFast> {
        let guest = self.base(addr.get());
        // 頁の全体が、一つのマッピングと一つの実体の中にある。
        let whole = GuestRange::new(GuestAddr::new(guest), self.page.bytes()).ok_or(NotFast::Slow)?;
        if !mapping.range().contains(whole.start()) || !mapping.range().contains(whole.last()) {
            return Err(NotFast::Slow);
        }
        let MapSource::Backing { backing, offset } = mapping.source() else { return Err(NotFast::Slow) };
        // 頁の先頭の、実体の中の位置 (マッピングが見せる実体の位置に、マッピングの先頭からのずれを足したもの)。
        let skipped = guest.checked_sub(mapping.range().start().get()).ok_or(NotFast::Slow)?;
        let at = offset.get().checked_add(skipped).ok_or(NotFast::Slow)?;
        let (start, len) = layout.locate(backing).ok_or(NotFast::Slow)?;
        if at.checked_add(self.page.bytes()).is_none_or(|end| end > len) {
            return Err(NotFast::Slow);
        }
        let position = start.get().checked_add(at).ok_or(NotFast::Slow)?;
        let prot = mapping.prot();
        let origin = Origin { guest, page: BackingPage { backing, at, granule: self.page }, readable: prot.allows(Access::Read), writable: prot.allows(Access::Write) };
        Ok((origin, position))
    }

    /// `addr` のコードを変換する前に呼ぶ。`addr` を含む実体の頁 (`code` の粒度で区切ったもの) を
    /// `code` に加え、この表の書き込みの側を空ける。返した頁を見せている他のプロセスの表には、
    /// [`SoftTlb::bar_writes`] を呼ぶ。
    ///
    /// 変換する側がどの実行の中にいるかを `by` で示す ([`Translator`])。その実行のほかに実行権を貸している間は
    /// 拒む。他の worker は、自分の表の書き込みの項目を通して、守る前の頁へ錠の外で書ける。次に表を合わせる
    /// ([`SoftTlb::sync`]) までの書き込みは、変換済みのコードに反映されない (自前レビュー e1d5472 §S1)。
    /// worker が複数のホストは、他の実行を止めて (中断を求め、実行権が返るのを待って) から呼ぶ。
    /// 実行権の数だけで判断すると、実行の外から呼んだときに、ほかの worker の実行一つを呼ぶ側の実行と取り違える
    /// (自前レビュー 282563c §N1)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `by` が `Run` で、その実行権をこの `Kernel` が貸していなければ `Kernel(Foreign)` か `Kernel(Refused(StalePermit))`、その実行のプロセスが表のプロセスでなければ `Kernel(Refused(RunOfAnotherProcess))` @test(code_is_protected_only_from_inside_the_one_run_of_its_process)。`by` の実行のほかに実行権を貸していれば `Kernel(Refused(CodeWritersRunning))` @test(code_is_not_protected_while_another_worker_runs) @test(code_is_protected_only_from_inside_the_one_run_of_its_process)。基準の経路が実行を拒むなら同じ `Kernel` か `Fault`。集まりを伸ばせなければ `Kernel(Exhausted(HostMemory))` @test(a_fill_fails_exactly_as_the_reference_path_does) @test(a_page_holding_translated_code_is_never_written_through_the_table)
    /// - 後: `addr` を含む実体の頁が `code` に入り、この表のその頁の書き込みの側は当たらない。その頁を返す @test(a_page_holding_translated_code_is_never_written_through_the_table)
    /// - 変える: self.entries, self.edits, self.code_seen, code.pages, code.changes
    /// - 失敗: 何も変えない @test(a_fill_fails_exactly_as_the_reference_path_does) @test(code_is_protected_only_from_inside_the_one_run_of_its_process)
    pub fn protect_code(&mut self, kernel: &Kernel, code: &mut CodePages, addr: GuestAddr, by: Translator<'_>) -> Result<BackingPage, NotFast> {
        let own = match by {
            Translator::Run(permit) => {
                kernel.lent(permit).map_err(NotFast::Kernel)?;
                if permit.process() != self.process {
                    return Err(NotFast::Kernel(Error::Refused(Refusal::RunOfAnotherProcess)));
                }
                1
            }
            Translator::Idle => 0,
        };
        if kernel.running_count() > own {
            return Err(NotFast::Kernel(Error::Refused(Refusal::CodeWritersRunning)));
        }
        let one = GuestRange::new(addr, 1).ok_or(NotFast::Slow)?;
        let span = kernel.translate(self.process, one, Access::Execute).map_err(NotFast::Kernel)?.map_err(NotFast::Fault)?;
        let page = code.page_of(span.backing(), span.offset());
        let before = (code.set, code.changes());
        let added = code.protect(page).map_err(NotFast::Kernel)?;
        self.bar_writes(page);
        // この表が直前の集まりと番号に合っていたなら、増えたのは今加えた頁だけで、それは空けた。合っていなければ、
        // 次に合わせるときに全ての書き込みの側を空ける。
        if added && self.code_seen == Some(before) {
            self.code_seen = Some((code.set, code.changes()));
        }
        Ok(page)
    }

    /// `page` のバイトを一つでも写している項目の、書き込みの側を空ける。読み出しの側は残す。
    /// `page` の粒度が表の頁の大きさと違っても、重なる項目を全て空ける。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `page` と同じバイトを写す項目の書き込みの側が当たらず、読み出しの側と他の項目は変わらない @test(a_table_with_another_page_size_never_writes_to_translated_code) @test(code_pages_refuse_a_page_of_another_granule)
    /// - 変える: self.entries, self.edits
    pub fn bar_writes(&mut self, page: BackingPage) {
        let mut barred = false;
        for (entry, origin) in self.entries.iter_mut().zip(self.origins.iter()) {
            if origin.is_some_and(|origin| origin.page.overlaps(&page)) {
                entry.write = W::NEVER;
                barred = true;
            }
        }
        if barred {
            self.edited();
        }
    }

    /// 前に呼んでから速い経路で書けるようにした頁を `visit` へ渡し、覚えを消す。全ての項目の書き込みの
    /// 側を空けるので、次の書き込みはもう一度 [`SoftTlb::fill`] へ来る。
    ///
    /// 遅い経路 ([`crate::guest_write`]) で書いた範囲は、ここには入らない (呼んだホストが知っている)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 書かれた頁を一度ずつ `visit` へ渡して覚えを空にし、全ての項目の書き込みの側が当たらない @test(a_filled_page_is_hit_with_the_position_of_the_reference_path)
    /// - 変える: self.dirty, self.entries, self.edits
    pub fn take_dirty(&mut self, mut visit: impl FnMut(BackingPage)) {
        while let Some(page) = self.dirty.pop() {
            visit(page);
        }
        for entry in self.entries.iter_mut() {
            entry.write = W::NEVER;
        }
        self.edited();
    }

    /// 項目を `kernel` の今のアドレス空間に合わせる。最後に合わせた (通知を受けた) 実行インスタンスと世代が
    /// 今と違えば、通知を取りこぼしている (観測の無い `map`・`unmap`・`protect`、写しからの復元、
    /// プロセスの終了) ので、全ての項目を空にする。項目を変えたかを [`Synced`] で返す (表の写しを持つ実行器は、
    /// [`Synced::Unchanged`] なら写し直さなくてよい)。
    ///
    /// 当たった項目は照合なしで使われるので、実行器は実行を始めるたびに、変換したコードが表を読む前に
    /// これを呼ぶ (実行の間はアドレス空間が変わらない。変えるのは単一 writer で、その間は実行していない)。
    ///
    /// 同じく、`code` に表が知らない頁が加わっていれば (他の表を通して加えた)、全ての項目の書き込みの側を空ける。
    /// 引数に取るので、コードの頁の集まりを渡し忘れることはできない (自前レビュー 538391c S5)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 項目は `kernel` の今のアドレス空間と合っている。合っていなかった (世代か実行インスタンスが違う、プロセスが無い) なら全ての項目を空にして `Flushed`。`code` の変更の番号が覚えたものと違えば、全ての項目の書き込みの側を空けて番号を覚え、空にしていなければ `WritesBarred`。どちらでもなければ項目を何も変えずに `Unchanged` @test(a_table_that_missed_a_change_empties_itself_before_it_is_used) @test(a_table_notices_code_pages_added_through_another_table)
    /// - 変える: self.entries, self.edits, self.origins, self.seen, self.code_seen
    pub fn sync(&mut self, kernel: &Kernel, code: &CodePages) -> Synced {
        let flushed = self.align(kernel.map_generation(self.process).ok().map(|generation| (kernel.instance(), generation)));
        let barred = self.align_code(code);
        match (flushed, barred) {
            (true, _) => Synced::Flushed,
            (false, true) => Synced::WritesBarred,
            (false, false) => Synced::Unchanged,
        }
    }

    /// 書き込みの側を `code` の今の変更の番号に合わせる。違えば全ての項目の書き込みの側を空ける。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 番号が覚えたものと違えば全ての項目の書き込みの側が当たらず真、同じなら何も変えずに偽。どちらも番号を覚える @test(a_table_notices_code_pages_added_through_another_table)
    /// - 変える: self.entries, self.edits, self.code_seen
    fn align_code(&mut self, code: &CodePages) -> bool {
        let now = (code.set, code.changes());
        let stale = self.code_seen != Some(now);
        if stale {
            for entry in self.entries.iter_mut() {
                entry.write = W::NEVER;
            }
            self.code_seen = Some(now);
            self.edited();
        }
        stale
    }

    /// 項目を、今のアドレス空間 `now` (実行インスタンスと世代。プロセスが無ければ `None`) に合わせる。
    /// 合っていなかったら全てを空にして真。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `now` が覚えたものと違うか `None` なら全ての項目を空にして真、同じなら何も変えずに偽。どちらも `now` を覚える @test(a_table_that_missed_a_change_empties_itself_before_it_is_used)
    /// - 変える: self.entries, self.edits, self.origins, self.seen
    fn align(&mut self, now: Option<(InstanceId, MapGen)>) -> bool {
        let stale = now.is_none() || now != self.seen;
        if stale {
            self.flush();
        }
        self.seen = now;
        stale
    }

    /// 全ての項目を空にする。写しから復元した後と、線形領域の中で実体を動かした後に呼ぶ。
    /// 書かれた頁の覚えは残す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 全ての項目が空になり、書かれた頁の覚えは残る。次の [`SoftTlb::sync`] までは、どのアドレス空間に合わせたかを忘れる @test(a_change_of_the_address_space_empties_exactly_the_pages_it_covers)
    /// - 変える: self.entries, self.edits, self.origins, self.seen
    pub fn flush(&mut self) {
        for (entry, origin) in self.entries.iter_mut().zip(self.origins.iter_mut()) {
            *entry = TlbEntry::EMPTY;
            *origin = None;
        }
        self.seen = None;
        self.edited();
    }

    /// `range` に重なる頁の項目を空にする。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `range` に重なる頁の項目だけが空になる @test(a_change_of_the_address_space_empties_exactly_the_pages_it_covers)
    /// - 変える: self.entries, self.edits, self.origins
    fn drop_range(&mut self, range: GuestRange) {
        let (first, last) = (self.base(range.start().get()), self.base(range.last().get()));
        let shift = self.page.bytes().trailing_zeros();
        let pages = last.wrapping_sub(first).wrapping_shr(shift);
        let mut dropped = false;
        if usize::try_from(pages).is_ok_and(|pages| pages < self.entries.len()) {
            // 範囲の頁が項目の数より少なければ、それぞれの頁の項目だけを見る (頁は一つの項目にしか入らない)。
            for number in first.wrapping_shr(shift)..=last.wrapping_shr(shift) {
                let guest = number.wrapping_shl(shift);
                let Some(slot) = self.slot(guest) else { continue };
                if let (Some(entry), Some(origin)) = (self.entries.get_mut(slot), self.origins.get_mut(slot))
                    && origin.is_some_and(|origin| origin.guest == guest)
                {
                    *entry = TlbEntry::EMPTY;
                    *origin = None;
                    dropped = true;
                }
            }
        } else {
            for (entry, origin) in self.entries.iter_mut().zip(self.origins.iter_mut()) {
                if origin.is_some_and(|origin| first <= origin.guest && origin.guest <= last) {
                    *entry = TlbEntry::EMPTY;
                    *origin = None;
                    dropped = true;
                }
            }
        }
        if dropped {
            self.edited();
        }
    }
}

impl<W: TlbWord> SpaceObserver for SoftTlb<W> {
    fn changed(&mut self, process: ProcessId, generation: MapGen, change: MapChange) {
        if process != self.process {
            return;
        }
        // 変更は世代を一つずつ進める。直前に合わせた世代の次でなければ、間の変更の通知を取りこぼしている。
        let follows = self.seen.and_then(|(instance, seen)| seen.get().checked_add(1).filter(|next| *next == generation.get()).map(|_| instance));
        let Some(instance) = follows else {
            self.flush();
            return;
        };
        self.seen = Some((instance, generation));
        match change {
            // 空いていた範囲に、埋めた項目は無い。
            MapChange::Mapped { .. } => {}
            MapChange::Unmapped { range } | MapChange::Protected { range, .. } => self.drop_range(range),
        }
    }

    fn cleared(&mut self, process: ProcessId) {
        if process == self.process {
            self.flush();
            while self.dirty.pop().is_some() {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addr::{AddrWidth, Prot};
    use crate::backend::{map_observed, protect_observed, unmap_observed};
    use crate::kernel::InstanceId;
    use crate::limits::Limits;
    use crate::mem::MemFaultKind;

    const PAGE: u64 = 0x1000;

    fn page() -> PageSize {
        PageSize::new(PAGE).unwrap()
    }

    fn range(start: u64, len: u64) -> GuestRange {
        GuestRange::new(GuestAddr::new(start), len).unwrap()
    }

    /// プロセス一つと、線形領域に置いた 4 頁の実体一つ。
    fn world() -> (Kernel, ProcessId, BackingId, LinearLayout) {
        let mut kernel = Kernel::new(InstanceId::new(1), Limits::DEFAULT).unwrap().0;
        let (process, _) = kernel.create_process(AddrWidth::Bits32, page()).unwrap();
        let backing = kernel.create_backing(process, 4 * PAGE).unwrap();
        let mut layout = LinearLayout::new(16 * PAGE, page());
        // 先に別の実体を置いて、位置が 0 にならないようにする。
        let filler = kernel.create_backing(process, 2 * PAGE).unwrap();
        assert_eq!(layout.place(filler, 2 * PAGE), Ok(LinearOffset::new(0)));
        assert_eq!(layout.place(backing, 4 * PAGE), Ok(LinearOffset::new(2 * PAGE)));
        (kernel, process, backing, layout)
    }

    fn backed(backing: BackingId, offset: u64) -> MapSource {
        MapSource::Backing { backing, offset: BackingOffset::new(offset) }
    }

    #[test]
    fn the_layout_places_first_fit_on_the_alignment_and_reuses_a_gap() {
        let mut kernel = Kernel::new(InstanceId::new(1), Limits::DEFAULT).unwrap().0;
        let (process, _) = kernel.create_process(AddrWidth::Bits32, page()).unwrap();
        let ids: Vec<BackingId> = (0..5).map(|_| kernel.create_backing(process, PAGE).unwrap()).collect();
        let mut layout = LinearLayout::new(8 * PAGE, page());
        assert!(layout.is_empty());
        assert_eq!(layout.capacity(), 8 * PAGE);
        // 長さは粒度に切り上げて場所を取る。実体の長さそのものは覚えている。
        assert_eq!(layout.place(ids[0], 1), Ok(LinearOffset::new(0)));
        assert!(!layout.is_empty());
        assert_eq!(layout.place(ids[1], 2 * PAGE + 1), Ok(LinearOffset::new(PAGE)));
        assert_eq!(layout.place(ids[2], PAGE), Ok(LinearOffset::new(4 * PAGE)));
        assert_eq!(layout.locate(ids[1]), Some((LinearOffset::new(PAGE), 2 * PAGE + 1)));
        assert_eq!((layout.place(ids[1], PAGE), layout.place(ids[3], 0), layout.place(ids[3], u64::MAX)), (Err(NotPlaced::Twice), Err(NotPlaced::BadLength), Err(NotPlaced::BadLength)));
        // 残りは 3 頁。4 頁は置けず、置けなかった台帳は変わらない。
        assert_eq!(layout.place(ids[3], 3 * PAGE + 1), Err(NotPlaced::Full));
        assert_eq!((layout.len(), layout.locate(ids[3])), (3, None));
        // 外した所の空きに収まるものは、そこへ入る。収まらないものは後ろへ行く。
        assert_eq!(layout.release(ids[1]), Some(LinearOffset::new(PAGE)));
        assert_eq!(layout.release(ids[1]), None);
        assert_eq!(layout.place(ids[3], 3 * PAGE), Ok(LinearOffset::new(PAGE)));
        assert_eq!(layout.place(ids[4], 3 * PAGE), Ok(LinearOffset::new(5 * PAGE)));
        assert_eq!(layout.release(ids[3]), Some(LinearOffset::new(PAGE)));
        assert_eq!(layout.place(ids[1], 4 * PAGE), Err(NotPlaced::Full));
        assert_eq!(layout.place(ids[1], 3 * PAGE), Ok(LinearOffset::new(PAGE)));
    }

    /// 実体の ID の索引と位置の台帳は、置く・外すをどの順で繰り返しても同じものを指す。ID の順と
    /// 位置の順が食い違う並び (後で作った実体が前の空きへ入る) を含む。
    #[test]
    fn the_layout_finds_every_backing_by_its_id_after_any_order_of_changes() {
        let mut kernel = Kernel::new(InstanceId::new(1), Limits::DEFAULT).unwrap().0;
        let (process, _) = kernel.create_process(AddrWidth::Bits32, page()).unwrap();
        let ids: Vec<BackingId> = (0..48).map(|_| kernel.create_backing(process, PAGE).unwrap()).collect();
        let mut layout = LinearLayout::new(40 * PAGE, page());
        let mut model: Vec<(BackingId, u64, u64)> = Vec::new();
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..crate::tests::rounds_or(4000, 600) {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            let id = ids[usize::try_from(state >> 58).unwrap() % ids.len()];
            let pages = (state >> 40) % 3 + 1;
            let placed = model.iter().position(|(backing, _, _)| *backing == id);
            if let Some(at) = placed {
                let (_, start, _) = model.remove(at);
                assert_eq!(layout.release(id), Some(LinearOffset::new(start)));
            } else {
                // モデルの最初の空き。
                let mut sorted: Vec<(u64, u64)> = model.iter().map(|(_, start, len)| (*start, *len)).collect();
                sorted.sort_unstable();
                let (mut free, mut gap) = (0u64, false);
                for (start, len) in &sorted {
                    if start - free >= pages * PAGE {
                        gap = true;
                        break;
                    }
                    free = start + len;
                }
                let fits = gap || free + pages * PAGE <= 40 * PAGE;
                match layout.place(id, pages * PAGE) {
                    Ok(at) => {
                        assert!(fits, "モデルでは入らない {id:?}");
                        assert_eq!(at, LinearOffset::new(free));
                        model.push((id, free, pages * PAGE));
                    }
                    Err(NotPlaced::Full) => assert!(!fits, "モデルでは入る {id:?}"),
                    Err(other) => panic!("{other:?}"),
                }
            }
            assert_eq!(layout.len(), model.len());
            for backing in &ids {
                let expected = model.iter().find(|(id, _, _)| id == backing).map(|(_, start, len)| (LinearOffset::new(*start), *len));
                assert_eq!(layout.locate(*backing), expected);
            }
        }
    }

    #[test]
    fn linear_contents_read_and_write_inside_the_backing_only() {
        let (_kernel, _process, backing, layout) = world();
        let mut bytes = vec![0xEEu8; 16 * 0x1000];
        let mut contents = LinearContents::new(&layout, &mut bytes);
        contents.zero(backing).unwrap();
        contents.write(backing, BackingOffset::new(PAGE - 1), &[1, 2, 3]).unwrap();
        let mut out = [9u8; 5];
        contents.read(backing, BackingOffset::new(PAGE - 2), &mut out).unwrap();
        assert_eq!(out, [0, 1, 2, 3, 0]);
        // 実体の外へ出る範囲と、置いていない実体は断る。何も変えない。
        let outside = Err(LinearContents::OUTSIDE);
        assert_eq!(contents.read(backing, BackingOffset::new(4 * PAGE - 1), &mut [0u8; 2]), outside);
        assert_eq!(contents.write(backing, BackingOffset::new(4 * PAGE), &[1]), outside);
        assert_eq!(contents.write(backing, BackingOffset::new(u64::MAX), &[1]), outside);
        let mut other = LinearLayout::new(16 * PAGE, page());
        let _ = &mut other;
        let mut elsewhere = vec![0u8; 16];
        let mut unplaced = LinearContents::new(&other, &mut elsewhere);
        assert_eq!((unplaced.zero(backing), unplaced.read(backing, BackingOffset::new(0), &mut [0u8; 1])), (outside, outside));
        // 領域が台帳より短ければ、領域の外も断る。
        let mut short = vec![0u8; 0x2800];
        let mut cut = LinearContents::new(&layout, &mut short);
        assert_eq!((cut.zero(backing), cut.write(backing, BackingOffset::new(PAGE), &[1])), (outside, outside));
        cut.write(backing, BackingOffset::new(0), &[7]).unwrap();
        // 書いたものは、線形領域の「位置 + 実体の中の位置」にある。前の実体の領域には触れていない。
        assert_eq!((bytes[0x2000 + 0xFFF], bytes[0x2000 + 0x1000], bytes[0x2000 + 0x1001], bytes[0x1FFF]), (1, 2, 3, 0xEE));
    }

    #[test]
    fn a_filled_page_is_hit_with_the_position_of_the_reference_path() {
        let (mut kernel, process, backing, layout) = world();
        let code = kernel.code_pages(page()).unwrap();
        let mut tlb: SoftTlb<u32> = SoftTlb::new(process, page(), 4).unwrap();
        assert_eq!((tlb.process(), tlb.page(), tlb.entries().len()), (process, page(), 4));
        // 実体の 2 頁めから 2 頁ぶんを、0x7000 へ読み書きできるように見せる。
        map_observed(&mut kernel, &mut tlb, process, range(0x7000, 2 * PAGE), backed(backing, PAGE), Prot::READ_WRITE).unwrap();
        let addr = GuestAddr::new(0x8123);
        assert_eq!((tlb.probe(addr, Access::Read), tlb.probe(addr, Access::Write)), (None, None));
        // 読み出しで埋めると、読み出しだけが当たる。位置は 線形領域の位置 + 実体の中の位置。
        let entry = tlb.fill(&kernel, &layout, &code, addr, Access::Read).unwrap();
        let position = LinearOffset::new(2 * PAGE + 2 * PAGE + 0x123);
        assert_eq!((entry.read(), entry.write(), entry.addend()), (0x8000, u32::NEVER, 0x4000u32.wrapping_sub(0x8000)));
        assert_eq!((tlb.probe(addr, Access::Read), tlb.probe(addr, Access::Write), tlb.probe(addr, Access::Execute)), (Some(position), None, None));
        assert_eq!(tlb.entries().first(), Some(&entry));
        // 最初の書き込みで埋め直すと、書き込みも当たり、頁が「書かれた」に入る。
        let entry = tlb.fill(&kernel, &layout, &code, addr, Access::Write).unwrap();
        assert_eq!((entry.read(), entry.write()), (0x8000, 0x8000));
        assert_eq!(tlb.probe(addr, Access::Write), Some(position));
        // 同じ頁のほかのバイトにも当たり、隣の頁と、項目の位置が同じ別の頁には当たらない。
        assert_eq!(tlb.probe(GuestAddr::new(0x8FFF), Access::Read), Some(LinearOffset::new(0x4FFF)));
        assert_eq!((tlb.probe(GuestAddr::new(0x7FFF), Access::Read), tlb.probe(GuestAddr::new(0xC123), Access::Read)), (None, None));
        // 書かれた頁を取り出すと、書き込みの側が空く。読み出しは当たり続ける。
        let mut seen = Vec::new();
        tlb.take_dirty(|page| seen.push((page.backing(), page.offset())));
        assert_eq!(seen, vec![(backing, BackingOffset::new(2 * PAGE))]);
        assert_eq!((tlb.probe(addr, Access::Read), tlb.probe(addr, Access::Write)), (Some(position), None));
        tlb.take_dirty(|_| panic!("取り出した後に、書かれた頁が残っている"));
    }

    /// 観測を通さない変更、飛んだ世代、別の実行インスタンスのどれでも、古い項目は使われる前に消える。
    #[test]
    fn a_table_that_missed_a_change_empties_itself_before_it_is_used() {
        let (mut kernel, process, backing, layout) = world();
        let code = kernel.code_pages(page()).unwrap();
        let mut tlb: SoftTlb<u32> = SoftTlb::new(process, page(), 4).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x7000, 3 * PAGE), backed(backing, PAGE), Prot::READ_WRITE).unwrap();
        let addr = GuestAddr::new(0x8123);
        let position = Some(LinearOffset::new(2 * PAGE + 2 * PAGE + 0x123));
        tlb.fill(&kernel, &layout, &code, addr, Access::Read).unwrap();
        // 埋めた時に合わせてあるので、何も変えない。
        assert_eq!(tlb.sync(&kernel, &code), Synced::Unchanged);
        assert_eq!(tlb.probe(addr, Access::Read), position);
        // 観測を通さずに外すと、項目はまだ当たる (照合なしで使われる)。合わせると消える。
        kernel.unmap(process, range(0x8000, PAGE)).unwrap();
        assert_eq!(tlb.probe(addr, Access::Read), position);
        assert_eq!(tlb.sync(&kernel, &code), Synced::Flushed);
        assert_eq!(tlb.probe(addr, Access::Read), None);
        assert_eq!(tlb.sync(&kernel, &code), Synced::Unchanged);
        // 埋める操作は、自分で合わせてから基準の経路で引く。外した頁は基準の経路と同じ失敗になる。
        map_observed(&mut kernel, &mut tlb, process, range(0x8000, PAGE), backed(backing, 2 * PAGE), Prot::READ_WRITE).unwrap();
        tlb.fill(&kernel, &layout, &code, addr, Access::Read).unwrap();
        kernel.unmap(process, range(0x8000, PAGE)).unwrap();
        assert!(matches!(tlb.fill(&kernel, &layout, &code, addr, Access::Read), Err(NotFast::Fault(_))));
        assert_eq!(tlb.probe(addr, Access::Read), None);
        // 世代が一つ飛んだ通知を受けると、通知の範囲と関係なく全てを空にする。
        map_observed(&mut kernel, &mut tlb, process, range(0x8000, PAGE), backed(backing, 2 * PAGE), Prot::READ_WRITE).unwrap();
        tlb.fill(&kernel, &layout, &code, addr, Access::Read).unwrap();
        kernel.protect(process, range(0x7000, PAGE), Prot::READ).unwrap();
        protect_observed(&mut kernel, &mut tlb, process, range(0x9000, PAGE), Prot::READ).unwrap();
        assert_eq!(tlb.probe(addr, Access::Read), None);
        // 空にした後は世代を覚えていないので、次の通知もまた空にし、合わせ直せば続きを追える。
        assert_eq!(tlb.sync(&kernel, &code), Synced::Flushed);
        tlb.fill(&kernel, &layout, &code, addr, Access::Read).unwrap();
        protect_observed(&mut kernel, &mut tlb, process, range(0x9000, PAGE), Prot::READ_WRITE).unwrap();
        assert_eq!(tlb.probe(addr, Access::Read), position);
        // 写しから復元した状態は、世代が同じでも別の実行インスタンスなので、合わせると空になる。
        let restored = kernel.snapshot().unwrap().restore(InstanceId::new(2)).unwrap().0;
        assert_eq!(restored.map_generation(process), kernel.map_generation(process));
        assert_eq!(tlb.sync(&restored, &code), Synced::Flushed);
        assert_eq!(tlb.probe(addr, Access::Read), None);
        assert_eq!(tlb.sync(&restored, &code), Synced::Unchanged);
        // 復元した状態に合わせた表を元の状態で使う前に合わせると、また空になる。
        tlb.fill(&restored, &layout, &code, addr, Access::Read).unwrap();
        assert_eq!(tlb.sync(&kernel, &code), Synced::Flushed);
        // 外から flush した表は、どの状態とも合っていないと扱う。
        tlb.fill(&kernel, &layout, &code, addr, Access::Read).unwrap();
        tlb.flush();
        assert_eq!(tlb.sync(&kernel, &code), Synced::Flushed);
    }

    #[test]
    fn a_table_page_is_made_only_from_an_aligned_page_that_fits_the_word() {
        let page = page();
        assert_eq!(TlbPage::<u32>::new(page, 0x5000, 0x9000), Some(TlbPage { tag: 0x5000, position: 0x9000 }));
        // 揃っていない先頭、語に収まらない先頭、頁の終わりが語に収まらない位置からは作れない。
        assert_eq!(TlbPage::<u32>::new(page, 0x5001, 0x9000), None);
        assert_eq!(TlbPage::<u32>::new(page, 1 << 32, 0x9000), None);
        assert_eq!(TlbPage::<u32>::new(page, 0x5000, u64::from(u32::MAX) - PAGE + 2), None);
        assert_eq!(TlbPage::<u64>::new(page, 0x5000, u64::MAX - PAGE + 2), None);
        assert_eq!(TlbPage::<u64>::new(page, 1 << 44, u64::MAX - PAGE + 1), Some(TlbPage { tag: 1 << 44, position: u64::MAX - PAGE + 1 }));
    }

    /// 変換したコードが使う公開した式 (docs/memory.md「変換したコードが行う照合」)。`usize` を通さない。
    #[test]
    fn the_slot_is_the_published_formula_even_above_four_gigabytes() {
        fn published(addr: u64, page: u64, entries: u64) -> u64 {
            (addr / page) & (entries - 1)
        }
        let mut kernel = Kernel::new(InstanceId::new(1), Limits::DEFAULT).unwrap().0;
        let (process, _) = kernel.create_process(AddrWidth::Bits64, page()).unwrap();
        let backing = kernel.create_backing(process, 8 * PAGE).unwrap();
        let mut layout = LinearLayout::new(16 * PAGE, page());
        assert_eq!(layout.place(backing, 8 * PAGE), Ok(LinearOffset::new(0)));
        let code = kernel.code_pages(page()).unwrap();
        // 頁の番号が 32 ビットを超える番地。2^44 は、レビューで Wasm32 の上で項目 7 に入った番地。
        for base in [1u64 << 44, (1u64 << 32) * PAGE + 3 * PAGE, (1u64 << 47) - 8 * PAGE, 0x7000] {
            let mut tlb: SoftTlb<u64> = SoftTlb::new(process, page(), 8).unwrap();
            map_observed(&mut kernel, &mut tlb, process, range(base, 8 * PAGE), backed(backing, 0), Prot::READ).unwrap();
            for index in 0..8u64 {
                let addr = base + index * PAGE + 0x123;
                let entry = tlb.fill(&kernel, &layout, &code, GuestAddr::new(addr), Access::Read).unwrap();
                let at = usize::try_from(published(addr, PAGE, 8)).unwrap();
                // 埋めた項目は、公開した式が選ぶ位置にある。変換したコードの照合がそこで当たる。
                assert_eq!(tlb.entries()[at], entry, "{addr:#x}");
                assert_eq!(entry.read(), addr & !(PAGE - 1), "{addr:#x}");
                assert_eq!(addr.wrapping_add(entry.addend()), index * PAGE + 0x123, "{addr:#x}");
                assert_eq!(tlb.probe(GuestAddr::new(addr), Access::Read), Some(LinearOffset::new(index * PAGE + 0x123)));
            }
            // 8 頁で 8 項目の全てが、それぞれの頁で埋まっている (位置が一つに潰れていない)。
            let tags: Vec<u64> = tlb.entries().iter().map(TlbEntry::read).collect();
            let mut expected: Vec<u64> = (0..8u64).map(|index| base + index * PAGE).collect();
            expected.sort_by_key(|tag| published(*tag, PAGE, 8));
            assert_eq!(tags, expected, "{base:#x}");
            kernel.unmap(process, range(base, 8 * PAGE)).unwrap();
        }
    }

    #[test]
    fn a_fill_fails_exactly_as_the_reference_path_does() {
        let (mut kernel, process, backing, layout) = world();
        let code = kernel.code_pages(page()).unwrap();
        let mut tlb: SoftTlb<u32> = SoftTlb::new(process, page(), 8).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x1000, PAGE), backed(backing, 0), Prot::READ).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x2000, PAGE), MapSource::Reserved, Prot::NONE).unwrap();
        for (addr, access, kind) in [
            (0x1010, Access::Write, MemFaultKind::Denied),
            (0x1010, Access::Execute, MemFaultKind::Denied),
            (0x2010, Access::Read, MemFaultKind::Reserved),
            (0x3010, Access::Read, MemFaultKind::Unmapped),
        ] {
            let addr = GuestAddr::new(addr);
            let reference = kernel.translate(process, range(addr.get(), 1), access).unwrap().unwrap_err();
            assert_eq!(reference, MemFault::new(addr, kind));
            assert_eq!(tlb.fill(&kernel, &layout, &code, addr, access), Err(NotFast::Fault(reference)));
        }
        assert!(tlb.entries().iter().all(|entry| *entry == TlbEntry::EMPTY));
        // 読めるが書けない頁は、読み出しの側だけが埋まる。書かれた頁にもならない。
        tlb.fill(&kernel, &layout, &code, GuestAddr::new(0x1010), Access::Read).unwrap();
        assert_eq!((tlb.probe(GuestAddr::new(0x1010), Access::Read).is_some(), tlb.probe(GuestAddr::new(0x1010), Access::Write)), (true, None));
        tlb.take_dirty(|_| panic!("書けない頁が、書かれた頁に入った"));
        // 古い ID のプロセスの表は、kome の失敗を返す。
        let stale: SoftTlb<u32> = SoftTlb::new(process, page(), 8).unwrap();
        let mut gone = stale;
        kernel.exit_process(process, crate::process::ExitCode::new(0)).unwrap();
        while kernel.poll_effect().is_some() {}
        assert!(matches!(gone.fill(&kernel, &layout, &code, GuestAddr::new(0x1010), Access::Read), Err(NotFast::Kernel(Error::Stale(_)))));
        let mut spare = kernel.code_pages(page()).unwrap();
        assert!(matches!(gone.protect_code(&kernel, &mut spare, GuestAddr::new(0x1010), Translator::Idle), Err(NotFast::Kernel(Error::Stale(_)))));
    }

    #[test]
    fn what_the_table_cannot_hold_goes_to_the_slow_path() {
        let (mut kernel, process, backing, mut layout) = world();
        let code = kernel.code_pages(page()).unwrap();
        let mut tlb: SoftTlb<u32> = SoftTlb::new(process, page(), 8).unwrap();
        // 線形領域に置いていない実体。
        let loose = kernel.create_backing(process, PAGE).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x1000, PAGE), backed(loose, 0), Prot::READ).unwrap();
        assert_eq!(tlb.fill(&kernel, &layout, &code, GuestAddr::new(0x1000), Access::Read), Err(NotFast::Slow));
        // 実体の終わりが頁の途中にある (頁の全体が実体の中に無い)。
        let odd = kernel.create_backing(process, PAGE).unwrap();
        layout.place(odd, PAGE / 2).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x2000, PAGE), backed(odd, 0), Prot::READ).unwrap();
        assert_eq!(tlb.fill(&kernel, &layout, &code, GuestAddr::new(0x2000), Access::Read), Err(NotFast::Slow));
        // 位置が 32 ビットに収まらない線形領域。64 ビットの語なら載る。
        let mut far = LinearLayout::new(u64::MAX, PageSize::new(1 << 32).unwrap());
        let pad = kernel.create_backing(process, PAGE).unwrap();
        far.place(pad, 1).unwrap();
        far.place(backing, 4 * PAGE).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x3000, PAGE), backed(backing, 0), Prot::READ).unwrap();
        assert_eq!(tlb.fill(&kernel, &far, &code, GuestAddr::new(0x3000), Access::Read), Err(NotFast::Slow));
        let mut wide: SoftTlb<u64> = SoftTlb::new(process, page(), 8).unwrap();
        wide.fill(&kernel, &far, &code, GuestAddr::new(0x3004), Access::Read).unwrap();
        assert_eq!(wide.probe(GuestAddr::new(0x3004), Access::Read), Some(LinearOffset::new((1 << 32) + 4)));
        // 頁の終わりだけが 32 ビットを越える位置も載せない。
        let mut edge = LinearLayout::new(u64::MAX, page());
        edge.place(pad, (1 << 32) - PAGE - PAGE / 2).unwrap();
        edge.place(backing, 4 * PAGE).unwrap();
        assert_eq!(edge.locate(backing).map(|(start, _)| start.get()), Some((1 << 32) - PAGE));
        tlb.fill(&kernel, &edge, &code, GuestAddr::new(0x3000), Access::Read).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x4000, PAGE), backed(backing, PAGE), Prot::READ).unwrap();
        assert_eq!(tlb.fill(&kernel, &edge, &code, GuestAddr::new(0x4000), Access::Read), Err(NotFast::Slow));
        assert!(tlb.entries().iter().filter(|entry| **entry != TlbEntry::EMPTY).count() == 1);
        // 表の頁がプロセスの頁より大きいとき、頁の全体が一つのマッピングの中に無ければ載せない
        // (前半だけ、後半だけ)。全体が一つのマッピングの中にあれば、同じ粒度のコードの頁と使うときに載る。
        let mut big: SoftTlb<u32> = SoftTlb::new(process, PageSize::new(2 * PAGE).unwrap(), 8).unwrap();
        let code = kernel.code_pages(PageSize::new(2 * PAGE).unwrap()).unwrap();
        map_observed(&mut kernel, &mut big, process, range(0x10000, PAGE), backed(backing, 0), Prot::READ).unwrap();
        map_observed(&mut kernel, &mut big, process, range(0x13000, PAGE), backed(backing, PAGE), Prot::READ).unwrap();
        map_observed(&mut kernel, &mut big, process, range(0x14000, 2 * PAGE), backed(backing, 2 * PAGE), Prot::READ).unwrap();
        assert_eq!(big.fill(&kernel, &layout, &code, GuestAddr::new(0x10000), Access::Read), Err(NotFast::Slow));
        assert_eq!(big.fill(&kernel, &layout, &code, GuestAddr::new(0x13000), Access::Read), Err(NotFast::Slow));
        big.fill(&kernel, &layout, &code, GuestAddr::new(0x15008), Access::Read).unwrap();
        assert_eq!(big.probe(GuestAddr::new(0x14008), Access::Read), Some(LinearOffset::new(2 * PAGE + 2 * PAGE + 8)));
        // 形の合わない表は作らない。
        for (page, slots) in [(page(), 0), (page(), 3), (PageSize::new(1).unwrap(), 4)] {
            assert_eq!(SoftTlb::<u32>::new(process, page, slots).err(), Some(Error::Refused(Refusal::Misaligned)));
        }
        assert!(SoftTlb::<u64>::new(process, PageSize::new(2).unwrap(), 1).is_ok());
    }

    /// 項目を変えた操作だけが変えた回数を進める。範囲の変更は、項目の数より狭くても広くても、範囲の頁の項目
    /// だけを空にする (同じ項目に入る別の頁は残す)。
    #[test]
    fn a_table_counts_every_edit_of_its_entries() {
        let (mut kernel, process, backing, layout) = world();
        let code = kernel.code_pages(page()).unwrap();
        let mut tlb: SoftTlb<u32> = SoftTlb::new(process, page(), 4).unwrap();
        assert_eq!(tlb.edits(), 0);
        map_observed(&mut kernel, &mut tlb, process, range(0x1000, 4 * PAGE), backed(backing, 0), Prot::READ_WRITE).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x5000, 4 * PAGE), backed(backing, 0), Prot::READ_WRITE).unwrap();
        assert_eq!(tlb.sync(&kernel, &code), Synced::Flushed);
        let flushed = tlb.edits();
        assert_eq!(tlb.sync(&kernel, &code), Synced::Unchanged);
        assert_eq!(tlb.edits(), flushed);
        // 0x1000 と 0x5000 は同じ項目に入る (項目 4 つ)。
        tlb.fill(&kernel, &layout, &code, GuestAddr::new(0x1000), Access::Read).unwrap();
        tlb.fill(&kernel, &layout, &code, GuestAddr::new(0x2000), Access::Read).unwrap();
        let filled = tlb.edits();
        assert_eq!(filled, flushed + 2);
        // 埋めた頁と同じ項目に入る別の頁の変更は、何も変えない。
        protect_observed(&mut kernel, &mut tlb, process, range(0x5000, PAGE), Prot::READ).unwrap();
        assert_eq!(tlb.edits(), filled);
        assert!(tlb.probe(GuestAddr::new(0x1000), Access::Read).is_some());
        // 狭い範囲: 範囲の頁の項目だけが空く。
        protect_observed(&mut kernel, &mut tlb, process, range(0x2000, PAGE), Prot::READ).unwrap();
        assert_eq!(tlb.edits(), filled + 1);
        assert_eq!((tlb.probe(GuestAddr::new(0x1000), Access::Read).is_some(), tlb.probe(GuestAddr::new(0x2000), Access::Read)), (true, None));
        // 項目の数より広い範囲: 全ての項目を見て、範囲の頁だけを空にする。
        tlb.fill(&kernel, &layout, &code, GuestAddr::new(0x2000), Access::Read).unwrap();
        let refilled = tlb.edits();
        protect_observed(&mut kernel, &mut tlb, process, range(0x3000, 6 * PAGE), Prot::READ).unwrap();
        assert_eq!(tlb.edits(), refilled);
        protect_observed(&mut kernel, &mut tlb, process, range(0x2000, 7 * PAGE), Prot::READ_WRITE).unwrap();
        assert_eq!(tlb.edits(), refilled + 1);
        assert_eq!((tlb.probe(GuestAddr::new(0x1000), Access::Read).is_some(), tlb.probe(GuestAddr::new(0x2000), Access::Read)), (true, None));
        // 写していない頁の書き込みを閉じても何も変えない。写している頁なら変える。
        let other = code.page_of(backing, BackingOffset::new(3 * PAGE));
        tlb.bar_writes(other);
        assert_eq!(tlb.edits(), refilled + 1);
        tlb.bar_writes(code.page_of(backing, BackingOffset::new(0)));
        assert_eq!(tlb.edits(), refilled + 2);
        tlb.flush();
        assert_eq!(tlb.edits(), refilled + 3);
    }

    #[test]
    fn a_change_of_the_address_space_empties_exactly_the_pages_it_covers() {
        let (mut kernel, process, backing, layout) = world();
        let code = kernel.code_pages(page()).unwrap();
        let mut tlb: SoftTlb<u32> = SoftTlb::new(process, page(), 8).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x1000, 4 * PAGE), backed(backing, 0), Prot::READ_WRITE).unwrap();
        let pages = [0x1000u64, 0x2000, 0x3000, 0x4000];
        let hits = |tlb: &SoftTlb<u32>, access| pages.map(|at| tlb.probe(GuestAddr::new(at), access).is_some());
        let fill_all = |tlb: &mut SoftTlb<u32>, kernel: &Kernel| {
            for at in pages {
                tlb.fill(kernel, &layout, &code, GuestAddr::new(at), Access::Write).unwrap();
            }
        };
        fill_all(&mut tlb, &kernel);
        assert_eq!((hits(&tlb, Access::Read), hits(&tlb, Access::Write)), ([true; 4], [true; 4]));
        // 別のプロセスの変更は、この表に関係しない。
        let (other, _) = kernel.create_process(AddrWidth::Bits32, page()).unwrap();
        map_observed(&mut kernel, &mut tlb, other, range(0x2000, PAGE), MapSource::Reserved, Prot::NONE).unwrap();
        unmap_observed(&mut kernel, &mut tlb, other, range(0x2000, PAGE)).unwrap();
        tlb.cleared(other);
        assert_eq!(hits(&tlb, Access::Read), [true; 4]);
        // 権限を変えた頁だけが空になる。埋め直すと、新しい権限になる。
        protect_observed(&mut kernel, &mut tlb, process, range(0x2000, 2 * PAGE), Prot::READ).unwrap();
        assert_eq!(hits(&tlb, Access::Read), [true, false, false, true]);
        tlb.fill(&kernel, &layout, &code, GuestAddr::new(0x2000), Access::Read).unwrap();
        assert_eq!((hits(&tlb, Access::Read), hits(&tlb, Access::Write)), ([true, true, false, true], [true, false, false, true]));
        // 外した頁だけが空になる。
        unmap_observed(&mut kernel, &mut tlb, process, range(0x1000, PAGE)).unwrap();
        assert_eq!(hits(&tlb, Access::Read), [false, true, false, true]);
        // 全て空にしても、書かれた頁の覚えは残る。プロセスが無くなれば、それも消える。
        tlb.flush();
        assert_eq!(hits(&tlb, Access::Read), [false; 4]);
        let mut dirty = 0usize;
        tlb.take_dirty(|_| dirty = dirty.saturating_add(1));
        assert_eq!(dirty, 4);
        protect_observed(&mut kernel, &mut tlb, process, range(0x2000, 2 * PAGE), Prot::READ_WRITE).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x1000, PAGE), backed(backing, 0), Prot::READ_WRITE).unwrap();
        fill_all(&mut tlb, &kernel);
        tlb.cleared(process);
        assert_eq!(hits(&tlb, Access::Read), [false; 4]);
        tlb.take_dirty(|_| panic!("無くなったプロセスの、書かれた頁が残っている"));
    }

    #[test]
    fn a_page_holding_translated_code_is_never_written_through_the_table() {
        let (mut kernel, process, backing, layout) = world();
        let mut code = kernel.code_pages(page()).unwrap();
        assert_eq!((code.len(), code.is_empty()), (0, true));
        let mut tlb: SoftTlb<u32> = SoftTlb::new(process, page(), 8).unwrap();
        // 同じ実体の頁を、実行できる範囲 (0x1000) と書ける範囲 (0x5000) の二か所に見せる。
        map_observed(&mut kernel, &mut tlb, process, range(0x1000, PAGE), backed(backing, PAGE), Prot::READ_EXECUTE).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x5000, 2 * PAGE), backed(backing, PAGE), Prot::READ_WRITE).unwrap();
        let alias = GuestAddr::new(0x5008);
        tlb.fill(&kernel, &layout, &code, alias, Access::Write).unwrap();
        tlb.fill(&kernel, &layout, &code, GuestAddr::new(0x6008), Access::Write).unwrap();
        assert!(tlb.probe(alias, Access::Write).is_some());
        // 0x1000 のコードを変換する。別名の書き込みの側が空き、埋め直しも遅い経路へ落ちる。
        let page = tlb.protect_code(&kernel, &mut code, GuestAddr::new(0x1234), Translator::Idle).unwrap();
        assert_eq!((page.backing(), page.offset(), code.len(), code.holds(page)), (backing, BackingOffset::new(PAGE), 1, true));
        assert!(!code.is_empty());
        assert_eq!((tlb.probe(alias, Access::Write), tlb.probe(alias, Access::Read).is_some()), (None, true));
        assert_eq!(tlb.fill(&kernel, &layout, &code, alias, Access::Write), Err(NotFast::Slow));
        assert!(tlb.fill(&kernel, &layout, &code, alias, Access::Read).is_ok_and(|entry| entry.write() == u32::NEVER));
        // 同じ実体の隣の頁は、書けるまま。
        assert!(tlb.probe(GuestAddr::new(0x6008), Access::Write).is_some());
        // 実行できない場所のコードは変換できない。集まりも変わらない。
        assert!(matches!(tlb.protect_code(&kernel, &mut code, alias, Translator::Idle), Err(NotFast::Fault(_))));
        assert_eq!((code.protect(page), code.len()), (Ok(false), 1));
        // コードを捨てて頁を外すと、また速い経路で書ける。
        assert_eq!((code.release(page), code.release(page), code.is_empty()), (true, false, true));
        tlb.fill(&kernel, &layout, &code, alias, Access::Write).unwrap();
        assert!(tlb.probe(alias, Access::Write).is_some());
        // 実体ごと忘れる口は、その実体の頁だけを外す。
        let other = kernel.create_backing(process, PAGE).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x9000, PAGE), backed(other, 0), Prot::READ_EXECUTE).unwrap();
        tlb.protect_code(&kernel, &mut code, GuestAddr::new(0x1000), Translator::Idle).unwrap();
        let kept = tlb.protect_code(&kernel, &mut code, GuestAddr::new(0x9000), Translator::Idle).unwrap();
        assert_eq!(code.len(), 2);
        code.forget(backing);
        assert_eq!((code.len(), code.holds(kept), code.holds(page)), (1, true, false));
    }

    /// 表が集まりの変更に遅れている (別の表が頁を加えた) ときに頁を加えても、表は集まりに合ったことにしない。
    /// 次に合わせるときに、遅れていた間に加わった頁の書き込みの側も空ける (自前レビュー 282563c の週次の
    /// 変異試験: 「加えた、かつ直前に合っていた」の片方だけで合ったことにしても、どの試験も変わらなかった)。
    #[test]
    fn a_table_behind_the_code_set_stays_behind_after_adding_a_page() {
        let (mut kernel, process, backing, layout) = world();
        let mut code = kernel.code_pages(page()).unwrap();
        let mut late: SoftTlb<u32> = SoftTlb::new(process, page(), 8).unwrap();
        let mut other: SoftTlb<u32> = SoftTlb::new(process, page(), 8).unwrap();
        // 実体の頁 0 と 1 を、実行できる場所 (0x1000) と書ける場所 (0x5000) に見せる。
        map_observed(&mut kernel, &mut late, process, range(0x1000, 2 * PAGE), backed(backing, 0), Prot::READ_EXECUTE).unwrap();
        map_observed(&mut kernel, &mut late, process, range(0x5000, 2 * PAGE), backed(backing, 0), Prot::READ_WRITE).unwrap();
        assert_eq!(other.sync(&kernel, &code), Synced::Flushed);
        late.fill(&kernel, &layout, &code, GuestAddr::new(0x5008), Access::Write).unwrap();
        assert!(late.probe(GuestAddr::new(0x5008), Access::Write).is_some());
        // 別の表が頁 0 を加える。遅れた表は知らない。
        other.protect_code(&kernel, &mut code, GuestAddr::new(0x1000), Translator::Idle).unwrap();
        // 遅れた表が頁 1 を加えても、頁 0 のことはまだ知らない。合わせると、頁 0 の書き込みの側も空く。
        late.protect_code(&kernel, &mut code, GuestAddr::new(0x2000), Translator::Idle).unwrap();
        assert_eq!(late.sync(&kernel, &code), Synced::WritesBarred);
        assert_eq!(late.probe(GuestAddr::new(0x5008), Access::Write), None, "遅れていた間に加わったコードの頁へ書ける");
    }

    /// 隣り合う頁は重ならない (どちらの向きでも)。粒度が違っても、重なるのはバイトを共有するときだけ。
    #[test]
    fn adjacent_backing_pages_do_not_overlap() {
        let (mut kernel, _, backing, _) = world();
        let small = kernel.code_pages(page()).unwrap();
        let big = kernel.code_pages(PageSize::new(2 * PAGE).unwrap()).unwrap();
        let first = small.page_of(backing, BackingOffset::new(0));
        let second = small.page_of(backing, BackingOffset::new(PAGE));
        assert!(!first.overlaps(&second) && !second.overlaps(&first));
        assert!(first.overlaps(&first));
        let pair = big.page_of(backing, BackingOffset::new(0));
        let next_pair = big.page_of(backing, BackingOffset::new(2 * PAGE));
        assert!(pair.overlaps(&second) && second.overlaps(&pair));
        assert!(!next_pair.overlaps(&second) && !second.overlaps(&next_pair));
    }

    /// 実体の同じ頁を、実行できる場所 (`text`) と書ける場所 (`alias`) の二か所に見せたプロセス。表は `alias` への
    /// 書き込みを載せてある。
    struct Aliased {
        kernel: Kernel,
        process: ProcessId,
        layout: LinearLayout,
        code: CodePages,
        tlb: SoftTlb<u32>,
        text: GuestAddr,
        alias: GuestAddr,
    }

    fn aliased(workers: u32) -> Aliased {
        let mut kernel = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(workers)).unwrap().0;
        let (process, _) = kernel.create_process(AddrWidth::Bits32, page()).unwrap();
        let backing = kernel.create_backing(process, 2 * PAGE).unwrap();
        let mut layout = LinearLayout::new(8 * PAGE, page());
        layout.place(backing, 2 * PAGE).unwrap();
        let code = kernel.code_pages(page()).unwrap();
        let mut tlb: SoftTlb<u32> = SoftTlb::new(process, page(), 8).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x1000, PAGE), backed(backing, 0), Prot::READ_EXECUTE).unwrap();
        map_observed(&mut kernel, &mut tlb, process, range(0x5000, PAGE), backed(backing, 0), Prot::READ_WRITE).unwrap();
        let (text, alias) = (GuestAddr::new(0x1000), GuestAddr::new(0x5008));
        tlb.fill(&kernel, &layout, &code, alias, Access::Write).unwrap();
        Aliased { kernel, process, layout, code, tlb, text, alias }
    }

    /// 自前レビュー e1d5472 §S1: 他の worker が実行権を持っている間にコードの頁を守ると、その worker は自分の表の
    /// 書き込みの項目から、変換済みのコードの頁へ錠の外で書けた。実行権を二つ以上貸している間は拒み、何も変えない。
    /// 貸しているのが一つ (呼んでいる側の実行) か、一つも無ければ通る。
    #[test]
    fn code_is_not_protected_while_another_worker_runs() {
        use crate::WorkerId;
        use crate::thread::Start;
        let Aliased { mut kernel, process, layout, mut code, mut tlb, text, alias } = aliased(3);
        for _ in 0..3 {
            kernel.create_thread(process, Start::Ready).unwrap();
        }
        // 一つめの実行 (呼ぶ側) だけなら守れる。捨てて、書ける項目を戻す。
        let first = kernel.grant(WorkerId::new(0)).unwrap().unwrap();
        let page = tlb.protect_code(&kernel, &mut code, text, Translator::Run(&first)).unwrap();
        assert!(code.release(page));
        tlb.fill(&kernel, &layout, &code, alias, Access::Write).unwrap();
        // 二つめ、三つめの実行がある間は拒む。集まりも、番号も、表の書き込みの項目も変わらない。
        let second = kernel.grant(WorkerId::new(1)).unwrap().unwrap();
        let third = kernel.grant(WorkerId::new(2)).unwrap().unwrap();
        for running in [3, 2] {
            assert_eq!(kernel.running_count(), running);
            let before = (code.len(), code.changes());
            assert_eq!(tlb.protect_code(&kernel, &mut code, text, Translator::Run(&first)), Err(NotFast::Kernel(Error::Refused(Refusal::CodeWritersRunning))));
            // 実行できない場所でも、先に実行の数で拒む (場所によって答えが変わらない)。
            assert_eq!(tlb.protect_code(&kernel, &mut code, alias, Translator::Run(&first)), Err(NotFast::Kernel(Error::Refused(Refusal::CodeWritersRunning))));
            assert_eq!(((code.len(), code.changes()), tlb.probe(alias, Access::Write).is_some()), (before, true));
            if running == 3 {
                kernel.abandon_run(third.worker(), third.run()).unwrap();
            }
        }
        // 他の実行が返れば、また守れる。
        kernel.abandon_run(second.worker(), second.run()).unwrap();
        assert_eq!(kernel.running_count(), 1);
        let page = tlb.protect_code(&kernel, &mut code, text, Translator::Run(&first)).unwrap();
        assert_eq!((code.holds(page), tlb.probe(alias, Access::Write)), (true, None));
        kernel.abandon_run(first.worker(), first.run()).unwrap();
        assert_eq!((kernel.running_count(), tlb.protect_code(&kernel, &mut code, text, Translator::Idle)), (0, Ok(page)));
    }

    /// 自前レビュー 282563c §N1 の再現例: 実行権の数だけで判断していたので、実行の外から (ホストが合間に) 守ると、
    /// ほかの worker の実行一つを呼ぶ側の実行と取り違えて守れた。その worker の表には書き込みの項目が残る。
    /// 実行権を示して呼ぶ: 実行の外からは一つも貸していないときだけ、実行の中からはその一つだけのとき、
    /// 表のプロセスの実行からだけ守れる。拒むときは集まりも番号も表も変えない。
    #[test]
    fn code_is_protected_only_from_inside_the_one_run_of_its_process() {
        use crate::WorkerId;
        use crate::thread::Start;
        let Aliased { mut kernel, process, layout, mut code, mut tlb, text, alias } = aliased(2);
        let (other, _) = kernel.create_process(AddrWidth::Bits32, page()).unwrap();
        kernel.create_thread(process, Start::Ready).unwrap();
        kernel.create_thread(other, Start::Ready).unwrap();
        let refused = |tlb: &mut SoftTlb<u32>, code: &mut CodePages, kernel: &Kernel, by: Translator<'_>| {
            let before = (code.len(), code.changes(), tlb.probe(alias, Access::Write));
            let got = tlb.protect_code(kernel, code, text, by);
            assert_eq!((code.len(), code.changes(), tlb.probe(alias, Access::Write)), before, "{by:?}");
            got
        };
        // 先に貸すのは表のプロセスのスレッド。もう一つの worker が他のプロセスを実行する。
        let mine = kernel.grant(WorkerId::new(0)).unwrap().unwrap();
        let theirs = kernel.grant(WorkerId::new(1)).unwrap().unwrap();
        assert_eq!((mine.process(), theirs.process(), kernel.running_count()), (process, other, 2));
        kernel.abandon_run(mine.worker(), mine.run()).unwrap();
        // 実行の外から: ほかの worker の実行が一つあるだけでも拒む (以前は守れた)。
        assert_eq!(refused(&mut tlb, &mut code, &kernel, Translator::Idle), Err(NotFast::Kernel(Error::Refused(Refusal::CodeWritersRunning))));
        // 他のプロセスの実行の中から: 表のプロセスの実行ではないので拒む。
        assert_eq!(refused(&mut tlb, &mut code, &kernel, Translator::Run(&theirs)), Err(NotFast::Kernel(Error::Refused(Refusal::RunOfAnotherProcess))));
        // 返した実行権、別の実行インスタンスの実行権を示しても拒む。
        assert_eq!(refused(&mut tlb, &mut code, &kernel, Translator::Run(&mine)), Err(NotFast::Kernel(Error::Refused(Refusal::StalePermit))));
        let mut foreign = Kernel::new(InstanceId::new(2), Limits::DEFAULT).unwrap().0;
        let (elsewhere, _) = foreign.create_process(AddrWidth::Bits32, page()).unwrap();
        foreign.create_thread(elsewhere, Start::Ready).unwrap();
        let stranger = foreign.grant(WorkerId::new(0)).unwrap().unwrap();
        assert_eq!(refused(&mut tlb, &mut code, &kernel, Translator::Run(&stranger)), Err(NotFast::Kernel(Error::Foreign)));
        // 他の実行が返れば、実行の外から守れる。
        kernel.abandon_run(theirs.worker(), theirs.run()).unwrap();
        let page = tlb.protect_code(&kernel, &mut code, text, Translator::Idle).unwrap();
        assert_eq!((code.holds(page), tlb.probe(alias, Access::Write)), (true, None));
        assert!(code.release(page));
        // 表のプロセスの実行が一つだけなら、その実行の中から守れる。実行の外からは拒む (呼ぶ側はその実行ではない)。
        tlb.fill(&kernel, &layout, &code, alias, Access::Write).unwrap();
        kernel.create_thread(process, Start::Ready).unwrap();
        let again = kernel.grant(WorkerId::new(0)).unwrap().unwrap();
        assert_eq!(again.process(), process);
        assert_eq!(refused(&mut tlb, &mut code, &kernel, Translator::Idle), Err(NotFast::Kernel(Error::Refused(Refusal::CodeWritersRunning))));
        assert_eq!(tlb.protect_code(&kernel, &mut code, text, Translator::Run(&again)), Ok(page));
        assert_eq!(tlb.probe(alias, Access::Write), None);
        kernel.abandon_run(again.worker(), again.run()).unwrap();
        foreign.abandon_run(stranger.worker(), stranger.run()).unwrap();
    }

    /// 自前レビュー 538391c S5 の再現例: 別のプロセスの表を通してコードの頁を加え、書いている側の表に
    /// `bar_writes` を呼び忘れると、その表は変換済みのコードの頁へ速い経路で書けた (`sync` は合っていると答えた)。
    /// 表はコードの頁の変更の番号を覚え、合わせるときに番号が違えば書き込みの側を全て空ける。
    /// 書く側と実行する側の二つのプロセスと表。書く側は 0x5000 から実体の頁 1 と 2 を書け、実行する側は
    /// 0x1000 から同じ頁を `run` 頁ぶん実行できる。
    struct TwoTables {
        kernel: Kernel,
        writer: ProcessId,
        runner: ProcessId,
        backing: BackingId,
        layout: LinearLayout,
        written: SoftTlb<u32>,
        running: SoftTlb<u32>,
    }

    fn two_tables(run: u64) -> TwoTables {
        let (mut kernel, writer, backing, layout) = world();
        let (runner, _) = kernel.create_process(AddrWidth::Bits32, page()).unwrap();
        kernel.retain_backing(runner, backing).unwrap();
        let mut written: SoftTlb<u32> = SoftTlb::new(writer, page(), 8).unwrap();
        let mut running: SoftTlb<u32> = SoftTlb::new(runner, page(), 8).unwrap();
        map_observed(&mut kernel, &mut written, writer, range(0x5000, 2 * PAGE), backed(backing, PAGE), Prot::READ_WRITE).unwrap();
        map_observed(&mut kernel, &mut running, runner, range(0x1000, run.checked_mul(PAGE).unwrap()), backed(backing, PAGE), Prot::READ_EXECUTE).unwrap();
        TwoTables { kernel, writer, runner, backing, layout, written, running }
    }

    #[test]
    fn a_table_notices_code_pages_added_through_another_table() {
        let TwoTables { mut kernel, writer, runner, backing, layout, mut written, mut running } = two_tables(1);
        let mut code = kernel.code_pages(page()).unwrap();
        let code_addr = GuestAddr::new(0x5010);
        let neighbour = GuestAddr::new(0x6010);
        written.fill(&kernel, &layout, &code, code_addr, Access::Write).unwrap();
        written.fill(&kernel, &layout, &code, neighbour, Access::Write).unwrap();
        assert_eq!(code.changes(), 0);
        // runner がこの頁のコードを変換する。written には bar_writes を呼ばない。
        let page = running.protect_code(&kernel, &mut code, GuestAddr::new(0x1000), Translator::Idle).unwrap();
        assert_eq!(code.changes(), 1);
        // 加え直しても番号は進まない。
        assert_eq!(code.protect(page), Ok(false));
        assert_eq!(code.changes(), 1);
        // 合わせると、アドレス空間は合っているので空にはしないが、書き込みの側は全て空く。読み出しは当たる。
        assert_eq!(written.sync(&kernel, &code), Synced::WritesBarred);
        assert_eq!((written.probe(code_addr, Access::Write), written.probe(neighbour, Access::Write)), (None, None));
        assert!(written.probe(code_addr, Access::Read).is_some());
        // コードの頁は遅い経路へ落ち、隣の頁は埋め直せば書ける。
        assert_eq!(written.fill(&kernel, &layout, &code, code_addr, Access::Write), Err(NotFast::Slow));
        written.fill(&kernel, &layout, &code, neighbour, Access::Write).unwrap();
        assert!(written.probe(neighbour, Access::Write).is_some());
        // 合わせた後は、何度合わせても書き込みの側を空けない。
        assert_eq!(written.sync(&kernel, &code), Synced::Unchanged);
        assert!(written.probe(neighbour, Access::Write).is_some());
        // 埋める操作も番号を見る: 合わせる前に別の頁が加わっていれば、埋める前に書き込みの側を空ける。
        let other = kernel.create_backing(writer, PAGE).unwrap();
        kernel.retain_backing(runner, other).unwrap();
        map_observed(&mut kernel, &mut running, runner, range(0x9000, PAGE), backed(other, 0), Prot::READ_EXECUTE).unwrap();
        running.protect_code(&kernel, &mut code, GuestAddr::new(0x9000), Translator::Idle).unwrap();
        written.fill(&kernel, &layout, &code, code_addr, Access::Read).unwrap();
        assert_eq!(written.probe(neighbour, Access::Write), None);
        // 番号が溢れる変更は、何も変えずに拒む。
        code.changes = u64::MAX;
        let fresh = code.page_of(backing, BackingOffset::new(0));
        assert_eq!(code.protect(fresh), Err(Error::Refused(Refusal::CodeChangesOverflow)));
        assert_eq!((code.holds(fresh), code.changes()), (false, u64::MAX));
    }

    /// レビュー 3d324ba §2 の再現例: 旧い集まりに頁 B を加えて番号を 1 にし、別の表に頁 A の書き込みの項目を
    /// 残す。全てのコードを捨てて集まりを作り直し、新しい集まりに頁 A を加えて番号が再び 1 になる。番号だけを
    /// 比べると、書き込みの側の表は差し替えに気づかず、A へ速い経路で書けた。識別も比べるので、合わせた時に
    /// 書き込みの側を空ける。同じ集まりを空にして A を加える形と、差し替えで表を空にする形も同じく書けない。
    #[test]
    fn a_table_notices_a_code_set_swapped_for_another_with_the_same_change_number() {
        let setup = || {
            // writer は実体の頁 1 と 2 (A と B) を書ける。runner は同じ二頁を実行できる。
            let TwoTables { mut kernel, layout, mut written, mut running, .. } = two_tables(2);
            let mut old = kernel.code_pages(page()).unwrap();
            // 旧い集まりに B を加える (番号 1)。writer には知らせず、writer は合わせてから A を書ける項目を持つ。
            running.protect_code(&kernel, &mut old, GuestAddr::new(0x2000), Translator::Idle).unwrap();
            assert_eq!(old.changes(), 1);
            assert_eq!(written.sync(&kernel, &old), Synced::Flushed);
            written.fill(&kernel, &layout, &old, GuestAddr::new(0x5010), Access::Write).unwrap();
            assert!(written.probe(GuestAddr::new(0x5010), Access::Write).is_some());
            (kernel, written, running, old)
        };
        let a = GuestAddr::new(0x5010);
        // 差し替え: 新しい集まりに A を加え、番号は再び 1。writer には知らせない。
        let (mut kernel, mut written, mut running, old) = setup();
        let mut fresh = kernel.code_pages(page()).unwrap();
        assert_ne!(fresh.set, old.set);
        running.protect_code(&kernel, &mut fresh, GuestAddr::new(0x1000), Translator::Idle).unwrap();
        assert_eq!(fresh.changes(), old.changes());
        assert_eq!(written.sync(&kernel, &fresh), Synced::WritesBarred);
        assert_eq!(written.probe(a, Access::Write), None, "差し替えた集まりに加えた頁へ、速い経路で書けた");
        assert!(written.probe(a, Access::Read).is_some());
        // 同じ集まりを空にして A を加える: 番号は 2 に進み、writer は気づく。
        let (kernel, mut written, mut running, mut same) = setup();
        let set = same.set;
        same.clear();
        assert_eq!((same.len(), same.changes(), same.set), (0, 1, set));
        running.protect_code(&kernel, &mut same, GuestAddr::new(0x1000), Translator::Idle).unwrap();
        assert_eq!(same.changes(), 2);
        assert_eq!(written.sync(&kernel, &same), Synced::WritesBarred);
        assert_eq!(written.probe(a, Access::Write), None);
        // 発行した数が溢れるなら、何も変えずに拒む。
        let (mut kernel, ..) = setup();
        kernel.code_sets = u64::MAX;
        assert_eq!(kernel.code_pages(page()).err(), Some(Error::Exhausted(Resource::Identifiers)));
        assert_eq!(kernel.code_sets, u64::MAX);
        // 写しから復元した状態が発行する集まりは、元の状態が同じ番号で発行したものと識別が違う。
        let (mut kernel, ..) = setup();
        let mut restored = kernel.snapshot().unwrap().restore(InstanceId::new(2)).unwrap().0;
        let (mine, theirs) = (kernel.code_pages(page()).unwrap(), restored.code_pages(page()).unwrap());
        assert_eq!((mine.set.serial, theirs.set.serial), (2, 2));
        assert_ne!(mine.set, theirs.set);
    }

    /// 集まりを空にしても識別と番号は続くので、合わせた表は書き込みの側を空けない (空けなくても、コードの頁が
    /// 減っただけなので書いてよい頁が増えるだけである)。
    #[test]
    fn clearing_code_pages_keeps_their_identity_and_change_number() {
        let (mut kernel, writer, backing, layout) = world();
        let mut code = kernel.code_pages(page()).unwrap();
        let mut tlb: SoftTlb<u32> = SoftTlb::new(writer, page(), 8).unwrap();
        map_observed(&mut kernel, &mut tlb, writer, range(0x5000, 2 * PAGE), backed(backing, PAGE), Prot::READ_WRITE).unwrap();
        code.protect(code.page_of(backing, BackingOffset::new(PAGE))).unwrap();
        tlb.fill(&kernel, &layout, &code, GuestAddr::new(0x6010), Access::Write).unwrap();
        let (set, changes) = (code.set, code.changes());
        code.clear();
        assert!(code.is_empty());
        assert_eq!((code.set, code.changes()), (set, changes));
        assert_eq!(tlb.sync(&kernel, &code), Synced::Unchanged);
        assert!(tlb.probe(GuestAddr::new(0x6010), Access::Write).is_some());
        // 空にした頁は、また速い経路で書ける。
        tlb.fill(&kernel, &layout, &code, GuestAddr::new(0x5010), Access::Write).unwrap();
        assert!(tlb.probe(GuestAddr::new(0x5010), Access::Write).is_some());
    }

    /// レビュー K2 の再現例: 頁の大きさが違う二つのプロセスが、同じ実体の同じバイトを見せる。
    /// 4 KiB の側でコードを変換した後も、8 KiB の表から速い経路で書けた (頁の区切りが違うので、
    /// コードの頁と表の頁が一致しなかった)。表の頁の大きさがコードの粒度と違えば、何も載せない。
    #[test]
    fn a_table_with_another_page_size_never_writes_to_translated_code() {
        let (mut kernel, a, backing, layout) = world();
        let big = PageSize::new(2 * PAGE).unwrap();
        let (b, _) = kernel.create_process(AddrWidth::Bits32, big).unwrap();
        kernel.retain_backing(b, backing).unwrap();
        let mut code = kernel.code_pages(page()).unwrap();
        assert_eq!(code.granule(), page());
        let mut small: SoftTlb<u32> = SoftTlb::new(a, page(), 8).unwrap();
        let mut large: SoftTlb<u32> = SoftTlb::new(b, big, 8).unwrap();
        map_observed(&mut kernel, &mut small, a, range(0x1000, PAGE), backed(backing, 2 * PAGE), Prot::READ_EXECUTE).unwrap();
        map_observed(&mut kernel, &mut large, b, range(0x4000, 2 * PAGE), backed(backing, 2 * PAGE), Prot::READ_WRITE).unwrap();
        // 8 KiB の表には、読み出しも書き込みも載らない。基準の経路では書ける。
        let alias = GuestAddr::new(0x4008);
        assert!(kernel.translate(b, range(0x4008, 1), Access::Write).unwrap().is_ok());
        assert_eq!(large.fill(&kernel, &layout, &code, alias, Access::Write), Err(NotFast::Slow));
        assert_eq!(large.fill(&kernel, &layout, &code, alias, Access::Read), Err(NotFast::Slow));
        // 4 KiB の側でコードを変換する。頁は粒度で区切り、8 KiB の表へ知らせても何も変わらない。
        let page = small.protect_code(&kernel, &mut code, GuestAddr::new(0x1004), Translator::Idle).unwrap();
        assert_eq!(page, code.page_of(backing, BackingOffset::new(2 * PAGE + 0x123)));
        large.bar_writes(page);
        assert_eq!((large.probe(alias, Access::Write), large.fill(&kernel, &layout, &code, alias, Access::Write)), (None, Err(NotFast::Slow)));
        // 大きい側でコードを変換しても、頁はコードの粒度で区切る (位置 0x2000 の 4 KiB)。
        let mapped = map_observed(&mut kernel, &mut large, b, range(0x8000, 2 * PAGE), backed(backing, 2 * PAGE), Prot::READ_EXECUTE);
        mapped.unwrap();
        assert_eq!(large.protect_code(&kernel, &mut code, GuestAddr::new(0x9004), Translator::Idle), Ok(code.page_of(backing, BackingOffset::new(3 * PAGE))));
        assert_eq!(code.len(), 2);
    }

    /// 4 KiB の集まりが作った頁を、8 KiB の集まりは受け取らない。受け取って位置を丸め直すと、
    /// 8 KiB の表の頁を見分けられず、書き込みの監視が速い経路に効かない (レビュー cfdfa0a §1.6)。
    /// 粒度の違う頁を問い合わせても、同じバイトを含む頁があるかで答え、表はその頁と重なる項目の
    /// 書き込みの側を全て空ける。
    #[test]
    fn code_pages_refuse_a_page_of_another_granule() {
        let (mut kernel, a, backing, layout) = world();
        let big = PageSize::new(2 * PAGE).unwrap();
        let mut small_code = kernel.code_pages(page()).unwrap();
        let mut big_code = kernel.code_pages(big).unwrap();
        let mut small: SoftTlb<u32> = SoftTlb::new(a, page(), 8).unwrap();
        map_observed(&mut kernel, &mut small, a, range(0x1000, PAGE), backed(backing, 3 * PAGE), Prot::READ_EXECUTE).unwrap();
        // 実体の 0x3000 の 4 KiB の頁。
        let four = small.protect_code(&kernel, &mut small_code, GuestAddr::new(0x1004), Translator::Idle).unwrap();
        assert_eq!((four.granule(), four.offset()), (page(), BackingOffset::new(3 * PAGE)));
        assert_eq!(big_code.protect(four), Err(Error::Refused(Refusal::Misaligned)));
        assert!(big_code.is_empty());
        assert!(!big_code.release(four));
        // 8 KiB の頁 (実体の 0x2000 から) は、4 KiB の頁 0x3000 と重なる。
        let eight = big_code.page_of(backing, BackingOffset::new(3 * PAGE));
        assert_eq!((eight.granule(), eight.offset()), (big, BackingOffset::new(2 * PAGE)));
        assert!(eight.overlaps(&four) && four.overlaps(&eight));
        assert!(small_code.holds(eight));
        assert!(!small_code.holds(big_code.page_of(backing, BackingOffset::new(0))));
        assert!(!eight.overlaps(&small_code.page_of(backing, BackingOffset::new(PAGE))));
        assert!(big_code.protect(eight).unwrap());
        assert!(big_code.holds(four));
        // 8 KiB の表: 実体の 0x2000 から 8 KiB を書けるように載せてから、4 KiB の頁で書き込みを止める。
        let mut large: SoftTlb<u32> = SoftTlb::new(a, big, 8).unwrap();
        let empty = kernel.code_pages(big).unwrap();
        map_observed(&mut kernel, &mut large, a, range(0x8000, 2 * PAGE), backed(backing, 2 * PAGE), Prot::READ_WRITE).unwrap();
        large.fill(&kernel, &layout, &empty, GuestAddr::new(0x8010), Access::Write).unwrap();
        assert!(large.probe(GuestAddr::new(0x9010), Access::Write).is_some());
        large.bar_writes(four);
        assert_eq!(large.probe(GuestAddr::new(0x9010), Access::Write), None);
        assert!(large.probe(GuestAddr::new(0x9010), Access::Read).is_some());
    }

    /// 表の頁の大きさが粒度と同じでも、実体の中の位置が粒度に揃っていない頁は載せない
    /// (二つの粒度の頁にまたがり、どちらのコードの頁とも一致しない)。
    #[test]
    fn a_page_off_the_granule_is_not_held_by_the_table() {
        let (mut kernel, a, backing, layout) = world();
        let big = PageSize::new(2 * PAGE).unwrap();
        let code = kernel.code_pages(big).unwrap();
        let mut tlb: SoftTlb<u32> = SoftTlb::new(a, big, 8).unwrap();
        // ゲストの 0x8000 から 8 KiB を、実体の 0x1000 から見せる (4 KiB には揃っているが 8 KiB には揃っていない)。
        map_observed(&mut kernel, &mut tlb, a, range(0x8000, 2 * PAGE), backed(backing, PAGE), Prot::READ_WRITE).unwrap();
        assert_eq!(tlb.fill(&kernel, &layout, &code, GuestAddr::new(0x8010), Access::Read), Err(NotFast::Slow));
        // 揃っていれば載る。
        map_observed(&mut kernel, &mut tlb, a, range(0xc000, 2 * PAGE), backed(backing, 2 * PAGE), Prot::READ_WRITE).unwrap();
        assert!(tlb.fill(&kernel, &layout, &code, GuestAddr::new(0xc010), Access::Write).is_ok());
    }
}
