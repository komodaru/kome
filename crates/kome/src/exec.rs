//! 実行器の契約: ゲスト命令を実行するもの (インタプリタ、JIT、ネイティブ実行) と kome の境界。
//!
//! kome は実行器の中身を知らない。決めるのは次の約束だけである。
//!
//! 1. 実行器は、実行権 ([`RunPermit`]) を借りている間だけ、そのスレッドを実行する。
//! 2. 実行器は区切りごとに、実行した量と中断の要求を確かめる。実行量を使い切ったら
//!    [`Stop::BudgetExhausted`]、中断を要求されていたら [`Stop::Interrupted`] で止まる。
//! 3. 実行器が使うのは、実行権が持つアドレス空間の世代 ([`RunPermit::map`]) で検証した
//!    マッピングだけである。
//! 4. 止まったとき、スレッドの続きを実行するのに要るものは全て文脈 ([`Executor::Context`]) に
//!    入っている。実行器の中にも worker の中にも残さない。だから次の実行は、どの worker が、
//!    どの実行器の値で行ってもよい (少ない worker で多くのスレッドを実行できる)。
//!
//! 文脈は [`Contexts`] が持つ。実行の間だけ [`start_run`] が取り出し、止まったら [`finish_run`] が
//! 戻す。取り出している文脈 ([`Loaded`]) は複製できず、二つの worker が同じスレッドの文脈を同時に
//! 持つことは無い。下の二つは `u8` (複製できる) か `Loaded` かだけが違う。
//!
//! ```
//! fn twice(context: u8) -> (u8, u8) { (context.clone(), context) }
//! ```
//!
//! ```compile_fail
//! fn twice(context: kome::Loaded<u8>) -> (kome::Loaded<u8>, kome::Loaded<u8>) { (context.clone(), context) }
//! ```
//!
//! 実行を始めると、実行権とその実行のために取り出した文脈は一つの値 ([`StartedRun`]) になる。
//! 終えるときも、拒否されて取り戻すときも、二つは一緒に動く。だから、別々の実行の実行権と文脈を
//! 組み合わせて終えることも、拒否の値から実行権だけを取り出して文脈を失うこともできない。
//! 部品から組み立てることもできない。
//!
//! ```compile_fail
//! fn join<C>(permit: kome::RunPermit, loaded: kome::Loaded<C>) -> kome::StartedRun<C> {
//!     kome::StartedRun { permit, loaded }
//! }
//! ```
//!
//! 文脈を取り出すのは [`start_run`] だけで、実行権をその値の中へ移す。実行権は複製できないので、
//! 一回の実行で文脈を取り出すのは一度だけである。取り出しの記録 (実行の番号と、置き場が取り出す
//! たびに発行する番号) は取り出した文脈ごとに一意で、置き場から記録を取り除いた後に同じスレッドの文脈を置き直しても、
//! 前に取り出した文脈がそれを上書きすることは無い。置き場だけを相手に取り出すことはできない。
//!
//! ```compile_fail
//! fn take<C>(contexts: &mut kome::Contexts<C>, permit: &kome::RunPermit) -> kome::Loaded<C> {
//!     contexts.load(permit).unwrap()
//! }
//! ```
//!
//! 置き場は、作るときに渡した `Kernel` の実行インスタンスに結びつく ([`Contexts::new`])。写しから
//! 復元した `Kernel` は別の実行インスタンスなので、その実行は元の `Kernel` の置き場では始めも
//! 終えもできない (どちらも何も変えずに `Foreign` で拒む)。
//!
//! [`run_once`] は、この約束どおりの一回ぶん (借りる、載せる、実行する、降ろす、返す) である。
//! 失敗は理由 ([`Error`]) だけで、借りた実行権は失敗を返す前に必ず返している。失敗の値から
//! 実行権を取り戻す口は型の上で無い (レビュー d39ef85 §1.2)。
//!
//! ```compile_fail
//! fn kept<E: kome::Executor>(
//!     kernel: &mut kome::Kernel,
//!     worker: kome::WorkerId,
//!     executor: &mut E,
//!     contexts: &mut kome::Contexts<E::Context>,
//! ) -> Option<kome::RunPermit> {
//!     match kome::run_once(kernel, worker, executor, contexts) {
//!         Err(kome::NotRun::NotStarted(refused)) => refused.into_permit(),
//!         _ => None,
//!     }
//! }
//! ```
//! worker が一つのホストはこれを繰り返す。worker ごとにホストのスレッドを持つホストは、
//! 「載せる、実行する、降ろす」を worker の側で行い、実行権と止まった理由を単一 writer へ送る。

use crate::error::{Error, Invariant, Refusal, Resource};
use crate::id::ThreadId;
use crate::kernel::InstanceId;
use crate::kernel::Kernel;
use crate::sched::{Budget, NotRelinquished, RunGen, RunPermit, Stop, ThreadFate, WorkerId};
use crate::store::List;

/// 実行器が止まった理由と、実行した量。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stopped {
    stop: Stop,
    consumed: Budget,
}

