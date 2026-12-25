//! 実行待ちの列: 次に実行権を貸すスレッドを、スレッドの数によらない手数で選ぶ。
//!
//! 列は、(優先度が高い, 先に実行待ちになった) の順で最も前のものが先頭に来るヒープである。
//! 先頭を見るのは一手、出し入れと優先度の変更は列の長さの対数の手数で済む。
//! 各スレッドは列の中の自分の位置を持つので、名指しの取り出しも探さない。
//!
//! 列にあるのは「いま貸せるスレッド」だけである。実行待ちで、停止要求が無く、プロセスに
//! 古い世代の実行が残っていない (台帳 MEM-3) スレッドがちょうど列にある (台帳 RUN-2)。
//! 古い世代の実行が残るプロセスのスレッドは列から外し、残りが無くなった時に、元の順番の
//! まま戻す。

use crate::save::persist_record;
use crate::error::{Error, Invariant};
use crate::heap::{self, Ordered};
use crate::id::{Arena, ProcessId, ThreadId, kind};
use crate::kernel::Kernel;
use crate::sched::Priority;
use crate::store::plain_try_clone;
use crate::thread::{Run, Thread};

/// 列の一つの席。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub(crate) priority: Priority,
    /// 実行待ちになった順番 ([`Kernel::next_seq`])。
    pub(crate) turn: u64,
    pub(crate) thread: ThreadId,
}

plain_try_clone!(Waiting);

impl Waiting {
    /// `other` より先に貸すか。
    ///
    /// # 契約
    /// - 後: `lent_before` で `self` を `other` より先に貸すときちょうど真
    pub(crate) const fn ahead_of(&self, other: &Waiting) -> bool {
        lent_before((self.priority, self.turn), (other.priority, other.turn))
    }
}

/// (優先度, 実行待ちになった順番) の `a` を `b` より先に貸すか。優先度が高い方、同じなら
/// 先に実行待ちになった方。整数だけで決まり、どの二つも必ず順序が付く (Kani が全ての値で示す)。
///
/// # 契約
/// - 後: 優先度が高いか、同じで順番が小さいときちょうど真。どの二つにも順序が付き、推移的で、自分より先ではない @kani(the_lending_order_is_a_strict_total_order)
pub(crate) const fn lent_before(a: (Priority, u64), b: (Priority, u64)) -> bool {
    a.0.get() > b.0.get() || (a.0.get() == b.0.get() && a.1 < b.1)
}

const BROKEN: Error = Error::Broken(Invariant::RunQueue);

impl Ordered for Waiting {
    const BROKEN: Error = BROKEN;

    #[inline(always)]
    fn precedes(&self, other: &Waiting) -> bool {
        self.ahead_of(other)
    }
}

impl Kernel {
    /// 読み込んだ列の席の位置を、それぞれのスレッドに入れる。
    ///
    /// # 契約
    /// - 拒む: 席のスレッドが無ければ `Broken(RunQueue)`
    /// - 後: 列の全ての席を、そのスレッドが自分の位置として持つ
    /// - 変える: self.ready, self.threads
    /// - 失敗: 変えうる self.ready, self.threads — 読み込みは失敗した `Kernel` を捨てる
    /// - 不変: 列の席と、スレッドが持つ位置は一致する @inv(RUN-2)
    pub(crate) fn ready_rebuild(&mut self) -> Result<(), Error> {
        heap::rebuild(&mut self.ready, &mut |waiting, at| seat(&mut self.threads, waiting, at))
    }

    /// 実行待ちの末尾の順番を与えて、列へ入れる。容量は [`Kernel::create_thread`] が確保してある。
    ///
    /// # 契約
    /// - 前: `thread` は実行待ちで停止要求が無く、列に無い。列の容量は `create_thread` が確保してある
    /// - 拒む: `thread` が無いか既に列にあれば `Broken(RunQueue)`、所属するプロセスが無ければ `Broken(ProcessTree)`
    /// - 後: `thread` に末尾の順番を与え、プロセスに古い世代の実行が残っていなければ列へ入れる
    /// - 変える: self.seq, self.threads, self.ready
    /// - 失敗: 何も変えない
    /// - 不変: 列はいま貸せるスレッドをちょうど一度ずつ含む @inv(RUN-2) @inv(MEM-3)
    pub(crate) fn enqueue(&mut self, thread: ThreadId) -> Result<(), Error> {
        let turn = self.next_seq();
        self.threads.get_mut(thread).ok_or(BROKEN)?.turn = turn;
        self.queue(thread)
    }

