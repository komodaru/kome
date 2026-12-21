//! アドレス空間の独立したモデル: ページ番号から中身への単純な表。
//!
//! kome のマッピング (区間の列、分割、世代) とは別の表現で同じ意味を持つ。
//! 両者の見え方が一致することを [`crate::sim`] が操作のたびに確かめる。
//!
//! 権限とアクセスの種類も、kome の型 (`Prot`、`Access`) を使わずにここで定義する。
//! モデルが kome の判定を呼ぶと、判定の誤りが両方に同じように現れて見つからない。
//! kome から借りるのは実体の ID だけである (lint `independent-model`)。

use std::collections::BTreeMap;

use kome::BackingId;

/// モデルの権限。三つの許可と二つの修飾 (見張り、書き込み時の複製) を、入力の真偽値のまま持つ。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Perm {
    /// 読み出せる。
    pub read: bool,
    /// 書き込める。
    pub write: bool,
    /// 実行できる。
    pub execute: bool,
    /// 見張り: どのアクセスもできず、触れると見張りの失敗になる。
    pub guard: bool,
    /// 書き込み時の複製: 書き込みは複製の失敗になる。書き込みの許可とは同時に持たない。
    pub copy: bool,
}

impl Perm {
    /// どのアクセスもできない。
    pub const NONE: Perm = Perm { read: false, write: false, execute: false, guard: false, copy: false };

    /// 5 ビットの数から作る (読み出し 1、書き込み 2、実行 4、見張り 8、複製 16)。複製のビットが立っていれば、
    /// 書き込みのビットは無視する (書き込みと複製を同時に持つ権限は無い)。
    #[must_use]
    pub const fn from_bits(bits: u8) -> Perm {
        let copy = bits & 16 != 0;
        Perm { read: bits & 1 != 0, write: bits & 2 != 0 && !copy, execute: bits & 4 != 0, guard: bits & 8 != 0, copy }
    }

    /// このアクセスができるか。
    #[must_use]
    pub const fn permits(self, touch: Touch) -> bool {
        if self.guard {
            return false;
        }
        match touch {
            Touch::Read => self.read,
            Touch::Write => self.write,
            Touch::Execute => self.execute,
        }
    }

    /// `to` へ変えると、できなくなるアクセスがあるか。
    #[must_use]
    pub fn loses(self, to: Perm) -> bool {
        Touch::ALL.into_iter().any(|touch| self.permits(touch) && !to.permits(touch))
    }

    /// 自分だけの実体へ写した後の権限: 複製を書き込みの許可に替える。
    #[must_use]
    pub const fn copied(self) -> Perm {
        Perm { write: self.write || self.copy, copy: false, ..self }
    }
}

/// モデルのアクセスの種類。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Touch {
    /// 読み出し。
    Read,
    /// 書き込み。
    Write,
    /// 実行。
    Execute,
}

impl Touch {
    /// すべての種類。
    pub const ALL: [Touch; 3] = [Touch::Read, Touch::Write, Touch::Execute];
}

/// 一ページの中身。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    /// 予約だけ。
    Reserved,
    /// 実体の `offset` バイト目から始まるページ。
    Backed {
        /// 内容を持つ実体。
        backing: BackingId,
        /// 実体の中の位置。
        offset: u64,
        /// 権限。
        prot: Perm,
    },
}

/// モデルが予想する、一バイトのアクセスの結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect {
    /// マッピングが無い。
    Unmapped,
    /// 予約だけ。
    Reserved,
    /// 権限が無い。
    Denied,
    /// 見張りのあるページ。
    Guarded,
    /// 書き込み時の複製のページへの書き込み。
    CopyOnWrite,
    /// 実体のこの位置に届く。
    Reaches(BackingId, u64),
}

/// 一つのアドレス空間のモデル。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pages {
    pages: BTreeMap<u64, Page>,
}

impl Pages {
    /// 範囲のどこかにページがあるか。
    #[must_use]
    pub fn any(&self, first: u64, count: u64) -> bool {
        self.pages.range(first..first.saturating_add(count)).next().is_some()
    }

    /// 実体のあるページの数。
    #[must_use]
    pub fn backed_pages(&self) -> u64 {
        self.pages.values().filter(|page| matches!(page, Page::Backed { .. })).fold(0u64, |count, _| count.saturating_add(1))
    }

    /// 実体のあるページのうち、番号の小さい方から `nth` 番目 (数を超えたら折り返す)。無ければ `None`。
    #[must_use]
    pub fn nth_backed(&self, nth: u64) -> Option<u64> {
        let backed = || self.pages.iter().filter(|(_, page)| matches!(page, Page::Backed { .. })).map(|(number, _)| *number);
        let count = backed().fold(0u64, |count, _| count.saturating_add(1));
        let skip = usize::try_from(nth.checked_rem(count)?).ok()?;
        backed().nth(skip)
    }

    /// 範囲のすべてが実体のあるページか。
    #[must_use]
    pub fn all_backed(&self, first: u64, count: u64) -> bool {
        (first..first.saturating_add(count)).all(|page| matches!(self.pages.get(&page), Some(Page::Backed { .. })))
    }

    /// 範囲へ、`source` の先頭から順にページを置く。
    pub fn map(&mut self, first: u64, count: u64, source: Option<(BackingId, u64)>, prot: Perm, page_size: u64) {
        for index in 0..count {
            let page = match source {
                None => Page::Reserved,
                Some((backing, offset)) => {
                    Page::Backed { backing, offset: offset.saturating_add(index.saturating_mul(page_size)), prot }
                }
            };
            self.pages.insert(first.saturating_add(index), page);
        }
    }