impl Stopped {
    /// 理由と実行した量から作る。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 理由と実行した量が渡したもの @test(each_stop_reason_decides_where_the_thread_goes)
    #[must_use]
    pub const fn new(stop: Stop, consumed: Budget) -> Stopped {
        Stopped { stop, consumed }
    }

    /// 止まった理由。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 止まった理由 @test(a_context_follows_its_thread_across_workers)
    #[must_use]
    pub const fn stop(&self) -> Stop {
        self.stop
    }

    /// 実行した量。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実行した量 @test(each_stop_reason_decides_where_the_thread_goes)
    #[must_use]
    pub const fn consumed(&self) -> Budget {
        self.consumed
    }
}

/// ゲスト命令を実行するもの。
pub trait Executor {
    /// スレッドの続きを実行するのに要るもの全て (レジスタ、実行位置など)。
    type Context;

    /// `context` の続きを、実行権の範囲で実行し、止まった理由と実行した量を返す。
    ///
    /// 戻るとき、続きの実行に要るものは全て `context` にある。
    ///
    /// # 契約
    /// - 前: `permit` は `Kernel::lent` を通った実行権で、`context` はそのスレッドの文脈 @caller
    /// - 後: 実行権の範囲で実行し、区切りごとに実行量と中断の要求を確かめて止まった。続きの実行に要るものは全て `context` にある
    /// - 変える: self, context
    fn run(&mut self, permit: &RunPermit, context: &mut Self::Context) -> Stopped;
}

/// 文脈を取り出した記録。どの実行のために、置き場の何番目の取り出しで取り出したか。
///
/// 取り出しの番号は置き場が取り出すたびに発行し、文脈を取り除いても戻さない (上限に達したら
/// 取り出しを拒む)。だから同じ置き場の中で二つの取り出しが同じ記録を持つことは無い。実行の番号は、
/// 同じ実行インスタンスの別の置き場で取り出した文脈と取り違えないためにある (実行の番号は実行
/// インスタンスの中で実行ごとに一意)。別の実行インスタンスの実行は、置き場の結びつきで拒む。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LoadTicket {
    run: RunGen,
    number: u64,
}

#[derive(Debug)]
enum Seat<C> {
    /// 実行していない。文脈はここにある。
    Parked(C),
    /// この取り出しで取り出している。
    Loaded(LoadTicket),
}

#[derive(Debug)]
struct Slot<C> {
    thread: ThreadId,
    seat: Seat<C>,
}

/// 実行のために取り出した、一つのスレッドの文脈。複製できない。[`Contexts::save`] で戻す。
///
/// [`start_run`] が取り出した文脈は、実行権と一緒に [`StartedRun`] に入る。
#[must_use = "取り出した文脈は Contexts::save で戻さなければならない"]
#[derive(Debug)]
pub struct Loaded<C> {
    thread: ThreadId,
    ticket: LoadTicket,
    context: C,
}

impl<C> Loaded<C> {
    /// 文脈の持ち主のスレッド。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 文脈の持ち主のスレッド @test(a_context_follows_its_thread_across_workers)
    #[must_use]
    pub const fn thread(&self) -> ThreadId {
        self.thread
    }

    /// 文脈。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 文脈への書き換えられる参照 @test(a_context_is_found_by_its_slot_and_never_by_an_earlier_thread)
    /// - 変える: self.context
    pub const fn context(&mut self) -> &mut C {
        &mut self.context
    }
}

/// スレッドごとの文脈の置き場。一つの実行インスタンスに結びつく。
///
/// スレッドを作ったら [`Contexts::insert`]、終了の通知 ([`crate::Effect::ThreadExited`]) を
/// 受けたら [`Contexts::remove`] を呼ぶ。
#[derive(Debug)]
pub struct Contexts<C> {
    /// 結びついた実行インスタンス。別の実行インスタンスの実行は、始めも終えもしない。
    instance: InstanceId,
    /// 発行した取り出しの番号の数。減らさない。
    issued: u64,
    /// スレッドのスロット番号で引く表。文脈を持たないスロットは空いている。
    slots: List<Option<Slot<C>>>,
    held: usize,
}

impl<C> Contexts<C> {
    /// `kernel` の実行インスタンスに結びついた、空の置き場。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 何も持たず、`kernel` の実行インスタンスに結びついた置き場。確保しない @test(a_context_is_found_by_its_slot_and_never_by_an_earlier_thread) @test(contexts_of_a_restored_kernel_refuse_the_runs_of_the_original)
    #[must_use]
    pub const fn new(kernel: &Kernel) -> Contexts<C> {
        Contexts { instance: kernel.instance(), issued: 0, slots: List::new(), held: 0 }
    }

    /// 結びついた実行インスタンス。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 作るときに渡した `Kernel` の実行インスタンス @test(contexts_of_a_restored_kernel_refuse_the_runs_of_the_original)
    #[must_use]
    pub const fn instance(&self) -> InstanceId {
        self.instance
    }

    /// 文脈を持っているスレッドの数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 文脈を持っているスレッドの数 @test(a_context_is_found_by_its_slot_and_never_by_an_earlier_thread)
    #[must_use]
    pub const fn len(&self) -> usize {
        self.held
    }

