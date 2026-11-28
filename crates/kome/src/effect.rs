//! 外部処理の要求 ([`Effect`]) と、外部から返る結果 ([`Completion`])。
//!
//! kome の状態遷移は外部を読まない。必要な外部処理は `Effect` としてキューへ出し、
//! ホスト実装と実行統括が処理して、結果を `Completion` として戻す。
//!
//! 受理した操作が将来必要とする `Effect` の席は、受理する時点で予約する (`promise`)。
//! 予約できなければ受理前に `Exhausted(Effects)` を返す。予約済みの `Effect` を出す
//! 操作 (`emit`) は確保せず、失敗しない (台帳 FX-1)。

use crate::error::{Error, Invariant, Resource};
use crate::id::{BackingId, IoId, ObjectId, ProcessId, ThreadId};
use crate::io::IoOutcome;
use crate::kernel::InstanceId;
use crate::process::ExitCode;
use crate::sched::{RunGen, WorkerId};
use crate::store::{Queue, TryClone, plain_try_clone};
use crate::wait::WaitOutcome;

/// kome が外へ求める処理、および外が知るべき確定事項。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// 実行中の worker を、状態を回収できる地点で止めて実行権を返させる。
    Interrupt {
        /// 実行権を持つ worker。
        worker: WorkerId,
        /// 実行中のスレッド。
        thread: ThreadId,
        /// 対象の実行。これより新しい実行に対しては無視する。
        run: RunGen,
    },
    /// 待機の結果が確定した。スレッドは「サービス中」に戻っている。
    WaitDone {
        /// 待機していたスレッド。
        thread: ThreadId,
        /// 確定した結果。
        outcome: WaitOutcome,
    },
    /// スレッドが終了した。ID はもう何も指さない。
    ThreadExited {
        /// 終了したスレッド。
        thread: ThreadId,
        /// 所属していたプロセス。
        process: ProcessId,
        /// 終了コード。
        code: ExitCode,
    },
    /// プロセスの全スレッドが終了し、参照とアドレス空間を手放した。
    ProcessExited {
        /// 終了したプロセス。
        process: ProcessId,
        /// 終了コード。
        code: ExitCode,
    },
    /// プロセスの未完了 I/O もすべて終端した。ID はもう何も指さない。
    ProcessReclaimed {
        /// 回収したプロセス。
        process: ProcessId,
    },
    /// 待機可能な資源を、参照も使用も無くなったので破棄した。
    ObjectReclaimed {
        /// 破棄した資源。
        object: ObjectId,
    },
    /// 実体を、参照もマッピングも旧世代の実行も無くなったので解放してよい。
    BackingReclaimed {
        /// 解放してよい実体。
        backing: BackingId,
    },
    /// I/O を開始する。内容は実行統括が `io` に対応づけて持つ。
    IoSubmit {
        /// 開始する要求。
        io: IoId,
    },
    /// I/O の取消を要求する。取消の完了ではない。終端結果は `Completion` で確定する。
    IoCancel {
        /// 取消を要求する要求。
        io: IoId,
    },
}

/// 外部処理の結果。どの実行インスタンスの要求への応答かを必ず持つ。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    instance: InstanceId,
    kind: CompletionKind,
}

impl Completion {
    /// `instance` の `Kernel` が出した要求への応答を作る。
    ///
    /// # 契約
    /// - 前: `instance` は応答する要求を出した `Kernel` の実行インスタンス @caller
    /// - 後: `instance` と `kind` がそれぞれの値を返す応答 @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn new(instance: InstanceId, kind: CompletionKind) -> Completion {
        Completion { instance, kind }
    }

    /// 応答先の実行インスタンス。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 応答先の実行インスタンス @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn instance(&self) -> InstanceId {
        self.instance
    }

    /// 応答の内容。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 応答の内容 @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn kind(&self) -> CompletionKind {
        self.kind
    }
}

/// 外部処理の結果の内容。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionKind {
    /// I/O がホスト側で終端した。
    Io {
        /// 終端した要求。
        io: IoId,
        /// ホストが報告する結果。
        outcome: IoOutcome,
    },
}

plain_try_clone!(Effect);

