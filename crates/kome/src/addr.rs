//! ゲストのアドレスと、混同してはいけない値の型。
//!
//! ゲスト仮想アドレス、実体の中の位置、資源 ID は別の型である。kome はホストの
//! ポインタを扱わないので、ゲストアドレスを `usize` へ変換する入口を持たない。
//!
//! ゲストアドレスはホストの `usize` にならない。下の二つは変換先の型だけが違う。
//!
//! ```
//! let _: kome::GuestAddr = kome::GuestAddr::new(0x1000).into();
//! ```
//!
//! ```compile_fail
//! let _: usize = kome::GuestAddr::new(0x1000).into();
//! ```
//!
//! ゲストアドレスと実体の中の位置は比べられない。下の二つは右辺の型だけが違う。
//!
//! ```
//! let _ = kome::GuestAddr::new(0) == kome::GuestAddr::new(0);
//! ```
//!
//! ```compile_fail
//! let _ = kome::GuestAddr::new(0) == kome::BackingOffset::new(0);
//! ```
//!
//! 権限は、アクセスの種類を名指しして作る。真偽値を三つ並べて作る関数は、外へ見せない
//! (書く順を取り違えてもコンパイルが通るから)。下の二つは、作り方だけが違う。
//!
//! ```
//! let _ = kome::Prot::NONE.with(kome::Access::Read).with(kome::Access::Execute);
//! ```
//!
//! ```compile_fail
//! let _ = kome::Prot::new(true, false, true);
//! ```

use crate::error::Error;
use crate::save::{LoadError, Persist, Restore, Writer, persist_enum, persist_newtype, record};

/// ゲストが見る仮想アドレス。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(flux, flux::refined_by(addr: int))]
pub struct GuestAddr(#[cfg_attr(flux, flux::field(u64[addr]))] u64);

impl GuestAddr {
    /// 数値から作る。
    ///
    /// # 契約
    /// - 後: `get` は `value` を返す @flux
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(value: u64) -> GuestAddr[value]))]
    pub const fn new(value: u64) -> GuestAddr {
        GuestAddr(value)
    }

    /// ゲストのアドレスとしての数値。
    ///
    /// # 契約
    /// - 後: 作ったときの数値 @flux
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(GuestAddr[@addr]) -> u64[addr]))]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// メモリの実体の先頭からの位置。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(flux, flux::refined_by(offset: int))]
pub struct BackingOffset(#[cfg_attr(flux, flux::field(u64[offset]))] u64);

impl BackingOffset {
    /// 数値から作る。
    ///
    /// # 契約
    /// - 後: `get` は `value` を返す @flux
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(value: u64) -> BackingOffset[value]))]
    pub const fn new(value: u64) -> BackingOffset {
        BackingOffset(value)
    }

    /// 実体の先頭からのバイト数。
    ///
    /// # 契約
    /// - 後: 作ったときの数値 @flux
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(BackingOffset[@offset]) -> u64[offset]))]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// 空でなく、`u64` を回り込まないゲストアドレスの範囲。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(flux, flux::refined_by(start: int, last: int))]
#[cfg_attr(flux, flux::invariant(start <= last))]
pub struct GuestRange {
    #[cfg_attr(flux, flux::field(u64[start]))]
    start: u64,
    /// 最後のバイトのアドレス (`start` 以上)。
    #[cfg_attr(flux, flux::field({u64[last] | start <= last}))]
    last: u64,
}

impl GuestRange {
    /// `start` から `len` バイト。`len` が 0、または末尾が `u64` を超えるなら `None`。
    ///
    /// # 契約
    /// - 拒む: `len` が 0 か、末尾が `u64` に収まらなければ `None`
    /// - 後: 先頭が `start`、末尾が `start + len - 1` の範囲 @flux @kani(range_new_never_wraps) @test(range_refuses_empty_and_wrapping)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(GuestAddr[@start], len: u64) -> Option<GuestRange[start, start + len - 1]>[len > 0 && start + len - 1 <= u64::MAX]))]
    pub const fn new(start: GuestAddr, len: u64) -> Option<GuestRange> {
        let Some(tail) = len.checked_sub(1) else { return None };
        match start.0.checked_add(tail) {
            Some(last) => Some(GuestRange { start: start.0, last }),
            None => None,
        }
    }