    /// 一つも持っていないか。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 一つも持っていないときちょうど真 @test(a_context_is_found_by_its_slot_and_never_by_an_earlier_thread)
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.held == 0
    }

    /// `thread` のスロットの席。スレッドの数によらず、一度で引く。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: スロットが表の外なら `None`
    /// - 後: `thread` のスロットの席への書き換えられる参照
    /// - 変える: self.slots
    fn seat(&mut self, thread: ThreadId) -> Option<&mut Option<Slot<C>>> {
        self.slots.get_mut(usize::try_from(thread.slot()).ok()?)
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: `thread` 自身の文脈の記録が無ければ `Refused(NoContext)` (同じスロットの前のスレッドの記録は引かない)
    /// - 後: `thread` の記録への書き換えられる参照 @test(a_context_is_found_by_its_slot_and_never_by_an_earlier_thread)
    /// - 変える: self.slots
    /// - 失敗: 何も変えない
    fn slot(&mut self, thread: ThreadId) -> Result<&mut Slot<C>, Error> {
        let slot = self.seat(thread).and_then(Option::as_mut).filter(|slot| slot.thread == thread);
        slot.ok_or(Error::Refused(Refusal::NoContext))
    }

    /// `thread` の最初の文脈を置く。
    ///
    /// `kernel` は置き場を作ったときと同じ実行インスタンスで、`thread` はその中で生きていなければ
    /// ならない (別の `Kernel` のスレッドや終了したスレッドの文脈が席を塞ぐのを防ぐ。レビュー e1a4c2c
    /// §2.4)。同じスロットに、終了した前のスレッドの文脈が残っていれば、それを取り除いて置き換え、
    /// 置いてあった文脈を返す (実行のために取り出していた記録なら、返す文脈は無い)。黙っては捨てない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `kernel` が置き場と別の実行インスタンスなら `Foreign`。`thread` が `kernel` で生きていなければ `Stale`/`Foreign`。`thread` の文脈が既にあれば `Refused(ContextBusy)`。スロット番号が表せなければ `Exhausted(Identifiers)`、表を伸ばせなければ `Exhausted(HostMemory)` @test(a_context_follows_its_thread_across_workers) @test(contexts_accept_only_live_threads_of_their_own_kernel)
    /// - 後: `thread` の文脈が `context` になる。スロットに終了したスレッドの文脈が残っていれば取り除いて、置いてあった文脈を返し (取り出し中の記録なら `None`)、持っている数は変わらない。残っていなければ `None` を返し、持っている数が一つ増える @test(a_context_follows_its_thread_across_workers) @test(a_context_left_by_an_ended_thread_gives_way_to_the_next_one)
    /// - 変える: self.slots, self.held
    /// - 失敗: 変えうる self.slots — 表を空の席で伸ばしてから拒むことがある。置いてある文脈と数は変えない @test(a_context_is_found_by_its_slot_and_never_by_an_earlier_thread) @test(contexts_accept_only_live_threads_of_their_own_kernel)
    pub fn insert(&mut self, kernel: &Kernel, thread: ThreadId, context: C) -> Result<Option<C>, Error> {
        if kernel.instance() != self.instance {
            return Err(Error::Foreign);
        }
        kernel.thread_phase(thread)?;
        let at = usize::try_from(thread.slot()).map_err(|_| Error::Exhausted(Resource::Identifiers))?;
        let missing = at.saturating_add(1).saturating_sub(self.slots.len());
        self.slots.reserve(missing)?;
        while self.slots.len() <= at {
            self.slots.push(None)?;
        }
        let Some(seat) = self.slots.get_mut(at) else { return Err(Error::Refused(Refusal::ContextBusy)) };
        // 生きているスレッドはスロットを共有しないので、席の主が `thread` でなければ、終了したスレッドである。
        let evicted = match seat.take() {
            None => {
                self.held = self.held.saturating_add(1);
                None
            }
            Some(occupant) if occupant.thread == thread => {
                *seat = Some(occupant);
                return Err(Error::Refused(Refusal::ContextBusy));
            }
            Some(Slot { seat: Seat::Parked(old), .. }) => Some(old),
            Some(Slot { seat: Seat::Loaded(_), .. }) => None,
        };
        *seat = Some(Slot { thread, seat: Seat::Parked(context) });
        Ok(evicted)
    }

    /// 実行権のスレッドの文脈を取り出す。[`start_run`] だけが、受け取った実行権について一度だけ呼ぶ。
    ///
    /// 文脈が無ければ `Refused(NoContext)`、既に取り出されていれば `Refused(ContextBusy)`。
    ///
    /// # 契約
    /// - 前: `permit` は置き場と同じ実行インスタンスの実行権で、この実行権で取り出すのは初めて (start_run が実行権を受け取って確かめる) @caller
    /// - 拒む: `permit` のスレッドの文脈が無ければ `Refused(NoContext)`、既に取り出していれば `Refused(ContextBusy)`、取り出しの番号を使い切っていれば `Exhausted(Identifiers)` @test(a_context_follows_its_thread_across_workers) @test(load_numbers_run_out_before_anything_changes)
    /// - 後: 文脈を取り出し、新しい取り出しの番号と、その実行のために取り出したことを記録する @test(a_context_follows_its_thread_across_workers) @test(a_context_removed_during_its_run_never_overwrites_the_one_put_in_its_place)
    /// - 変える: self.slots, self.issued
    /// - 失敗: 何も変えない @test(a_context_follows_its_thread_across_workers) @test(load_numbers_run_out_before_anything_changes)
    pub(crate) fn load(&mut self, permit: &RunPermit) -> Result<Loaded<C>, Error> {
        let thread = permit.thread();
        let number = self.issued.checked_add(1).ok_or(Error::Exhausted(Resource::Identifiers))?;
        let ticket = LoadTicket { run: permit.run(), number };
        let slot = self.slot(thread)?;
        // 取り出し中かを先に確かめ、置いてある文脈だけを取り出す (取り出してから戻す作りにしない)。
        if matches!(slot.seat, Seat::Loaded(_)) {
            return Err(Error::Refused(Refusal::ContextBusy));
        }
        let Seat::Parked(context) = core::mem::replace(&mut slot.seat, Seat::Loaded(ticket)) else {
            return Err(Error::Broken(Invariant::RunOnePermit));
        };
        self.issued = number;
        Ok(Loaded { thread, ticket, context })
    }

    /// 取り出しの番号を使い切る寸前にする。上限での拒否を確かめる試験のための入口。
    #[cfg(test)]
    pub(crate) fn use_up_load_numbers(&mut self) {
        self.issued = u64::MAX;
    }

    /// 取り出した文脈を戻す。[`finish_run`] だけが呼ぶ。
    ///
    /// その取り出しの記録が無ければ (スレッドの文脈を取り除いた後、置き直した後など)
    /// `Refused(NoContext)` を返し、文脈は捨てる。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: その取り出しの記録 (実行と取り出しの番号) が無ければ `Refused(NoContext)` で、文脈は捨てる @test(a_context_taken_for_an_earlier_run_is_not_put_back_over_a_later_one) @test(a_context_removed_during_its_run_never_overwrites_the_one_put_in_its_place)
    /// - 後: 文脈が置き場へ戻る @test(a_context_follows_its_thread_across_workers)
    /// - 変える: self.slots
    /// - 失敗: 何も変えない @test(a_context_taken_for_an_earlier_run_is_not_put_back_over_a_later_one)
    pub(crate) fn save(&mut self, loaded: Loaded<C>) -> Result<(), Error> {
        let Loaded { thread, ticket, context } = loaded;
        let slot = self.slot(thread)?;
        match &slot.seat {
            Seat::Loaded(taken) if *taken == ticket => {
                slot.seat = Seat::Parked(context);
                Ok(())
            }
            Seat::Loaded(_) | Seat::Parked(_) => Err(Error::Refused(Refusal::NoContext)),
        }
    }

    /// `thread` の文脈を取り除いて返す。実行のために取り出している間は、記録だけを取り除いて
    /// `None` を返す (後の [`Contexts::save`] は `Refused(NoContext)` になり、文脈は捨てられる)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `thread` の文脈の記録が無ければ `Refused(NoContext)` @test(a_context_is_found_by_its_slot_and_never_by_an_earlier_thread)
    /// - 後: 記録を取り除き、置いてあった文脈を返す。取り出している間なら `None` を返し、後の `save` は拒まれる @test(a_context_taken_for_an_earlier_run_is_not_put_back_over_a_later_one)
    /// - 変える: self.slots, self.held
    /// - 失敗: 何も変えない @test(a_context_is_found_by_its_slot_and_never_by_an_earlier_thread)
    pub fn remove(&mut self, thread: ThreadId) -> Result<Option<C>, Error> {
        let seat = self.seat(thread).filter(|seat| seat.as_ref().is_some_and(|slot| slot.thread == thread)).ok_or(Error::Refused(Refusal::NoContext))?;
        let slot = seat.take().ok_or(Error::Broken(Invariant::RunOnePermit))?;
        self.held = self.held.saturating_sub(1);
        Ok(match slot.seat {
            Seat::Parked(context) => Some(context),
            Seat::Loaded(_) => None,
        })
    }
}