    /// 順番を変えずに列へ入れる。古い世代の実行が残るプロセスのスレッドは入れない
    /// (残りが無くなった時に [`Kernel::let_in`] が入れる)。
    ///
    /// # 契約
    /// - 前: `thread` は実行待ちで停止要求が無く、列に無い
    /// - 拒む: `thread` が無いか既に列にあるか、列の容量が尽きていれば `Broken(RunQueue)`、所属するプロセスが無ければ `Broken(ProcessTree)`
    /// - 後: 順番を変えずに列へ入れる。プロセスに古い世代の実行が残っていれば入れない
    /// - 変える: self.ready, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 列はいま貸せるスレッドをちょうど一度ずつ含み、先頭が最も先に貸すスレッド @inv(RUN-2)
    fn queue(&mut self, thread: ThreadId) -> Result<(), Error> {
        let entry = self.threads.get(thread).ok_or(BROKEN)?;
        if entry.queued.is_some() {
            return Err(BROKEN);
        }
        let owner = self.processes.get(entry.process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        if owner.stale_runners != 0 {
            return Ok(());
        }
        let at = self.ready.len();
        self.ready.push_within(Waiting { priority: entry.priority, turn: entry.turn, thread }).map_err(|_| BROKEN)?;
        self.place(at)
    }

    /// 列の `at` の席を取り除いて返す。
    ///
    /// # 契約
    /// - 拒む: 列が空か `at` が列の外なら `Broken(RunQueue)`
    /// - 後: `at` の席を取り除いて返し、席のスレッドの位置の記録を消し、残りを並べ直す
    /// - 変える: self.ready, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 列はヒープの順序を保つ @inv(RUN-2)
    pub(crate) fn unqueue(&mut self, at: usize) -> Result<Waiting, Error> {
        let (gone, refill) = heap::detach(&mut self.ready, at)?;
        // 終了の途中では、スレッドの記録は既に無い。
        if let Some(entry) = self.threads.get_mut(gone.thread) {
            entry.queued = None;
        }
        if let Some(at) = refill {
            self.place(at)?;
        }
        Ok(gone)
    }

    /// 貸せる状態だったスレッドを列から外す。`queued` はそのスレッドが持っていた位置。
    /// 位置が無いのは、プロセスに古い世代の実行が残っていて列から外してあるときだけである。
    ///
    /// # 契約
    /// - 前: `thread` は貸せる状態だった。`queued` はそのスレッドの列の位置
    /// - 拒む: 位置の席が別のスレッドか、位置が無いのにプロセスに古い世代の実行が無ければ `Broken(RunQueue)`。プロセスが無ければ `Broken(ProcessTree)`
    /// - 後: `thread` が列に無い
    /// - 変える: self.ready, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 列はいま貸せるスレッドだけを含む @inv(RUN-2)
    pub(crate) fn leave(&mut self, thread: ThreadId, process: ProcessId, queued: Option<usize>) -> Result<(), Error> {
        match queued {
            Some(at) => {
                if self.unqueue(at)?.thread == thread { Ok(()) } else { Err(BROKEN) }
            }
            None => {
                let owner = self.processes.get(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
                if owner.stale_runners == 0 { Err(BROKEN) } else { Ok(()) }
            }
        }
    }

    /// 列にあるスレッドの優先度を変え、席を正しい位置へ動かす。
    ///
    /// # 契約
    /// - 前: `at` は列にあるスレッドの位置
    /// - 拒む: `at` が列の外なら `Broken(RunQueue)`
    /// - 後: 席の優先度が `priority` になり、正しい位置へ動く
    /// - 変える: self.ready, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 列の先頭が最も先に貸すスレッド @inv(RUN-2)
    pub(crate) fn requeue(&mut self, at: usize, priority: Priority) -> Result<(), Error> {
        self.ready.get_mut(at).ok_or(BROKEN)?.priority = priority;
        self.place(at)
    }

    /// `process` に古い世代の実行が残っている間、そのスレッドを列から外す。確保しない。
    ///
    /// # 契約
    /// - 前: `process` に古い世代の実行が残り始めた
    /// - 拒む: プロセスかスレッドの記録が食い違えば `Broken(ProcessTree)`、列が食い違えば `Broken(RunQueue)`
    /// - 後: `process` のスレッドが一つも列に無い。確保しない
    /// - 変える: self.ready, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 古い世代の実行が残るプロセスへ貸さない @inv(MEM-3) @inv(RUN-2)
    pub(crate) fn hold_back(&mut self, process: ProcessId) -> Result<(), Error> {
        let mut member = 0usize;
        while let Some(thread) = self.member(process, member)? {
            member = member.saturating_add(1);
            if let Some(at) = self.threads.get(thread).ok_or(Error::Broken(Invariant::ProcessTree))?.queued {
                self.unqueue(at)?;
            }
        }
        Ok(())
    }

    /// 古い世代の実行が無くなった `process` の、貸せるスレッドを元の順番のまま列へ戻す。
    ///
    /// # 契約
    /// - 前: `process` に古い世代の実行が残っていない
    /// - 拒む: プロセスかスレッドの記録が食い違えば `Broken(ProcessTree)`、列が食い違えば `Broken(RunQueue)`
    /// - 後: `process` の、実行待ちで停止要求の無いスレッドが、元の順番のまま列にある
    /// - 変える: self.ready, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 列はいま貸せるスレッドをちょうど一度ずつ含む @inv(RUN-2) @inv(MEM-3)
    pub(crate) fn let_in(&mut self, process: ProcessId) -> Result<(), Error> {
        let mut member = 0usize;
        while let Some(thread) = self.member(process, member)? {
            member = member.saturating_add(1);
            let entry = self.threads.get(thread).ok_or(Error::Broken(Invariant::ProcessTree))?;
            if entry.run == Run::Ready && entry.suspend == 0 && entry.queued.is_none() {
                self.queue(thread)?;
            }
        }
        Ok(())
    }

    /// `at` の席を、ヒープの順序を保つ位置へ動かし、動いた席のスレッドへ位置を記録する。
    ///
    /// # 契約
    /// - 前: `at` の席のほかはヒープの順序を保っている
    /// - 拒む: 列が食い違えば `Broken(RunQueue)`
    /// - 後: 列全体がヒープの順序で、動いた席のスレッドの位置の記録が正しい
    /// - 変える: self.ready, self.threads
    /// - 失敗: 何も変えない
    /// - 不変: 列はヒープの順序を保ち、スレッドの位置の記録が列と一致する @inv(RUN-2)
    // 呼ぶ側へ展開させない。出し入れの各所へ展開すると、実行権を借りて返す道の命令の数が 5% 余り増えた
    // (bench-counts の「実行権を借りて返す」が 605 → 640)。
    #[inline(never)]
    fn place(&mut self, at: usize) -> Result<(), Error> {
        heap::place(&mut self.ready, at, &mut |waiting, at| seat(&mut self.threads, waiting, at))
    }

    /// # 契約
    /// - 拒む: `process` が無ければ `Broken(ProcessTree)`
    /// - 後: `process` の `at` 番目のスレッド。無ければ `Ok(None)`
    fn member(&self, process: ProcessId, at: usize) -> Result<Option<ThreadId>, Error> {
        let owner = self.processes.get(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        Ok(owner.threads.get(at).copied())
    }
}

/// 列の席が `at` へ動いたとき、そのスレッドへ位置を記録する。
///
/// # 契約
/// - 拒む: 席のスレッドが無ければ `Broken(RunQueue)`
/// - 後: 席のスレッドの位置の記録が `at`
/// - 変える: threads
/// - 失敗: 何も変えない
/// - 不変: スレッドの位置の記録が列と一致する @inv(RUN-2)
#[inline(always)]
fn seat(threads: &mut Arena<kind::Thread, Thread>, waiting: Waiting, at: usize) -> Result<(), Error> {
    threads.get_mut(waiting.thread).ok_or(BROKEN)?.queued = Some(at);
    Ok(())
}

persist_record!(Waiting { 1 => priority, 2 => turn, 3 => thread });