    /// 最初と最後のバイトのアドレスから作る。`last < first` なら `None`。
    ///
    /// # 契約
    /// - 拒む: `last < first` なら `None`
    /// - 後: 先頭が `first`、末尾が `last` の範囲 @flux @test(range_refuses_empty_and_wrapping)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(GuestAddr[@first], GuestAddr[@last]) -> Option<GuestRange[first, last]>[first <= last]))]
    pub const fn spanning(first: GuestAddr, last: GuestAddr) -> Option<GuestRange> {
        if last.0 < first.0 { None } else { Some(GuestRange { start: first.0, last: last.0 }) }
    }

    /// 先頭のアドレス。
    ///
    /// # 契約
    /// - 後: 先頭のアドレス。末尾以下 @flux
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(GuestRange[@range]) -> GuestAddr[range.start]))]
    pub const fn start(self) -> GuestAddr {
        GuestAddr(self.start)
    }

    /// 最後のバイトのアドレス。
    ///
    /// # 契約
    /// - 後: 最後のバイトのアドレス。先頭以上 @flux
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(GuestRange[@range]) -> GuestAddr[range.last]))]
    pub const fn last(self) -> GuestAddr {
        GuestAddr(self.last)
    }

    /// バイト数。範囲が `u64` 全体のときだけ `None` (2^64 は表現できない)。
    ///
    /// # 契約
    /// - 拒む: 範囲が `u64` の全体で長さを `u64` で表せなければ `None`
    /// - 後: `last - start + 1` @flux @kani(range_len_is_none_only_for_everything) @test(range_refuses_empty_and_wrapping)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(GuestRange[@range]) -> Option<u64[range.last - range.start + 1]>[range.last - range.start < u64::MAX]))]
    pub const fn byte_len(self) -> Option<u64> {
        self.last.wrapping_sub(self.start).checked_add(1)
    }

    /// `addr` を含むか。
    ///
    /// # 契約
    /// - 後: `start <= addr <= last` のときちょうど真 (両端を含む) @flux @test(overlap_is_inclusive_of_both_ends)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(GuestRange[@range], GuestAddr[@addr]) -> bool[range.start <= addr && addr <= range.last]))]
    pub const fn contains(self, addr: GuestAddr) -> bool {
        self.start <= addr.0 && addr.0 <= self.last
    }

    /// 一バイトでも重なるか。
    ///
    /// # 契約
    /// - 後: 二つの範囲が一バイトでも共有するときちょうど真 @flux @kani(range_overlap_is_a_shared_byte) @test(overlap_is_inclusive_of_both_ends)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(GuestRange[@range], GuestRange[@other]) -> bool[range.start <= other.last && other.start <= range.last]))]
    pub const fn overlaps(self, other: GuestRange) -> bool {
        self.start <= other.last && other.start <= self.last
    }
}

/// Flux が誤りを見つけることを確かめるための、わざと誤った定義。`scripts/ci/flux.sh` だけが有効にする。
#[cfg(flux_broken)]
#[cfg_attr(flux, flux::spec(fn(start: GuestAddr, len: u64) -> Option<GuestRange>[true]))]
const fn flux_broken_range(start: GuestAddr, len: u64) -> Option<GuestRange> {
    GuestRange::new(start, len)
}

/// ゲスト仮想アドレスの幅。Wasm のメモリアドレス幅とは別に決まる。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddrWidth {
    /// 32 ビット。
    Bits32,
    /// 64 ビット。
    Bits64,
}

impl AddrWidth {
    /// 表現できる最後のアドレス。
    ///
    /// # 契約
    /// - 後: 幅で表せる最後のアドレス (32 ビットなら 0xFFFF_FFFF、64 ビットなら u64::MAX) @flux @test(accessors_return_what_was_stored)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(AddrWidth) -> GuestAddr{last: 4294967295 <= last}))]
    pub const fn last(self) -> GuestAddr {
        match self {
            AddrWidth::Bits32 => GuestAddr(0xFFFF_FFFF),
            AddrWidth::Bits64 => GuestAddr(u64::MAX),
        }
    }
}