/// 一回の実行の結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ran {
    thread: ThreadId,
    stopped: Stopped,
    fate: ThreadFate,
}

impl Ran {
    /// 実行したスレッド。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実行したスレッド @test(a_context_follows_its_thread_across_workers)
    #[must_use]
    pub const fn thread(&self) -> ThreadId {
        self.thread
    }

    /// 止まった理由と、実行した量。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 止まった理由と実行した量 @test(a_context_follows_its_thread_across_workers)
    #[must_use]
    pub const fn stopped(&self) -> Stopped {
        self.stopped
    }

    /// 実行権を返した後のスレッド。[`ThreadFate::Servicing`] なら、Personality が理由を見て処理する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実行権を返した後のスレッド @test(a_context_follows_its_thread_across_workers)
    #[must_use]
    pub const fn fate(&self) -> ThreadFate {
        self.fate
    }
}

/// 始めた実行: 実行権と、その実行のために取り出した文脈の組。
///
/// [`start_run`] だけが作り、[`finish_run`] がまとめて受け取る。中の二つは同じ実行のものである
/// (文脈は、この実行権で [`Contexts::load`] したもの)。
#[must_use = "始めた実行は finish_run で終える"]
#[derive(Debug)]
pub struct StartedRun<C> {
    permit: RunPermit,
    loaded: Loaded<C>,
}

