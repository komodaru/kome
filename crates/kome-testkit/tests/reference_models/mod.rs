//! 参照モデル (レビュー 3c0c986 §2)。kome の名前を一つも使わない (lint `reference-independent`)。
//! 表現は製品と違うものを選ぶ: マッピングは頁ごとの札と境界の印、保持は資源ごとの数の表と荷物の列、期限は
//! 毎回全てを見て最も早いものを選ぶ列。

use std::collections::VecDeque;

/// 頁の権限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Perm {
    None,
    Read,
    ReadWrite,
}

/// 一つの頁が見せているもの: 二つの実体のどちらの、何頁目を、どの権限で。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label {
    pub backing: usize,
    pub page: u64,
    pub perm: Perm,
}

/// 四頁の空間。`cuts[i]` は頁 `i` と頁 `i + 1` の間でマッピングが分かれているか。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub pages: [Label; 4],
    pub cuts: [bool; 3],
}

/// 区切りごとに選ぶ札の元: (実体, 頁の位置のずれ, 権限)。同じ実体で続くもの、権限だけ違うもの、別の実体、
/// 同じ実体で位置が続かないもの。
const KINDS: [(usize, u64, Perm); 4] = [(0, 0, Perm::Read), (0, 0, Perm::ReadWrite), (1, 0, Perm::Read), (0, 8, Perm::Read)];

impl Layout {
    /// 全ての分け方と、区切りごとの全ての札の選び方。
    pub fn every() -> Vec<Layout> {
        let mut all = Vec::new();
        for mask in 0..8u32 {
            let cuts = [mask & 1 != 0, mask & 2 != 0, mask & 4 != 0];
            let pieces = 1 + cuts.iter().filter(|cut| **cut).count();
            let choices = KINDS.len().pow(u32::try_from(pieces).unwrap());
            for choice in 0..choices {
                let mut pages = [Label { backing: 0, page: 0, perm: Perm::None }; 4];
                let mut piece = 0;
                for (at, page) in pages.iter_mut().enumerate() {
                    if at > 0 && cuts[at - 1] {
                        piece += 1;
                    }
                    let (backing, shift, perm) = KINDS[choice / KINDS.len().pow(u32::try_from(piece).unwrap()) % KINDS.len()];
                    *page = Label { backing, page: shift + u64::try_from(at).unwrap(), perm };
                }
                all.push(Layout { pages, cuts });
            }
        }
        all
    }

    /// マッピングごとの (最初の頁, 頁の数)。
    pub fn pieces(&self) -> Vec<(usize, usize)> {
        let mut pieces = vec![(0, 1)];
        for at in 1..4 {
            if self.cuts[at - 1] {
                pieces.push((at, 1));
            } else {
                pieces.last_mut().unwrap().1 += 1;
            }
        }
        pieces
    }

    /// マッピングの数。
    pub fn count(&self) -> u64 {
        1 + u64::try_from(self.cuts.iter().filter(|cut| **cut).count()).unwrap()
    }

    /// 頁 `from..to` を `perm` にした後。全てが既に `perm` なら `None` (何も変わらない)。
    ///
    /// 範囲の両端で分け、範囲の頁の権限を変え、範囲の手前の境界から範囲の直後の境界までのうち、隣の頁と
    /// 同じ実体の続きを同じ権限で見せている所の境界を消す。範囲から離れた境界は変えない。
    pub fn protect(&self, from: usize, to: usize, perm: Perm) -> Option<Layout> {
        if self.pages[from..to].iter().all(|page| page.perm == perm) {
            return None;
        }
        let mut next = *self;
        for page in &mut next.pages[from..to] {
            page.perm = perm;
        }
        if from > 0 {
            next.cuts[from - 1] = true;
        }
        if to < 4 {
            next.cuts[to - 1] = true;
        }
        for at in from.saturating_sub(1)..to.min(3) {
            let (left, right) = (next.pages[at], next.pages[at + 1]);
            if left.backing == right.backing && left.page + 1 == right.page && left.perm == right.perm {
                next.cuts[at] = false;
            }
        }
        Some(next)
    }
}

/// 送信の結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendOutcome {
    Accepted,
    Full,
    NotHeld,
    Quota,
}

/// 受信の結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiveOutcome {
    Empty,
    Data { byte: u8, parcel: Option<usize> },
    Quota,
}