    /// 範囲のページを外す。外した数と、実体のあるページを外したかを返す。
    pub fn unmap(&mut self, first: u64, count: u64) -> (u64, bool) {
        let mut removed = 0u64;
        let mut backed = false;
        for page in first..first.saturating_add(count) {
            match self.pages.remove(&page) {
                Some(Page::Backed { .. }) => {
                    removed = removed.saturating_add(1);
                    backed = true;
                }
                Some(Page::Reserved) => removed = removed.saturating_add(1),
                None => {}
            }
        }
        (removed, backed)
    }

    /// 範囲の実体のあるページの権限を変える。変わったページがあるかと、できなくなった
    /// アクセスがあるかを返す。
    pub fn protect(&mut self, first: u64, count: u64, to: Perm) -> (bool, bool) {
        let mut changed = false;
        let mut lost = false;
        for page in first..first.saturating_add(count) {
            if let Some(Page::Backed { prot, .. }) = self.pages.get_mut(&page) {
                changed = changed || *prot != to;
                lost = lost || prot.loses(to);
                *prot = to;
            }
        }
        (changed, lost)
    }

    /// 範囲を `backing` の `offset` から先へ差し替えられるか: 全てのページが実体を見せ、同じ権限で、それが書き込み時の
    /// 複製であり、どのページも `backing` を見せていない。
    #[must_use]
    pub fn privatizable(&self, first: u64, count: u64, backing: BackingId) -> bool {
        let mut prots = (first..first.saturating_add(count)).map(|page| match self.pages.get(&page) {
            Some(Page::Backed { backing: shown, prot, .. }) if *shown != backing && prot.copy => Some(*prot),
            Some(Page::Backed { .. } | Page::Reserved) | None => None,
        });
        let Some(Some(head)) = prots.next() else { return false };
        prots.all(|prot| prot == Some(head))
    }

    /// 範囲のページを、`backing` の `offset` から先を写した後の権限で見せるページに替える。
    pub fn privatize(&mut self, first: u64, count: u64, backing: BackingId, offset: u64, page_size: u64) {
        for index in 0..count {
            let page = first.saturating_add(index);
            if let Some(Page::Backed { prot, .. }) = self.pages.get(&page).copied() {
                let at = offset.saturating_add(index.saturating_mul(page_size));
                self.pages.insert(page, Page::Backed { backing, offset: at, prot: prot.copied() });
            }
        }
    }

    /// ページ `page` の中身。
    #[must_use]
    pub fn page(&self, page: u64) -> Option<Page> {
        self.pages.get(&page).copied()
    }

    /// ページ `page` が、一つ前のページと同じ権限で、同じ実体の続きを見せているか
    /// (二つを一つの区間として表せるか)。
    #[must_use]
    pub fn continues(&self, page: u64, page_size: u64) -> bool {
        let Some(before) = page.checked_sub(1) else { return false };
        match (self.pages.get(&before), self.pages.get(&page)) {
            (
                Some(Page::Backed { backing, offset, prot }),
                Some(Page::Backed { backing: next, offset: follows, prot: same }),
            ) => backing == next && prot == same && offset.checked_add(page_size) == Some(*follows),
            (Some(Page::Backed { .. } | Page::Reserved) | None, Some(Page::Backed { .. } | Page::Reserved) | None) => false,
        }
    }

    /// ページの先頭から `within` バイト目へのアクセスの結果。
    #[must_use]
    pub fn expect(&self, page: u64, within: u64, touch: Touch) -> Expect {
        match self.pages.get(&page) {
            None => Expect::Unmapped,
            Some(Page::Reserved) => Expect::Reserved,
            Some(Page::Backed { backing, offset, prot }) => {
                let copying = prot.copy && touch == Touch::Write;
                let open = Perm { guard: false, ..*prot };
                if prot.permits(touch) {
                    Expect::Reaches(*backing, offset.saturating_add(within))
                } else if !copying && !open.permits(touch) {
                    Expect::Denied
                } else if prot.guard {
                    Expect::Guarded
                } else {
                    Expect::CopyOnWrite
                }
            }
        }
    }

    /// 実体 `backing` の `offset` のバイトを、実行の許可で見せているアドレスの全て。見張りのある頁も、
    /// 見張りが外れれば同じ中身を実行できるので含む。
    pub fn executes(&self, backing: BackingId, offset: u64, page_size: u64) -> impl Iterator<Item = u64> + '_ {
        self.pages.iter().filter_map(move |(page, shown)| match shown {
            Page::Backed { backing: mine, offset: first, prot } if *mine == backing && prot.execute => {
                let within = offset.checked_sub(*first).filter(|within| *within < page_size)?;
                page.checked_mul(page_size)?.checked_add(within)
            }
            Page::Backed { .. } | Page::Reserved => None,
        })
    }

    /// この実体を見せているページがあるか。
    #[must_use]
    pub fn shows(&self, backing: BackingId) -> bool {
        self.pages.values().any(|page| matches!(page, Page::Backed { backing: shown, .. } if *shown == backing))
    }

    /// 見せている実体の一覧。
    pub fn backings(&self) -> impl Iterator<Item = BackingId> + '_ {
        self.pages.values().filter_map(|page| match page {
            Page::Backed { backing, .. } => Some(*backing),
            Page::Reserved => None,
        })
    }
}