impl<C> StartedRun<C> {
    /// 実行権。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: この実行の実行権 @test(two_started_runs_finish_with_their_own_contexts)
    #[must_use]
    pub const fn permit(&self) -> &RunPermit {
        &self.permit
    }

    /// 文脈。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: この実行のために取り出した文脈への書き換えられる参照 @test(two_started_runs_finish_with_their_own_contexts)
    /// - 変える: self.loaded
    pub const fn context(&mut self) -> &mut C {
        &mut self.loaded.context
    }

    /// 実行器へ渡す二つ ([`Executor::run`] の引数): 実行権 (読むだけ) と文脈。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 実行権 (読むだけ) と文脈 (書き換えられる) の組 @test(two_started_runs_finish_with_their_own_contexts)
    /// - 変える: self.loaded
    pub const fn parts(&mut self) -> (&RunPermit, &mut C) {
        (&self.permit, &mut self.loaded.context)
    }
}

/// 実行を始められなかった理由 ([`start_run`])。
#[must_use = "拒否された実行権は into_permit で取り戻す"]
#[derive(Debug, PartialEq, Eq)]
pub enum NotStarted {
    /// この `Kernel` が貸している実行権ではなかった (別の実行インスタンスのもの、返し済みのもの)。
    /// 何も変えておらず、文脈にも触れていない。実行権は貸した `Kernel` へ返す。
    Rejected {
        /// 受け取らなかった実行権。
        permit: RunPermit,
        /// 理由。
        error: Error,
    },
    /// 実行権はこの `Kernel` へ返した (スレッドはサービス中)。または、内部の障害を見つけた。
    Failed(Error),
}

impl NotStarted {
    /// 理由。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 拒否か失敗の理由 @test(a_run_that_cannot_proceed_still_returns_its_permit)
    #[must_use]
    pub const fn error(&self) -> Error {
        match self {
            NotStarted::Rejected { error, .. } | NotStarted::Failed(error) => *error,
        }
    }

    /// 受け取らなかった実行権を取り戻す。`Kernel` へ返し済みなら `None`。文脈は取り出していない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 実行権を `Kernel` へ返し済み (`Failed`) なら `None`
    /// - 後: 受け取らなかった実行権 @test(a_permit_of_another_kernel_never_runs_and_comes_back_whole)
    #[must_use]
    pub fn into_permit(self) -> Option<RunPermit> {
        match self {
            NotStarted::Rejected { permit, .. } => Some(permit),
            NotStarted::Failed(_) => None,
        }
    }
}

/// 実行を終えられなかった理由 ([`finish_run`])。
#[must_use = "拒否された実行は into_run で取り戻し、始めた Kernel の finish_run へ渡す"]
#[derive(Debug)]
pub enum NotFinished<C> {
    /// この `Kernel` が貸している実行権ではなかった。何も変えておらず、文脈も置き場へ戻していない。
    /// 始めた実行 (実行権と文脈) をそのまま返す。
    Rejected {
        /// 受け取らなかった実行。始めた `Kernel` の [`finish_run`] へ渡す。
        run: StartedRun<C>,
        /// 理由。
        error: Error,
    },
    /// 実行権はこの `Kernel` へ返した (スレッドはサービス中)。または、受理した後に内部の障害を見つけた。
    Failed(Error),
}

impl<C> NotFinished<C> {
    /// 理由。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 拒否か失敗の理由 @test(two_started_runs_finish_with_their_own_contexts)
    #[must_use]
    pub const fn error(&self) -> Error {
        match self {
            NotFinished::Rejected { error, .. } | NotFinished::Failed(error) => *error,
        }
    }

    /// 受け取らなかった実行を、実行権と文脈の組のまま取り戻す。`Kernel` へ返し済みなら `None`。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 実行権を `Kernel` へ返し済み (`Failed`) なら `None`
    /// - 後: 受け取らなかった実行 (実行権と文脈の組) @test(two_started_runs_finish_with_their_own_contexts)
    #[must_use]
    pub fn into_run(self) -> Option<StartedRun<C>> {
        match self {
            NotFinished::Rejected { run, .. } => Some(run),
            NotFinished::Failed(_) => None,
        }
    }
}

/// 一回の実行 ([`run_permit`]) が成功しなかった理由。始める所と終える所のどちらで
/// 止まったかを分け、それぞれの取り戻し方を使う。
#[must_use = "拒否された実行権や実行は、中の値から取り戻す"]
#[derive(Debug)]
pub enum NotRun<C> {
    /// 始められなかった。
    NotStarted(NotStarted),
    /// 終えられなかった。
    NotFinished(NotFinished<C>),
}