/// プロセスごと・資源ごとの保持の数と、送られて運ばれている荷物 (送り手, 資源, 中身) の列。
pub struct Holdings {
    held: Vec<Vec<u32>>,
    quota: Vec<u64>,
    queue: VecDeque<(usize, Option<usize>, u8)>,
    capacity: usize,
}

impl Holdings {
    pub fn new(processes: usize, resources: usize, capacity: usize) -> Holdings {
        Holdings { held: vec![vec![0; resources]; processes], quota: vec![u64::MAX; processes], queue: VecDeque::new(), capacity }
    }

    pub fn hold(&mut self, process: usize, resource: usize) {
        self.held[process][resource] += 1;
    }

    pub fn held(&self, process: usize, resource: usize) -> u32 {
        self.held[process][resource]
    }

    pub fn queued(&self) -> u64 {
        u64::try_from(self.queue.len()).unwrap()
    }

    pub fn set_quota(&mut self, process: usize, quota: u64) {
        self.quota[process] = quota;
    }

    /// 割り当てが使用量以下か (この後の増える操作は拒まれる)。
    pub fn at_or_over(&self, process: usize) -> bool {
        self.used(process) >= self.quota[process]
    }

    /// 次に受け取る荷物の送り手。
    pub fn next_sender(&self) -> Option<usize> {
        self.queue.front().map(|(sender, _, _)| *sender)
    }

    /// 割り当てに数える量: 持っている資源の種類数と、自分が送って運ばれている荷物の数。
    fn used(&self, process: usize) -> u64 {
        let kinds = self.held[process].iter().filter(|count| **count > 0).count();
        let carried = self.queue.iter().filter(|(sender, parcel, _)| *sender == process && parcel.is_some()).count();
        u64::try_from(kinds + carried).unwrap()
    }

    /// 増えて上限を超えるときだけ拒む。
    fn refuses(&self, process: usize, before: u64, after: u64) -> bool {
        after > before && after > self.quota[process]
    }

    pub fn send(&mut self, process: usize, parcel: Option<usize>, byte: u8) -> SendOutcome {
        if let Some(resource) = parcel {
            let count = self.held[process][resource];
            if count == 0 {
                return SendOutcome::NotHeld;
            }
            let before = self.used(process);
            let after = before - u64::from(count == 1) + 1;
            if self.refuses(process, before, after) {
                return SendOutcome::Quota;
            }
        }
        if self.queue.len() == self.capacity {
            return SendOutcome::Full;
        }
        if let Some(resource) = parcel {
            self.held[process][resource] -= 1;
        }
        self.queue.push_back((process, parcel, byte));
        SendOutcome::Accepted
    }

    pub fn receive(&mut self, process: usize) -> ReceiveOutcome {
        let Some(&(sender, parcel, byte)) = self.queue.front() else { return ReceiveOutcome::Empty };
        if let Some(resource) = parcel {
            let before = self.used(process);
            let new_kind = u64::from(self.held[process][resource] == 0);
            let after = before + new_kind - u64::from(sender == process);
            if self.refuses(process, before, after) {
                return ReceiveOutcome::Quota;
            }
            self.held[process][resource] += 1;
        }
        self.queue.pop_front();
        ReceiveOutcome::Data { byte, parcel }
    }

    /// 保持を一つ手放す。持っていなければ拒む (false)。
    pub fn release(&mut self, process: usize, resource: usize) -> bool {
        let count = &mut self.held[process][resource];
        if *count == 0 {
            return false;
        }
        *count -= 1;
        true
    }
}

/// 待機を始めた結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waiting {
    Blocked,
    Signaled,
    TimedOut,
}

/// 起きたスレッドと、その理由。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    Signaled(usize),
    TimedOut(usize),
}

/// 期限の持ち主。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    Timer(usize),
    Wait(usize),
}

/// タイマの設定: 期限、登録順、周期。
#[derive(Clone, Copy, Debug)]
struct Armed {
    at: u64,
    seq: u64,
    period: Option<u64>,
}

/// 待機: 対象、期限 (時刻と登録順)、対象の待ち行列での順。
#[derive(Clone, Copy, Debug)]
struct Wait {
    object: usize,
    deadline: Option<(u64, u64)>,
    order: u64,
}

/// 期限を一つずつ処理する時間の流れ。タイマ `t` は資源 `t % 資源の数` を通知する。
pub struct Timeline {
    now: u64,
    seq: u64,
    order: u64,
    keep: Vec<bool>,
    max: u64,
    counts: Vec<u64>,
    timers: Vec<Option<Armed>>,
    waits: Vec<Option<Wait>>,
    woken: Vec<Wake>,
}