/// マッピングの粒度 (2 の冪)。ホストの確保粒度ではなく、ゲスト OS が見せる粒度を
/// Personality が選ぶ。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(flux, flux::refined_by(bytes: int))]
pub struct PageSize(#[cfg_attr(flux, flux::field(u64[bytes]))] u64);

impl PageSize {
    /// `bytes` が 2 の冪なら作る。
    ///
    /// # 契約
    /// - 拒む: `bytes` が 2 の冪でなければ `None`
    /// - 後: `bytes` が `bytes` を返す粒度 @flux @test(page_size_is_a_power_of_two)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(bytes: u64) -> Option<PageSize[bytes]>))]
    pub const fn new(bytes: u64) -> Option<PageSize> {
        if bytes.is_power_of_two() { Some(PageSize(bytes)) } else { None }
    }

    /// バイト数。
    ///
    /// # 契約
    /// - 後: 粒度のバイト数 (2 の冪) @flux
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(PageSize[@bytes]) -> u64[bytes]))]
    pub const fn bytes(self) -> u64 {
        self.0
    }

    /// `value` が粒度の倍数か。
    ///
    /// # 契約
    /// - 後: `value` が粒度の倍数のときちょうど真 @kani(page_size_divides_is_remainder_zero) @test(page_size_is_a_power_of_two)
    #[must_use]
    pub const fn divides(self, value: u64) -> bool {
        value & self.0.wrapping_sub(1) == 0
    }
}

/// メモリへのアクセスの種類。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// 読み出し。
    Read,
    /// 書き込み。
    Write,
    /// 命令としての実行。
    Execute,
}

/// マッピングの権限。
///
/// 読み・書き・実行の三つの許可に、二つの修飾が付く。
///
/// - **見張り** ([`Prot::guarded`]): どのアクセスも許さない。見張りの下の権限が許すアクセスは [`crate::MemFaultKind::Guarded`]、許さないアクセスは [`crate::MemFaultKind::Denied`] で失敗させる。
///   一度だけの見張り (Windows の `PAGE_GUARD`) は、失敗を受けた Personality が [`Prot::unguarded`] で
///   外す (`Kernel::protect`)。
/// - **書き込み時の複製** ([`Prot::copy_on_write`]): 書き込みを許さず、[`crate::MemFaultKind::CopyOnWrite`]
///   で失敗させる。失敗を受けた Personality は、その頁を自分だけの実体へ写して差し替え
///   ([`crate::privatize_observed`])、書ける権限 ([`Prot::copied`]) にする。
///
/// 書き込み時の複製は書き込みの許可と同時には持たない (作る口が両方を立てない)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(flux, flux::refined_by(read: bool, write: bool, execute: bool, guard: bool, copy: bool))]
pub struct Prot {
    #[cfg_attr(flux, flux::field(bool[read]))]
    read: bool,
    #[cfg_attr(flux, flux::field(bool[write]))]
    write: bool,
    #[cfg_attr(flux, flux::field(bool[execute]))]
    execute: bool,
    #[cfg_attr(flux, flux::field(bool[guard]))]
    guard: bool,
    #[cfg_attr(flux, flux::field(bool[copy]))]
    copy: bool,
}

impl Prot {
    /// どのアクセスも許さない。
    pub const NONE: Prot = Prot::new(false, false, false);
    /// 読み出しだけ。
    pub const READ: Prot = Prot::new(true, false, false);
    /// 読み書き。
    pub const READ_WRITE: Prot = Prot::new(true, true, false);
    /// 読み出しと実行。
    pub const READ_EXECUTE: Prot = Prot::new(true, false, true);
    /// 読み書きと実行。
    pub const READ_WRITE_EXECUTE: Prot = Prot::new(true, true, true);

    /// 個々の権限から作る。真偽値が三つ並ぶので、外へは見せない (書く順を取り違えても
    /// コンパイルが通る)。外からは、定数と [`Prot::with`] で作る。
    ///
    /// # 契約
    /// - 後: 読み・書き・実行がそれぞれ `read`・`write`・`execute` の権限 @flux
    #[cfg_attr(flux, flux::spec(fn(read: bool, write: bool, execute: bool) -> Prot[read, write, execute, false, false]))]
    const fn new(read: bool, write: bool, execute: bool) -> Prot {
        Prot { read, write, execute, guard: false, copy: false }
    }