impl TryClone for Effects {
    fn try_clone(&self) -> Result<Effects, Error> {
        let Effects { queue, seats } = self;
        Ok(Effects { queue: queue.try_clone()?, seats: *seats })
    }
}

/// 席の勘定。キューの中身を持たず、整数だけで数える。
///
/// キューに入っている数は呼び出し側が渡す。確保を伴わないので、Kani は上限・予約数・キューの数の
/// 全ての値について、予約が上限を超えないことを確かめられる (証明 `seats_never_promise_beyond_the_limit`)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(flux, flux::refined_by(promised: int, limit: int))]
#[cfg_attr(flux, flux::invariant(promised <= limit))]
pub(crate) struct Seats {
    /// まだ出していないが、出すことを約束した `Effect` の数。
    #[cfg_attr(flux, flux::field(u32[promised]))]
    promised: u32,
    #[cfg_attr(flux, flux::field({u32[limit] | promised <= limit}))]
    limit: u32,
}

/// `u32` を `u64` に広げる。値は変わらない。
///
/// Flux は `u64::from` の結果を知らないので、ここだけは確かめずに信じる (`docs/flux.md`)。
///
/// # 契約
/// - 前: なし
/// - 後: 同じ値の `u64` @flux
#[cfg_attr(flux, flux::trusted)]
#[cfg_attr(flux, flux::spec(fn(value: u32) -> u64[value]))]
fn wide(value: u32) -> u64 {
    u64::from(value)
}

impl Seats {
    /// # 契約
    /// - 前: なし
    /// - 後: 予約が 0 で上限が `limit` の勘定 @flux
    #[cfg_attr(flux, flux::spec(fn(limit: u32) -> Seats[0, limit]))]
    pub(crate) const fn new(limit: u32) -> Seats {
        Seats { promised: 0, limit }
    }

    /// キューに `queued` 個あるときに使っている席の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `queued + promised` (`u64` を超えるなら `u64::MAX`) @flux
    #[cfg_attr(flux, flux::spec(fn(&Seats[@seats], queued: u64) -> u64{used: (queued + seats.promised <= u64::MAX => used == queued + seats.promised) && (queued + seats.promised > u64::MAX => used == u64::MAX)}))]
    fn used(&self, queued: u64) -> u64 {
        queued.saturating_add(wide(self.promised))
    }

    /// キューに `queued` 個あるとき、あと `count` 個を予約できるか。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `queued + promised + count` が上限を超えれば `Exhausted(Effects)`
    /// - 後: あと `count` 個を予約できる @flux @kani(seats_never_promise_beyond_the_limit)
    #[cfg_attr(flux, flux::spec(fn(&Seats[@seats], queued: u64, count: u32) -> Result<(), Error>[queued + seats.promised + count <= seats.limit]))]
    pub(crate) fn room_for(&self, queued: u64, count: u32) -> Result<(), Error> {
        if self.used(queued).saturating_add(wide(count)) > wide(self.limit) {
            return Err(Error::Exhausted(Resource::Effects));
        }
        Ok(())
    }

    /// `count` 個の席を予約する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `room_for` と同じ条件で `Exhausted(Effects)`。予約数が `u32` を超えれば `Broken(EffectsKept)`
    /// - 後: 予約が `count` 増える。上限は超えない @flux @kani(seats_never_promise_beyond_the_limit)
    /// - 変える: self.promised
    /// - 失敗: 何も変えない @flux
    #[cfg_attr(flux, flux::spec(fn(self: &strg Seats[@seats], queued: u64, count: u32) -> Result<(), Error>[queued + seats.promised + count <= seats.limit] ensures self: Seats[if queued + seats.promised + count <= seats.limit { seats.promised + count } else { seats.promised }, seats.limit]))]
    pub(crate) fn promise(&mut self, queued: u64, count: u32) -> Result<(), Error> {
        self.room_for(queued, count)?;
        self.promised = self.promised.checked_add(count).ok_or(Error::Broken(Invariant::EffectsKept))?;
        Ok(())
    }