impl<C> NotRun<C> {
    /// 理由。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 始める所か終える所の理由 @test(run_permit_runs_a_named_thread_and_names_where_it_stopped)
    #[must_use]
    pub const fn error(&self) -> Error {
        match self {
            NotRun::NotStarted(refused) => refused.error(),
            NotRun::NotFinished(refused) => refused.error(),
        }
    }
}

/// worker の一回ぶん: 実行権を借り、文脈を載せ、実行し、文脈を降ろし、実行権を返す。
/// 貸せるスレッドが無ければ `None`。
///
/// 失敗は理由 ([`Error`]) だけで、実行権も文脈も中に持たない。借りる前に分かる拒否 (`contexts` が
/// 別の実行インスタンスの置き場) は借りる前に返し、借りた後の失敗では実行権を必ず `kernel` へ返して
/// いる。だから呼び出した側が失敗から取り戻すものは無い (レビュー d39ef85 §1.2)。
///
/// # 契約
/// - 前: なし
/// - 拒む: `contexts` が別の実行インスタンスの置き場なら、借りる前に `Foreign` で何も変えない。`grant` が拒めばその理由で何も変えない。文脈が無いか実行器が状況と合わない理由を返せば、実行権を返してスレッドをサービス中にし (終了の要求が保留されていれば終了させて文脈を取り除き)、その失敗を返す @test(a_run_that_cannot_proceed_still_returns_its_permit) @test(run_once_refuses_foreign_contexts_before_it_borrows)
/// - 後: 貸せるスレッドが無ければ `None`。あれば文脈を載せて一度実行し、文脈を戻し、止まった理由で実行権を返して結果を返す。終了したスレッドの文脈は取り除く @test(a_context_follows_its_thread_across_workers)
/// - 変える: kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, executor, contexts.slots, contexts.held, contexts.issued
/// - 失敗: 変えうる kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, executor, contexts.slots, contexts.held — 借りた後の失敗では実行権を返してスレッドをサービス中にしている。`Foreign` と `grant` の拒否では何も変えない @test(a_run_that_cannot_proceed_still_returns_its_permit) @test(run_once_refuses_foreign_contexts_before_it_borrows)
pub fn run_once<E: Executor>(
    kernel: &mut Kernel,
    worker: WorkerId,
    executor: &mut E,
    contexts: &mut Contexts<E::Context>,
) -> Result<Option<Ran>, Error> {
    if contexts.instance != kernel.instance() {
        return Err(Error::Foreign);
    }
    let Some(permit) = kernel.grant(worker)? else {
        return Ok(None);
    };
    let mut run = load_lent(kernel, permit, contexts)?;
    let (permit, context) = run.parts();
    let stopped = executor.run(permit, context);
    save_lent(kernel, run, stopped, contexts).map(Some)
}

/// 借りた実行権で一回実行する。スレッドを名指しして借りた実行権 ([`Kernel::grant_thread`]) にも使う。
///
/// `kernel` が貸している実行権でないか、`contexts` が別の実行インスタンスの置き場なら (後者は
/// [`Error::Foreign`])、実行器を動かさずに、実行権をそのまま返す ([`NotStarted::Rejected`])。それ以外の失敗を返すときは、実行権を必ず `kernel` へ返している: 文脈が
/// 無い、または実行器が状況と合わない理由を返したときは、スレッドをサービス中にして ([`Stop::Trap`])、
/// その失敗を返す (終了の要求が保留されていれば、スレッドは終了し、その文脈を取り除く)。スレッドが終了したら文脈を取り除く。
///
/// # 契約
/// - 前: なし
/// - 拒む: `kernel` が貸していない実行権か、`contexts` が別の実行インスタンスの置き場なら (後者は `Foreign`)、何も変えず `NotStarted(Rejected)` で実行権を返す。文脈が無いか、実行器が状況と合わない理由を返せば、実行権を返してスレッドをサービス中にし (終了の要求が保留されていれば終了させて文脈を取り除き)、その失敗を返す @test(a_run_that_cannot_proceed_still_returns_its_permit) @test(a_permit_of_another_kernel_never_runs_and_comes_back_whole)
/// - 後: 文脈を載せて一度実行し、文脈を戻し、止まった理由で実行権を返して結果を返す。終了したスレッドの文脈は取り除く @test(run_permit_runs_a_named_thread_and_names_where_it_stopped)
/// - 変える: kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, executor, contexts.slots, contexts.held, contexts.issued
/// - 失敗: 変えうる kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, executor, contexts.slots, contexts.held — `Rejected` の他の失敗では実行権を返し、スレッドをサービス中にしている @test(a_run_that_cannot_proceed_still_returns_its_permit)
pub fn run_permit<E: Executor>(
    kernel: &mut Kernel,
    permit: RunPermit,
    executor: &mut E,
    contexts: &mut Contexts<E::Context>,
) -> Result<Ran, NotRun<E::Context>> {
    let mut run = start_run(kernel, permit, contexts).map_err(NotRun::NotStarted)?;
    let (permit, context) = run.parts();
    let stopped = executor.run(permit, context);
    finish_run(kernel, run, stopped, contexts).map_err(NotRun::NotFinished)
}