    /// `access` も許す権限。
    ///
    /// # 契約
    /// - 後: `self` に `access` を足した権限。`self` の権限と見張りは全て残る。書き込みを足すと、書き込み時の複製は外れる @flux @test(prot_answers_each_access) @kani(protection_modifiers_follow_their_rules)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(Prot[@p], Access) -> Prot{q: (p.read => q.read) && (p.write => q.write) && (p.execute => q.execute) && q.guard == p.guard}))]
    pub const fn with(self, access: Access) -> Prot {
        match access {
            Access::Read => Prot { read: true, ..self },
            Access::Write => Prot { write: true, copy: false, ..self },
            Access::Execute => Prot { execute: true, ..self },
        }
    }

    /// `granted` なら `access` も許す権限。ほかの形の権限の値 (ゲストの OS の旗など) から移すときに使う。
    ///
    /// # 契約
    /// - 後: `granted` なら `self.with(access)`、そうでなければ `self` @test(every_protection_allows_exactly_its_own_accesses)
    #[must_use]
    pub const fn with_if(self, access: Access, granted: bool) -> Prot {
        if granted { self.with(access) } else { self }
    }

    /// `other` が許すアクセスを全て許すか (`other` からこの権限への変更で、権限が減らないか)。
    ///
    /// # 契約
    /// - 後: `other` が許すアクセス ([`Prot::allows`]) を全て `self` も許すときちょうど真。見張りのある `other` は何も許さないので常に真、見張りのある `self` は何も許さないので `other` が何も許さないときだけ真 @flux @test(a_protection_covers_exactly_its_subsets) @kani(protection_modifiers_follow_their_rules)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(Prot[@have], Prot[@want]) -> bool[want.guard || ((!want.read || (!have.guard && have.read)) && (!want.write || (!have.guard && have.write)) && (!want.execute || (!have.guard && have.execute)))]))]
    pub const fn covers(self, other: Prot) -> bool {
        let open = !self.guard;
        other.guard || ((!other.read || (open && self.read)) && (!other.write || (open && self.write)) && (!other.execute || (open && self.execute)))
    }

    /// `access` を許すか。見張りがあれば、どのアクセスも許さない。書き込み時の複製は書き込みを許さない。
    ///
    /// # 契約
    /// - 後: 見張りが無く、`access` の権限があるときちょうど真 @test(prot_answers_each_access) @kani(protection_modifiers_follow_their_rules)
    #[must_use]
    pub const fn allows(self, access: Access) -> bool {
        !self.guard
            && match access {
                Access::Read => self.read,
                Access::Write => self.write,
                Access::Execute => self.execute,
            }
    }

    /// 見張りを付けた権限。読み・書き・実行の許可と書き込み時の複製は、見張りを外したときのために残る。
    ///
    /// # 契約
    /// - 後: 見張りだけを立てた権限。どのアクセスも許さない @flux @kani(protection_modifiers_follow_their_rules)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(Prot[@p]) -> Prot[p.read, p.write, p.execute, true, p.copy]))]
    pub const fn guarded(self) -> Prot {
        Prot { guard: true, ..self }
    }

    /// 見張りを外した権限。
    ///
    /// # 契約
    /// - 後: 見張りだけを下ろした権限 @flux @kani(protection_modifiers_follow_their_rules)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(Prot[@p]) -> Prot[p.read, p.write, p.execute, false, p.copy]))]
    pub const fn unguarded(self) -> Prot {
        Prot { guard: false, ..self }
    }

    /// 変換済みのコードを持ちうる写しか。見張りの有無によらず、実行の許可を持つときに真。
    /// 見張りは一度きりで外れ、外れた後は同じ中身を実行できるので、見張りのある写しのコードも
    /// 別名からの書き込みで捨てさせる。
    ///
    /// # 契約
    /// - 後: 実行の許可を持つときちょうど真 @flux @kani(protection_modifiers_follow_their_rules)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(Prot[@p]) -> bool[p.execute]))]
    pub const fn shows_code(self) -> bool {
        self.execute
    }

    /// 見張りがあるか。
    ///
    /// # 契約
    /// - 後: 見張りがあるときちょうど真 @flux @kani(protection_modifiers_follow_their_rules)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(Prot[@p]) -> bool[p.guard]))]
    pub const fn is_guarded(self) -> bool {
        self.guard
    }