    /// 使わなかった予約を返す。予約した `Effect` を出すときも、その一席をここで返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `count` が予約数より多ければ `Broken(EffectsKept)`
    /// - 後: 予約が `count` 減る @flux @kani(seats_return_only_what_was_promised)
    /// - 変える: self.promised
    /// - 失敗: 何も変えない @flux
    #[cfg_attr(flux, flux::spec(fn(self: &strg Seats[@seats], count: u32) -> Result<(), Error>[count <= seats.promised] ensures self: Seats[if count <= seats.promised { seats.promised - count } else { seats.promised }, seats.limit]))]
    pub(crate) fn forgo(&mut self, count: u32) -> Result<(), Error> {
        self.promised = self.promised.checked_sub(count).ok_or(Error::Broken(Invariant::EffectsKept))?;
        Ok(())
    }

    /// Flux が誤りを見つけることを確かめるための、わざと誤った定義。`scripts/ci/flux.sh` だけが有効にする。
    #[cfg(flux_broken)]
    #[cfg_attr(flux, flux::spec(fn(&Seats[@seats], count: u32) -> Result<(), Error>[true]))]
    fn flux_broken_room(&self, count: u32) -> Result<(), Error> {
        self.room_for(0, count)
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 予約数 @flux
    #[cfg_attr(flux, flux::spec(fn(&Seats[@seats]) -> u32[seats.promised]))]
    pub(crate) const fn promised(&self) -> u32 {
        self.promised
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 上限 @flux
    #[cfg_attr(flux, flux::spec(fn(&Seats[@seats]) -> u32[seats.limit]))]
    pub(crate) const fn limit(&self) -> u32 {
        self.limit
    }

    /// # 契約
    /// - 前: なし
    /// - 後: `queued + promised <= limit` のときちょうど真 @flux
    #[cfg_attr(flux, flux::spec(fn(&Seats[@seats], queued: u64) -> bool[queued + seats.promised <= seats.limit]))]
    pub(crate) fn within_limit(&self, queued: u64) -> bool {
        self.used(queued) <= wide(self.limit)
    }
}

/// `Effect` のキューと予約。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Effects {
    queue: Queue<Effect>,
    seats: Seats,
}

impl Effects {
    /// 上限ぶんの容量を先に確保して作る。以後の `emit` は確保しない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 上限ぶんのキューを確保できなければ `Exhausted(HostMemory)`
    /// - 後: 空で予約も無く、上限ぶんの容量を確保したキュー。以後の `emit` は確保しない
    pub(crate) fn new(limit: u32) -> Result<Effects, Error> {
        let mut queue = Queue::new();
        let total = usize::try_from(limit).map_err(|_| Error::Exhausted(Resource::HostMemory))?;
        queue.reserve_total(total)?;
        Ok(Effects { queue, seats: Seats::new(limit) })
    }

    /// # 契約
    /// - 前: なし
    /// - 後: キューの中の数 (`u64` に収まらなければ `u64::MAX`)
    fn in_queue(&self) -> u64 {
        u64::try_from(self.queue.len()).unwrap_or(u64::MAX)
    }

    /// `count` 個の席を予約する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: キューの数と予約と `count` の和が上限を超えれば `Exhausted(Effects)`
    /// - 後: 予約が `count` 増える @kani(effects_emit_exactly_what_was_promised)
    /// - 変える: self.seats
    /// - 失敗: 何も変えない
    /// - 不変: 予約とキューの数の和は上限以下 @inv(FX-1)
    pub(crate) fn promise(&mut self, count: u32) -> Result<(), Error> {
        let queued = self.in_queue();
        self.seats.promise(queued, count)
    }

    /// 使わなかった予約を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `count` が予約数より多ければ `Broken(EffectsKept)`
    /// - 後: 予約が `count` 減る
    /// - 変える: self.seats
    /// - 失敗: 何も変えない
    pub(crate) fn forgo(&mut self, count: u32) -> Result<(), Error> {
        self.seats.forgo(count)
    }