impl Timeline {
    pub fn new(now: u64, keep: Vec<bool>, max: u64, timers: usize, threads: usize) -> Timeline {
        Timeline { now, seq: 0, order: 0, keep: keep.clone(), max, counts: vec![0; keep.len()], timers: vec![None; timers], waits: vec![None; threads], woken: Vec::new() }
    }

    pub fn now(&self) -> u64 {
        self.now
    }

    pub fn count(&self, object: usize) -> u64 {
        self.counts[object]
    }

    pub fn waiting(&self, thread: usize) -> bool {
        self.waits[thread].is_some()
    }

    pub fn take_woken(&mut self) -> Vec<Wake> {
        std::mem::take(&mut self.woken)
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    pub fn arm(&mut self, timer: usize, at: u64, period: Option<u64>) {
        let seq = self.next_seq();
        self.timers[timer] = Some(Armed { at, seq, period });
    }

    pub fn disarm(&mut self, timer: usize) -> bool {
        self.timers[timer].take().is_some()
    }

    pub fn wait(&mut self, thread: usize, object: usize, deadline: Option<u64>) -> Waiting {
        if self.counts[object] > 0 {
            if !self.keep[object] {
                self.counts[object] -= 1;
            }
            return Waiting::Signaled;
        }
        if deadline.is_some_and(|at| at <= self.now) {
            return Waiting::TimedOut;
        }
        let deadline = deadline.map(|at| (at, self.next_seq()));
        self.order += 1;
        self.waits[thread] = Some(Wait { object, deadline, order: self.order });
        Waiting::Blocked
    }

    /// 外から数を一つ増やす。上限を超えるなら何も変えずに拒む (false)。
    pub fn signal(&mut self, object: usize) -> bool {
        if self.counts[object] >= self.max {
            return false;
        }
        self.counts[object] += 1;
        self.settle(object);
        true
    }

    /// 数を 0 にする (誰も起きない)。
    pub fn clear(&mut self, object: usize) {
        self.counts[object] = 0;
    }

    /// 数が 0 でない間、対象の待機を待ち始めた順に起こす。
    fn settle(&mut self, object: usize) {
        loop {
            if self.counts[object] == 0 {
                return;
            }
            let first = self.waits.iter().enumerate().filter_map(|(thread, wait)| wait.filter(|wait| wait.object == object).map(|wait| (wait.order, thread))).min();
            let Some((_, thread)) = first else { return };
            self.waits[thread] = None;
            self.woken.push(Wake::Signaled(thread));
            if !self.keep[object] {
                self.counts[object] -= 1;
            }
        }
    }

    /// まだ処理していない期限 (時刻, 登録順, 持ち主) を全て並べる。
    fn pending(&self) -> Vec<(u64, u64, Due)> {
        let timers = self.timers.iter().enumerate().filter_map(|(at, armed)| armed.map(|armed| (armed.at, armed.seq, Due::Timer(at))));
        let waits = self.waits.iter().enumerate().filter_map(|(at, wait)| wait.and_then(|wait| wait.deadline).map(|(when, seq)| (when, seq, Due::Wait(at))));
        timers.chain(waits).collect()
    }

    pub fn next_deadline(&self) -> Option<u64> {
        self.pending().iter().map(|(at, _, _)| *at).min()
    }

    /// `to` までの期限を、(時刻, 登録順) の最も早いものから一つずつ処理する。時刻の範囲を出て止まった周期
    /// タイマの数を返す。
    pub fn advance(&mut self, to: u64) -> usize {
        let mut stopped = 0;
        while let Some((at, _, what)) = self.pending().into_iter().filter(|(at, _, _)| *at <= to).min_by_key(|(at, seq, _)| (*at, *seq)) {
            match what {
                Due::Timer(timer) => {
                    let armed = self.timers[timer].take().unwrap();
                    if let Some(period) = armed.period {
                        match at.checked_add(period) {
                            Some(next) => {
                                let seq = self.next_seq();
                                self.timers[timer] = Some(Armed { at: next, seq, period: Some(period) });
                            }
                            None => stopped += 1,
                        }
                    }
                    let object = timer % self.counts.len();
                    self.counts[object] = (self.counts[object] + 1).min(self.max);
                    self.settle(object);
                }
                Due::Wait(thread) => {
                    self.waits[thread] = None;
                    self.woken.push(Wake::TimedOut(thread));
                }
            }
        }
        self.now = self.now.max(to);
        stopped
    }
}