    /// 書き込みを、書き込み時の複製に替えた権限。読み・実行の許可と見張りは残る。
    ///
    /// # 契約
    /// - 後: 書き込みの許可を下ろし、書き込み時の複製を立てた権限 @flux @kani(protection_modifiers_follow_their_rules)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(Prot[@p]) -> Prot[p.read, false, p.execute, p.guard, true]))]
    pub const fn copy_on_write(self) -> Prot {
        Prot { write: false, copy: true, ..self }
    }

    /// 書き込み時の複製か。
    ///
    /// # 契約
    /// - 後: 書き込み時の複製のときちょうど真 @flux @kani(protection_modifiers_follow_their_rules)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(Prot[@p]) -> bool[p.copy]))]
    pub const fn is_copy_on_write(self) -> bool {
        self.copy
    }

    /// 自分だけの実体へ写した後の権限: 書き込み時の複製を、書き込みの許可に替える。複製でなければそのまま。
    ///
    /// # 契約
    /// - 後: 複製なら書き込みを許して複製を下ろした権限、そうでなければ `self`。読み・実行の許可と見張りは残る @flux @kani(protection_modifiers_follow_their_rules)
    #[must_use]
    #[cfg_attr(flux, flux::spec(fn(Prot[@p]) -> Prot[p.read, p.write || p.copy, p.execute, p.guard, false]))]
    pub const fn copied(self) -> Prot {
        Prot { write: self.write || self.copy, copy: false, ..self }
    }
}

persist_newtype!(BackingOffset(u64));
persist_enum!(AddrWidth { 1 => Bits32 {}, 2 => Bits64 {} });

impl Persist for PageSize {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        self.bytes().save(out)
    }
}

impl Restore for PageSize {
    fn load(input: &[u8]) -> Result<PageSize, LoadError> {
        PageSize::new(u64::load(input)?).ok_or(LoadError::Malformed)
    }
}

impl Persist for Prot {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        let Prot { read, write, execute, guard, copy } = self;
        out.field(1, read)?;
        out.field(2, write)?;
        out.field(3, execute)?;
        out.field(4, guard)?;
        out.field(5, copy)
    }
}