    /// 予約済みの `Effect` を出す。
    ///
    /// # 契約
    /// - 前: `effect` の席を前もって `promise` で予約してある
    /// - 拒む: 予約が無ければ `Broken(EffectsKept)`。容量が予約と食い違えば `Broken(EffectsKept)`
    /// - 後: `effect` がキューの末尾に入り、予約が一つ減る。確保しない @kani(effects_emit_exactly_what_was_promised)
    /// - 変える: self.seats, self.queue
    /// - 失敗: 変えうる self.seats — 容量が予約と食い違う `Broken` のときだけ、予約を一つ失う
    /// - 不変: 受理済みの操作の `Effect` を失わない @inv(FX-1)
    pub(crate) fn emit(&mut self, effect: Effect) -> Result<(), Error> {
        self.seats.forgo(1)?;
        self.queue.push_back_within(effect).map_err(|_| Error::Broken(Invariant::EffectsKept))
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: `at` 番目が無ければ `None`
    /// - 後: 取り出していない `at` 番目の `Effect`
    pub(crate) fn peek(&self, at: usize) -> Option<Effect> {
        self.queue.get(at).copied()
    }

    /// # 契約
    /// - 前: なし
    /// - 拒む: キューが空なら `None`
    /// - 後: 最も古い `Effect` を取り除いて返す
    /// - 変える: self.queue
    pub(crate) fn poll(&mut self) -> Option<Effect> {
        self.queue.pop_front()
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 予約数
    pub(crate) fn promised(&self) -> u32 {
        self.seats.promised()
    }

    /// # 契約
    /// - 前: なし
    /// - 後: キューの中の数
    pub(crate) fn queued(&self) -> usize {
        self.queue.len()
    }

    /// # 契約
    /// - 前: なし
    /// - 後: キューの数と予約の和が上限以下のときちょうど真
    pub(crate) fn within_limit(&self) -> bool {
        self.seats.within_limit(self.in_queue())
    }

    /// 上限ぶんの `Effect` を確保なしで出せる容量があるか。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: キューの容量が上限以上のときちょうど真 @test(audit_names_every_violation_it_can_report)
    pub(crate) fn reserved(&self) -> bool {
        usize::try_from(self.seats.limit()).is_ok_and(|limit| self.queue.capacity() >= limit)
    }

    /// キューの余った容量を捨てる。検査が違反を検出できることを確かめる試験のための入口。
    #[cfg(test)]
    pub(crate) fn corrupt_capacity(&mut self) {
        self.queue.corrupt_capacity();
    }

    /// 上限を書き換える。検査が違反を検出できることを確かめる試験のための入口。
    #[cfg(test)]
    pub(crate) fn corrupt_limit(&mut self, limit: u32) {
        self.seats.limit = limit;
    }

    /// 予約数を書き換える。検査が違反を検出できることを確かめる試験のための入口。
    #[cfg(test)]
    pub(crate) fn corrupt_promised(&mut self, promised: u32) {
        self.seats.promised = promised;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::{Arena, kind};

    fn io() -> IoId {
        Arena::<kind::Io, ()>::new(crate::InstanceId::new(1), 1).insert(()).unwrap()
    }

    #[test]
    fn promise_is_refused_before_acceptance_when_full() {
        let mut effects = Effects::new(2).unwrap();
        effects.promise(2).unwrap();
        assert_eq!(effects.promise(1), Err(Error::Exhausted(Resource::Effects)));
        effects.emit(Effect::IoSubmit { io: io() }).unwrap();
        // 出した Effect はホストが取り出すまで席を使い続ける。
        assert_eq!(effects.promise(1), Err(Error::Exhausted(Resource::Effects)));
        assert!(effects.poll().is_some());
        effects.promise(1).unwrap();
    }

    #[test]
    fn promised_effect_is_never_lost() {
        let mut effects = Effects::new(3).unwrap();
        effects.promise(3).unwrap();
        for _ in 0..3 {
            effects.emit(Effect::IoCancel { io: io() }).unwrap();
        }
        assert_eq!(effects.queued(), 3);
        assert_eq!(effects.promised(), 0);
    }

    #[test]
    fn emitting_without_a_promise_is_a_broken_invariant() {
        let mut effects = Effects::new(1).unwrap();
        assert_eq!(effects.emit(Effect::IoSubmit { io: io() }), Err(Error::Broken(Invariant::EffectsKept)));
        assert_eq!(effects.queued(), 0);
    }
}