/// 実行の前半: 実行権が `kernel` の貸しているものであることを確かめ、合う文脈を置き場から取り出す。
///
/// [`run_permit`] を二つに分けたもの。ゲストを実行している間は `Kernel` を借りないので、
/// 複数の worker が一つの `Kernel` を順番に使いながら、ゲストは並行に実行できる。
/// 文脈が無ければ、実行権を返してから ([`Stop::Trap`]) その失敗を返す。
///
/// # 契約
/// - 前: なし
/// - 拒む: `kernel` が貸していない実行権か、`contexts` が別の実行インスタンスの置き場なら `Rejected` (後者は `Foreign`) で、何も変えず文脈にも触れない。文脈を取り出せなければ実行権を返してスレッドをサービス中にし (終了の要求が保留されていれば終了させ)、`Failed` @test(a_permit_of_another_kernel_never_runs_and_comes_back_whole) @test(a_run_that_cannot_proceed_still_returns_its_permit) @test(contexts_of_a_restored_kernel_refuse_the_runs_of_the_original)
/// - 後: 実行権と、その実行のために取り出した文脈の組 @test(two_started_runs_finish_with_their_own_contexts)
/// - 変える: kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, contexts.slots, contexts.held, contexts.issued
/// - 失敗: 変えうる kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, contexts.slots, contexts.held — 文脈が無いときは実行権を返してスレッドをサービス中にしている (終了の要求が保留されていれば終了している)。`Rejected` では何も変えない @test(a_run_that_cannot_proceed_still_returns_its_permit)
pub fn start_run<C>(kernel: &mut Kernel, permit: RunPermit, contexts: &mut Contexts<C>) -> Result<StartedRun<C>, NotStarted> {
    if let Err(error) = kernel.lent(&permit) {
        return Err(NotStarted::Rejected { permit, error });
    }
    if contexts.instance != permit.instance() {
        return Err(NotStarted::Rejected { permit, error: Error::Foreign });
    }
    load_lent(kernel, permit, contexts).map_err(NotStarted::Failed)
}

/// [`start_run`] と [`run_once`] の共通の後半: 所属を確かめ終えた実行権で、合う文脈を取り出す。
/// 文脈が無ければ、実行権を返してから ([`Stop::Trap`]) その失敗を返す。
///
/// # 契約
/// - 前: `permit` は `kernel` が貸している実行権で、`contexts` はその実行インスタンスの置き場 @caller
/// - 拒む: 文脈を取り出せなければ実行権を返してスレッドをサービス中にし (終了の要求が保留されていれば終了させ)、その失敗を返す @test(a_run_that_cannot_proceed_still_returns_its_permit)
/// - 後: 実行権と、その実行のために取り出した文脈の組 @test(two_started_runs_finish_with_their_own_contexts)
/// - 変える: kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, contexts.slots, contexts.held, contexts.issued
/// - 失敗: 変えうる kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, contexts.slots, contexts.held — 実行権を返してスレッドをサービス中にしている (終了の要求が保留されていれば終了している) @test(a_run_that_cannot_proceed_still_returns_its_permit)
fn load_lent<C>(kernel: &mut Kernel, permit: RunPermit, contexts: &mut Contexts<C>) -> Result<StartedRun<C>, Error> {
    match contexts.load(&permit) {
        Ok(loaded) => Ok(StartedRun { permit, loaded }),
        Err(error) => Err(hand_back(kernel, contexts, permit, Budget::new(0), error)),
    }
}

/// 実行の後半: 文脈を置き場へ戻し、止まった理由を添えて実行権を返す。
///
/// `kernel` が貸している実行権でなければ、何も変えずに、始めた実行をそのまま返す
/// ([`NotFinished::Rejected`])。それ以外の失敗を返すときの実行権の行き先は [`run_permit`] と同じ。
///
/// # 契約
/// - 前: なし
/// - 拒む: `kernel` が貸していない実行権か、`contexts` が別の実行インスタンスの置き場なら `Rejected` (後者は `Foreign`) で、何も変えず実行をそのまま返す。文脈を戻せないか理由が実行と合わなければ、実行権を返してスレッドをサービス中にし (終了の要求が保留されていれば終了させて文脈を取り除き)、`Failed` @test(two_started_runs_finish_with_their_own_contexts) @test(a_run_that_cannot_proceed_still_returns_its_permit) @test(contexts_of_a_restored_kernel_refuse_the_runs_of_the_original)
/// - 後: 文脈を戻し、止まった理由で実行権を返し、終了したスレッドの文脈を取り除いて結果を返す @test(a_context_follows_its_thread_across_workers)
/// - 変える: kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, contexts.slots, contexts.held
/// - 失敗: 変えうる kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, contexts.slots, contexts.held — `Rejected` の他の失敗では実行権を返し、スレッドをサービス中にしている @test(a_run_that_cannot_proceed_still_returns_its_permit)
pub fn finish_run<C>(kernel: &mut Kernel, run: StartedRun<C>, stopped: Stopped, contexts: &mut Contexts<C>) -> Result<Ran, NotFinished<C>> {
    if let Err(error) = kernel.lent(&run.permit) {
        return Err(NotFinished::Rejected { run, error });
    }
    if contexts.instance != run.permit.instance() {
        return Err(NotFinished::Rejected { run, error: Error::Foreign });
    }
    save_lent(kernel, run, stopped, contexts).map_err(NotFinished::Failed)
}