/// 書ける権限と書き込み時コピーは、同時には持てない ([`Prot::with`]、[`Prot::copy_on_write`])。
impl Restore for Prot {
    fn load(input: &[u8]) -> Result<Prot, LoadError> {
        let [read, write, execute, guard, copy] = record(input, [1, 2, 3, 4, 5])?;
        let prot = Prot { read: bool::load(read)?, write: bool::load(write)?, execute: bool::load(execute)?, guard: bool::load(guard)?, copy: bool::load(copy)? };
        if prot.write && prot.copy { Err(LoadError::Malformed) } else { Ok(prot) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_refuses_empty_and_wrapping() {
        assert_eq!(GuestRange::new(GuestAddr::new(0), 0), None);
        assert_eq!(GuestRange::new(GuestAddr::new(u64::MAX), 2), None);
        let top = GuestRange::new(GuestAddr::new(u64::MAX), 1).unwrap();
        assert_eq!(top.last(), GuestAddr::new(u64::MAX));
        assert_eq!(top.byte_len(), Some(1));
        let all = GuestRange::spanning(GuestAddr::new(0), GuestAddr::new(u64::MAX)).unwrap();
        assert_eq!(all.byte_len(), None);
        assert_eq!(GuestRange::spanning(GuestAddr::new(2), GuestAddr::new(1)), None);
        // 一バイトの範囲は作れる。
        let one = GuestRange::spanning(GuestAddr::new(2), GuestAddr::new(2)).unwrap();
        assert_eq!(one.byte_len(), Some(1));
    }

    #[test]
    fn overlap_is_inclusive_of_both_ends() {
        let a = GuestRange::new(GuestAddr::new(0x1000), 0x1000).unwrap();
        let touching = GuestRange::new(GuestAddr::new(0x2000), 0x1000).unwrap();
        let inside = GuestRange::new(GuestAddr::new(0x1FFF), 1).unwrap();
        assert!(!a.overlaps(touching));
        assert!(a.overlaps(inside) && inside.overlaps(a));
        assert!(a.contains(GuestAddr::new(0x1FFF)) && !a.contains(GuestAddr::new(0x2000)));
    }

    #[test]
    fn a_protection_covers_exactly_its_subsets() {
        let all = [false, true];
        for (r, w, x) in all.into_iter().flat_map(|r| all.into_iter().flat_map(move |w| all.map(|x| (r, w, x)))) {
            for (r2, w2, x2) in all.into_iter().flat_map(|r| all.into_iter().flat_map(move |w| all.map(|x| (r, w, x)))) {
                let expected = (r || !r2) && (w || !w2) && (x || !x2);
                let subset = [(r, r2), (w, w2), (x, x2)].iter().all(|(have, want)| *have >= *want);
                assert_eq!(expected, subset);
                assert_eq!(Prot::new(r, w, x).covers(Prot::new(r2, w2, x2)), subset, "{r}{w}{x} / {r2}{w2}{x2}");
            }
        }
    }

    /// 読み・書き・実行・見張り・複製の全ての組 (複製と書き込みを同時に持つ組は作れない)。
    fn every_protection() -> Vec<(Prot, [bool; 5])> {
        let mut all = Vec::new();
        for bits in 0u8..32 {
            let [r, w, x, g, c] = [0, 1, 2, 3, 4].map(|bit| bits & (1 << bit) != 0);
            if w && c {
                continue;
            }
            let mut prot = Prot::new(r, w, x);
            if c {
                prot = prot.copy_on_write();
            }
            if g {
                prot = prot.guarded();
            }
            all.push((prot, [r, w, x, g, c]));
        }
        all
    }

    #[test]
    fn modifiers_change_only_what_they_name() {
        let accesses = [Access::Read, Access::Write, Access::Execute];
        for (prot, [r, w, x, g, c]) in every_protection() {
            assert_eq!((prot.is_guarded(), prot.is_copy_on_write()), (g, c), "{prot:?}");
            for (access, granted) in accesses.into_iter().zip([r, w, x]) {
                assert_eq!(prot.allows(access), granted && !g, "{prot:?} {access:?}");
                assert_eq!(prot.unguarded().allows(access), granted, "{prot:?} {access:?}");
            }
            assert_eq!(prot.guarded().unguarded(), prot.unguarded());
            assert_eq!(prot.unguarded().guarded(), prot.guarded());
            let copied = prot.copied();
            assert!(!copied.is_copy_on_write() && copied.is_guarded() == g);
            assert_eq!(copied.unguarded().allows(Access::Write), w || c);
            assert_eq!(copied.unguarded().allows(Access::Read), r);
            assert_eq!(copied.unguarded().allows(Access::Execute), x);
            let cow = prot.copy_on_write();
            assert!(cow.is_copy_on_write() && !cow.unguarded().allows(Access::Write) && cow.is_guarded() == g);
            assert_eq!(cow.copy_on_write(), cow);
            // 書き込みを足すと複製は外れる (複製と書き込みを同時に持つ値は作れない)。
            assert!(!cow.with(Access::Write).is_copy_on_write() && cow.with(Access::Write).is_guarded() == g);
        }
    }

    #[test]
    fn a_protection_covers_exactly_what_it_allows() {
        let accesses = [Access::Read, Access::Write, Access::Execute];
        let all = every_protection();
        for (have, _) in &all {
            for (want, _) in &all {
                let expected = accesses.iter().all(|access| !want.allows(*access) || have.allows(*access));
                assert_eq!(have.covers(*want), expected, "{have:?} / {want:?}");
            }
        }
    }

    #[test]
    fn page_size_is_a_power_of_two() {
        assert_eq!(PageSize::new(0), None);
        assert_eq!(PageSize::new(3000), None);
        let page = PageSize::new(4096).unwrap();
        assert!(page.divides(0x3000) && !page.divides(0x3001));
        assert!(PageSize::new(1).unwrap().divides(7));
    }

    #[test]
    fn prot_answers_each_access() {
        assert!(!Prot::NONE.allows(Access::Read));
        assert!(Prot::READ_WRITE.allows(Access::Write) && !Prot::READ_WRITE.allows(Access::Execute));
        assert!(Prot::READ_EXECUTE.allows(Access::Execute) && !Prot::READ_EXECUTE.allows(Access::Write));
    }
}