/// [`finish_run`] と [`run_once`] の共通の後半: 所属を確かめ終えた実行の文脈を置き場へ戻し、止まった
/// 理由を添えて実行権を返す。失敗を返すときは、実行権を必ず返している。
///
/// # 契約
/// - 前: `run` の実行権は `kernel` が貸しているもので、`contexts` はその実行インスタンスの置き場 @caller
/// - 拒む: 文脈を戻せないか理由が実行と合わなければ、実行権を返してスレッドをサービス中にし (終了の要求が保留されていれば終了させて文脈を取り除き)、その失敗を返す @test(a_run_that_cannot_proceed_still_returns_its_permit) @test(a_bad_stop_with_a_pending_exit_ends_the_thread_and_drops_its_context)
/// - 後: 文脈を戻し、止まった理由で実行権を返し、終了したスレッドの文脈を取り除いて結果を返す @test(a_context_follows_its_thread_across_workers)
/// - 変える: kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, contexts.slots, contexts.held
/// - 失敗: 変えうる kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, contexts.slots, contexts.held — 実行権を返し、スレッドをサービス中にしている @test(a_run_that_cannot_proceed_still_returns_its_permit)
fn save_lent<C>(kernel: &mut Kernel, run: StartedRun<C>, stopped: Stopped, contexts: &mut Contexts<C>) -> Result<Ran, Error> {
    let StartedRun { permit, loaded } = run;
    let thread = permit.thread();
    if let Err(error) = contexts.save(loaded) {
        return Err(hand_back(kernel, contexts, permit, stopped.consumed, error));
    }
    let fate = match kernel.relinquish(permit, stopped.stop, stopped.consumed) {
        Ok(fate) => fate,
        Err(NotRelinquished::Rejected(permit, error)) => return Err(hand_back(kernel, contexts, permit, stopped.consumed, error)),
        Err(NotRelinquished::Failed(error)) => return Err(error),
    };
    match fate {
        ThreadFate::Exited(_) => {
            contexts.remove(thread)?;
        }
        ThreadFate::Ready | ThreadFate::Servicing => {}
    }
    Ok(Ran { thread, stopped, fate })
}

/// 続きを実行できなくなった実行権を `Stop::Trap` で返し、元の失敗 `why` を返す。
///
/// スレッドは普通サービス中になる。終了の要求が保留されていれば ([`Kernel::terminate_thread`] などで
/// 実行中に頼まれていれば)、`Trap` で返したスレッドは終了する。そのときは、正しく終えた実行
/// ([`finish_run`]) と同じく、そのスレッドの文脈を取り除く (残っていなければ何もしない)。
///
/// 呼ぶのは `Kernel::lent` が認めた実行権についてだけである。その実行権を `Stop::Trap` で返すのを
/// 拒否するのは、貸し出しの記録が壊れているときだけなので、それは内部の障害として報告する。
///
/// # 契約
/// - 前: `permit` は `Kernel::lent` が認めた実行権 @caller
/// - 後: 実行権を `Trap` で返してスレッドをサービス中にし、`why` を返す。終了の要求が保留されていればスレッドは終了し、その文脈を取り除く。返せなければ内部の障害を返す @test(a_run_that_cannot_proceed_still_returns_its_permit) @test(a_bad_stop_with_a_pending_exit_ends_the_thread_and_drops_its_context)
/// - 変える: kernel.threads, kernel.running, kernel.ready, kernel.seq, kernel.processes, kernel.objects, kernel.due, kernel.effects, kernel.ios, kernel.channels, kernel.channel_bytes, kernel.backings, kernel.backing_bytes, kernel.timers, contexts.slots, contexts.held
fn hand_back<C>(kernel: &mut Kernel, contexts: &mut Contexts<C>, permit: RunPermit, consumed: Budget, why: Error) -> Error {
    let thread = permit.thread();
    match kernel.relinquish(permit, Stop::Trap, consumed) {
        Ok(ThreadFate::Exited(_)) => match contexts.remove(thread) {
            Ok(_) | Err(Error::Refused(Refusal::NoContext)) => why,
            Err(error) => error,
        },
        Ok(ThreadFate::Servicing | ThreadFate::Ready) => why,
        Err(NotRelinquished::Rejected(..)) => Error::Broken(Invariant::RunOnePermit),
        Err(NotRelinquished::Failed(error)) => error,
    }
}
