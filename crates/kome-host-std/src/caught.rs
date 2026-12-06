//! 錠の中身と、期限の処理に追いついた状態。
//!
//! kome は一度の `advance` の仕事に目安を持ち、目安に達したら今の時刻までの期限の一部だけを処理して返る
//! (`more` が真)。ホストはそこで錠を譲る ([`Host::hand_over`]) ので、譲った間の状態は、今の時刻までの期限が
//! 一部だけ処理された途中の状態である。その状態で外の出来事 (シグナル、I/O の完了、Personality のサービス)
//! を入れると、既に過ぎた待機の期限より先に通知が入り、結果が目安の大きさで変わる (sake のレビュー ada52fb7
//! §1 P1 と同じ形の競合)。
//!
//! そこで錠の中身 ([`Behind`]) の状態は、このモジュールの外からは書き換えられない。書き換えられる参照は、
//! 区切った期限を残さずに処理し終えた錠 ([`Caught`]) だけが渡し、[`Caught`] を作るのはこのモジュールの
//! [`Host::catch_up`] だけである。呼び出し側の `act`・`done` と Personality の呼び口 (`State::live`) は
//! `&mut State` を要るので、途中の状態で呼ぶ書き方は型の上で無い。時刻を進める権利 ([`Timekeeper`]) も
//! [`Behind`] だけが持ち、`State` を借りた者 (呼び出し側の `act`、Personality) は時刻を進められない。
//!
//! 追いつく前の錠 ([`Behind`]) で行えるのは、時刻と関係の無いホストの内側の操作だけである: 段階を閉じる・
//! 失敗に確定する、眠っている・待っている数を数える、起こす理由を読む、戻ってきた実行の実行権を返す
//! (止まった理由は kome が確かめ、Personality は呼ばない)。

use std::ops::{Deref, DerefMut};

use kome::{Effect, Error, Instant, Ran, Refusal, StartedRun, Stopped, Timekeeper, finish_run};

use crate::sync::MutexGuard;
use crate::{Host, HostFault, Personality, Phase, State};

/// 錠の中身。状態と、その時刻を進める権利を持つ。
#[derive(Debug)]
pub(crate) struct Behind<C, P> {
    state: State<C, P>,
    keeper: Timekeeper,
}

/// 錠を取った状態 (まだ追いついていないかもしれない)。
pub(crate) type Guard<'a, C, P> = MutexGuard<'a, Behind<C, P>>;

/// 区切った期限を残さずに処理し終えた錠。状態を書き換える参照はここからしか得られない。
///
/// 作るのは [`Host::catch_up`] だけである。錠を放すか眠るとき ([`Caught::release`]) は、追いついた印を
/// 手放して錠に戻す (錠を放した間に他の者が状態と時計を変えうる)。
pub(crate) struct Caught<'a, C, P> {
    guard: Guard<'a, C, P>,
}

/// [`Host::catch_up`] の結果。
pub(crate) enum Turned<'a, C, P> {
    /// 追いついた。期限が来たか、頼まれた仕事があったか、閉じたとき真。
    Caught(Caught<'a, C, P>, bool),
    /// settle が失敗し、段階は同じ錠の中で `Failed` に確定している。返すのは追いついていない錠。
    Failed(Guard<'a, C, P>, HostFault),
}

/// [`Host::fire_due`] の結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fired {
    /// 期限が来たか。
    fired: bool,
    /// 今の時刻までの期限がまだ残っているか (kome の advance が区切って返った)。
    more: bool,
}

/// [`Host::settle`] の結果。
#[must_use = "more が真なら期限が残っている。錠を取り直して settle をもう一度呼ぶ"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Settled {
    /// 期限が来たか、頼まれた仕事があったか、閉じたか。
    pub(crate) changed: bool,
    /// 今の時刻までの期限がまだ残っているか。
    pub(crate) more: bool,
}

impl<C, P: Personality<C>> Behind<C, P> {
    /// 状態と、その時刻を進める権利を錠の中身にする。
    ///
    /// # 契約
    /// - 前: `keeper` は `state.kernel` と一緒に渡された権利 @caller
    /// - 後: 状態と権利を持つ錠の中身 @test(workers_run_every_thread_to_its_end) @kani(a_lock_state_wakes_sleepers_only_for_a_reason)
    pub(crate) const fn new(state: State<C, P>, keeper: Timekeeper) -> Behind<C, P> {
        Behind { state, keeper }
    }

    /// ホストの段階。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 今の段階 @test(a_failed_personality_is_never_called_again) @kani(a_lock_state_wakes_sleepers_only_for_a_reason)
    pub(crate) const fn phase(&self) -> Phase {
        self.state.stage.phase()
    }

    /// 最も近い期限 (起こす理由を決めるために読む)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: なし
    /// - 後: kome の最も近い期限 @test(an_idle_worker_wakes_for_the_next_deadline) @kani(a_lock_state_wakes_sleepers_only_for_a_reason)
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.state.kernel.next_deadline()
    }

    /// 待っている者がいるか、眠っている worker を起こす理由があるか。
    ///
    /// # 契約
    /// - 前: `before` は状態を変える前の最も近い期限 @caller
    /// - 後: (待っている者がいる、眠っている worker がいて、閉じたか貸せるスレッドがあるか期限が変わった) @test(one_worker_and_the_waiter_never_miss_each_other) @test(an_idle_worker_is_woken_for_new_work) @kani(a_lock_state_wakes_sleepers_only_for_a_reason)
    pub(crate) fn wake_reasons(&self, before: Option<Instant>) -> (bool, bool) {
        let state = &self.state;
        let reason = state.stage.phase() != Phase::Open || state.kernel.ready_count() != 0 || state.kernel.next_deadline() != before;
        (state.watchers != 0, state.idle != 0 && reason)
    }

    /// 終わるよう求める。開いていれば `Closing` にする。`Closing` と `Failed` は変えない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 段階が `Open` なら `Closing`、他はそのまま @test(workers_run_every_thread_to_its_end) @test(a_failed_host_keeps_its_first_failure) @kani(a_lock_state_wakes_sleepers_only_for_a_reason)
    /// - 変える: self.state
    pub(crate) fn close(&mut self) {
        self.state.close();
    }

    /// 失敗を確定する。最初の失敗だけを残し、渡された失敗をそのまま返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 段階が `Failed` でなければ `Failed(fault)`、`Failed` なら最初の失敗のまま。`fault` を返す @test(kome-host-std::host a_panicking_executor_fails_the_host_and_gives_the_run_back) @kani(a_lock_state_wakes_sleepers_only_for_a_reason)
    /// - 変える: self.state
    pub(crate) fn fail(&mut self, fault: HostFault) -> HostFault {
        self.state.fail(fault)
    }

    /// 眠る worker を数える (`true`) か、起きた worker の数を戻す (`false`)。
    ///
    /// # 契約
    /// - 前: 錠の中で、眠る直前と起きた直後に一度ずつ呼ぶ @caller
    /// - 後: 眠っている worker の数が一つ増えるか減る @test(an_idle_worker_is_woken_for_new_work) @kani(a_lock_state_wakes_sleepers_only_for_a_reason)
    /// - 変える: self.state
    pub(crate) fn idle(&mut self, asleep: bool) {
        let idle = &mut self.state.idle;
        *idle = if asleep { idle.saturating_add(1) } else { idle.saturating_sub(1) };
    }

    /// 待つ者を数える (`true`) か、起きた者の数を戻す (`false`)。
    ///
    /// # 契約
    /// - 前: 錠の中で、待つ直前と起きた直後に一度ずつ呼ぶ @caller
    /// - 後: 待っている者の数が一つ増えるか減る @test(one_worker_and_the_waiter_never_miss_each_other) @kani(a_lock_state_wakes_sleepers_only_for_a_reason)
    /// - 変える: self.state
    pub(crate) fn watch(&mut self, waiting: bool) {
        let watchers = &mut self.state.watchers;
        *watchers = if waiting { watchers.saturating_add(1) } else { watchers.saturating_sub(1) };
    }

    /// 戻ってきた実行の文脈を置き場へ戻し、実行権を返す。Personality は呼ばない (呼ぶのは追いついた後)。
    /// 失敗は同じ錠の中で `Failed` に確定する。
    ///
    /// 実行権は追いつく前に返す: 返さずに追いつこうとして settle が失敗すると、実行権と文脈が失われる
    /// (`Failed` の後も、戻ってきた実行は返す。モジュールの説明)。止まった理由は kome が確かめる。
    ///
    /// # 契約
    /// - 前: `run` はこのホストの `Kernel` から借りた実行 @caller
    /// - 拒む: kome が拒めば `Kernel`。同じ錠の中で `Failed` に確定する @test(a_failing_stopped_is_final_for_every_worker)
    /// - 後: 文脈が置き場へ戻り、実行権が `Kernel` へ返った @test(a_failed_host_still_returns_permits_drops_contexts_and_delivers_interrupts)
    /// - 変える: self.state
    /// - 失敗: 変えうる self.state — 段階は `Failed` に確定している
    pub(crate) fn finish(&mut self, run: StartedRun<C>, stopped: Stopped) -> Result<Ran, HostFault> {
        let state = &mut self.state;
        let finished = finish_run(&mut state.kernel, run, stopped, &mut state.contexts);
        state.checked(finished)
    }

    /// 実行器が panic して戻らなかった実行を kome から取り戻す。段階は先に `Failed` に確定してある。
    ///
    /// `host_keep_lost_run` は、実行を取り戻さない誤り (レビュー e1a4c2c §2.1 の前の形) を Loom が
    /// 見つけることを確かめるためだけにある (`scripts/ci/loom.sh`)。
    ///
    /// # 契約
    /// - 前: 段階は `Failed` で、`lent` は `worker` に貸して戻らなかった実行 @caller
    /// - 拒む: kome が拒めば、その失敗
    /// - 後: 実行が kome から取り戻された @test(kome-host-std::host a_panicking_executor_fails_the_host_and_gives_the_run_back)
    /// - 変える: self.state
    /// - 失敗: 何も変えない
    pub(crate) fn abandon(&mut self, worker: kome::WorkerId, lent: kome::RunGen) -> Result<(), Error> {
        if cfg!(host_keep_lost_run) {
            return Ok(());
        }
        self.state.kernel.abandon_run(worker, lent).map(|_| ())
    }

    /// 試験だけが、追いついていない状態を読む。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 状態への読むだけの参照 @test(one_settle_fires_at_most_one_batch_of_deadlines)
    #[cfg(test)]
    pub(crate) const fn peek(&self) -> &State<C, P> {
        &self.state
    }
}

impl<'a, C, P> Caught<'a, C, P> {
    /// 追いついた印を手放して錠に戻す (錠を放すか、眠るため)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 同じ錠 @test(workers_run_every_thread_to_its_end)
    pub(crate) fn release(self) -> Guard<'a, C, P> {
        self.guard
    }

    /// 錠の中身 (起こす理由を読むため)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 錠の中身への読むだけの参照 @test(workers_run_every_thread_to_its_end)
    pub(crate) fn behind(&self) -> &Behind<C, P> {
        &self.guard
    }
}

/// [`Caught::still`] の結果。
pub(crate) enum Still<'a, C, P> {
    /// 書き換えた後も追いついたまま (頼まれた仕事も、今の kome の時刻までの期限も無く、閉じる理由も無い)。
    Caught(Caught<'a, C, P>),
    /// 書き換えが仕事か期限か閉じる理由を残した。追いつき直すために錠に戻した。
    Behind(Guard<'a, C, P>),
}

impl<'a, C, P: Personality<C>> Caught<'a, C, P> {
    /// 追いついた錠を書き換えた (Personality を呼んだ) 後も、追いついたままかを確かめる。
    ///
    /// 書き換えた者は時刻を進められない (権利は [`Behind`] だけが持つ) ので、追いついたままでなくなるのは、
    /// 頼まれた仕事を足したか、今の kome の時刻以前の期限を足したか、Personality が終わったときだけである。
    /// どれも無ければ、settle をもう一度呼んでも kome の時刻を時計へ寄せる以外に何も変えないので、錠を
    /// 放さずにそのまま使ってよい (時計を読んだ時点が少し前だっただけの、追いついた状態である)。
    /// 一度の譲りで settle を二度呼んでいた分 (422b015 で参照ホストの譲りが 1.26 倍遅くなった) をここで省く。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 頼まれた仕事も今の kome の時刻以前の期限も無く、段階が `Open` で Personality が終わったのでもなければ `Caught`、そうでなければ同じ錠の `Behind` @test(a_personality_that_leaves_work_is_caught_up_again) @test(workers_run_every_thread_to_its_end)
    pub(crate) fn still(mut self) -> Still<'a, C, P> {
        let state = &mut self.guard.state;
        let now = state.kernel.now();
        let due = state.kernel.next_deadline().is_some_and(|at| at <= now);
        let finished = match state.phase() {
            Phase::Open => state.live().is_some_and(|live| live.finished()),
            Phase::Closing | Phase::Failed(_) => false,
        };
        if due || finished || state.kernel.pending_effects() != 0 {
            return Still::Behind(self.guard);
        }
        Still::Caught(self)
    }
}

impl<C, P> Deref for Caught<'_, C, P> {
    type Target = State<C, P>;

    fn deref(&self) -> &State<C, P> {
        &self.guard.state
    }
}

impl<C, P> DerefMut for Caught<'_, C, P> {
    fn deref_mut(&mut self) -> &mut State<C, P> {
        &mut self.guard.state
    }
}

impl<C, P: Personality<C>> Host<C, P> {
    /// 区切った期限が残らなくなるまで [`Host::settle`] を繰り返し、追いついた錠を返す。settle が `more` を真で
    /// 返すたびに、起きる理由のある者を起こしてから錠を譲って ([`Host::hand_over`]) 取り直すので、区切りの間に
    /// 他の入口と worker が錠を取れる。区切りの間に錠を取った者も、状態を書き換える前にここで追いつく (続きの
    /// 期限を自分で処理する) ので、途中の状態を書き換える者はいない。一度の settle の処理量と錠を持つ時間は
    /// [`Host::settle`] のとおり目安を超えうるので、錠を持つ時間の上限は保証しない。
    /// `before` は、呼んだ側が状態を変える前の最も近い期限。
    ///
    /// # 契約
    /// - 前: `guard` はこのホストの錠 @caller
    /// - 拒む: 取り直した錠が壊れていれば `Poisoned`。settle の失敗は `Turned::Failed` で、同じ錠の中で `Failed` に確定している
    /// - 後: 追いついた錠と、settle の結果 (期限が来たか仕事があったか閉じたとき真) を返す。最後の settle の `more` が偽で、返した時点で今の時刻までの期限が残っていない @test(a_deadline_at_the_current_time_fires_once_without_the_clock_moving) @test(an_entry_between_batches_acts_only_after_every_due_deadline)
    /// - 順序: 一度ごとに錠を放す前に、待っている者と、起きる理由のある worker を起こす @test(an_entry_between_batches_acts_only_after_every_due_deadline)
    /// - 変える: guard, self.inner
    /// - 失敗: 変えうる guard, self.inner — 途中まで処理した期限と仕事は残る
    pub(crate) fn catch_up<'h>(&'h self, mut guard: Guard<'h, C, P>, before: Option<Instant>) -> Result<Turned<'h, C, P>, HostFault> {
        let mut changed = false;
        loop {
            match self.settle(&mut guard) {
                Ok(Settled { changed: now, more }) => {
                    changed |= now;
                    if !more {
                        return Ok(Turned::Caught(Caught { guard }, changed));
                    }
                }
                Err(fault) => return Ok(Turned::Failed(guard, fault)),
            }
            self.wake(&guard, before);
            guard = self.hand_over(guard)?;
        }
    }

    /// 時刻を進め、kome が外へ頼んだ仕事を処理する。期限が来たか、頼まれた仕事があったかと、期限がまだ
    /// 残っているかを返す。
    ///
    /// kome の目安 ([`kome::Limits::advance_batch`]) は期限の処理を区切る目安で、一度の呼び出しの処理量の上限ではない。
    /// 同じ時刻に並ぶ期限 (kome は分けない)、周期タイマのまとめ処理 (一回で O(D + T log T)。D は期限の列の長さ、
    /// T は進めるタイマの数)、頼まれた仕事の処理が足した期限と仕事 (kome の `advance` が残りなしで返っても、仕事を
    /// 処理した周はもう一度回る) によって、一度の呼び出しの処理量は目安を超えうる。Personality の処理の時間を含め、
    /// 錠を持つ時間の上限は保証しない。保証するのは、kome が期限を区切って返した (`more` が真の) ときに、そこで返る
    /// ことだけである。そのとき呼んだ側は錠を譲ってから続ける ([`Host::catch_up`]。レビュー 3d324ba §4、
    /// レビュー 3c0c986 §1)。
    ///
    /// 失敗は、返す前に同じ錠の中で `Failed` に確定する。段階が `Failed` なら、時計を進めず、
    /// Personality も呼ばず、ホストの内側の後始末 (割り込みを届ける、終了したスレッドの文脈を捨てる)
    /// だけをして、残りの頼まれた仕事を [`State::unhandled`] へ移す。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ぶ @caller
    /// - 拒む: kome か Personality の失敗は `Kernel`。名指しの worker が無ければ `NoWorker`。どれも返す前に `Failed` に確定する @test(a_failing_callback_closes_the_host_through_every_entry) @test(a_failed_personality_is_never_called_again)
    /// - 後: 段階が `Failed` でなく期限が残っていなければ (`more` が偽)、kome の時刻が時計に追いつき、今の時刻までの期限も頼まれた仕事も (仕事の処理が足した期限と仕事も含めて) 残っておらず、Personality が終わったなら `Closing`。期限が残っていれば `more` が真で、kome が区切って返るまでの期限 (目安を超えうる) と、それまでに頼まれた仕事を処理した。`Failed` なら時刻は変えず、頼まれた仕事は残っておらず (割り込みは届け、終了したスレッドの文脈は捨て、他は `unhandled` へ)、`more` は偽。期限が来たか仕事があったか閉じたとき `changed` が真 @test(a_deadline_at_the_current_time_fires_once_without_the_clock_moving) @test(a_deadline_set_by_an_effect_at_the_current_time_fires_before_the_host_returns) @test(a_thread_ended_while_not_running_leaves_no_context_behind) @test(a_failed_host_still_returns_permits_drops_contexts_and_delivers_interrupts) @test(one_settle_fires_at_most_one_batch_of_deadlines) @test(one_settle_fires_every_deadline_of_one_instant_past_the_batch) @test(effects_that_set_deadlines_keep_one_settle_going_past_the_batch)
    /// - 変える: behind.state
    /// - 失敗: 変えうる behind.state — 仕事を途中まで処理した後に失敗しうる。段階は `Failed` に確定している @test(a_failing_worker_closes_the_host_for_the_others)
    pub(crate) fn settle(&self, behind: &mut Behind<C, P>) -> Result<Settled, HostFault> {
        let settled = self.settle_phase(behind);
        behind.state.checked(settled)
    }

    /// [`Host::settle`] の中身。段階ごとの処理を選ぶ。失敗の確定は呼んだ側が行う。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ぶ @caller
    /// - 拒む: kome か Personality の失敗は `Kernel`。名指しの worker が無ければ `NoWorker`
    /// - 後: [`Host::settle`] の「後」と同じ @test(a_deadline_at_the_current_time_fires_once_without_the_clock_moving) @test(a_failed_host_still_returns_permits_drops_contexts_and_delivers_interrupts)
    /// - 変える: behind.state
    /// - 失敗: 変えうる behind.state — 仕事を途中まで処理した後に失敗しうる
    fn settle_phase(&self, behind: &mut Behind<C, P>) -> Result<Settled, HostFault> {
        match behind.phase() {
            Phase::Failed(_) => return Ok(Settled { changed: self.drain_effects(&mut behind.state)?, more: false }),
            Phase::Open | Phase::Closing => {}
        }
        let now = self.inner.clock.at_least(behind.state.kernel.now());
        let mut changed = false;
        // Personality の effect も Kernel を変える (今の時刻の期限を設定しうる) ので、期限の処理と
        // 頼まれた仕事の処理を、同じ時刻でどちらにも残りが無くなるまで繰り返す。仕事を一つも処理
        // しなかった周では、期限を処理した後に誰も Kernel を変えていないので、ここで終わる。
        loop {
            let fired = self.fire_due(behind, now)?;
            changed |= fired.fired;
            let drained = self.drain_effects(&mut behind.state)?;
            changed |= drained;
            if fired.more {
                // kome が区切って返ったので、ここで返る。残りは呼んだ側が錠を譲って取り直してから続ける。
                return Ok(Settled { changed, more: true });
            }
            if !drained {
                break;
            }
        }
        let state = &mut behind.state;
        let finished = match state.phase() {
            Phase::Open => state.live().is_some_and(|live| live.finished()),
            Phase::Closing | Phase::Failed(_) => false,
        };
        if finished {
            state.close();
            changed = true;
        }
        Ok(Settled { changed, more: false })
    }

    /// 期限の来た待機とタイマを処理し、kome の時刻を `now` へ進める (kome が区切って返れば途中まで)。期限が来たかと、
    /// まだ残っているかを返す。
    ///
    /// 一度の呼び出しは kome の `advance` ([`Timekeeper::advance`]) を一度だけ呼ぶ。その処理量は kome の契約のとおり
    /// 目安を超えうる (同じ時刻に並ぶ期限は分けず、周期タイマのまとめ処理は一回で O(D + T log T)) ので、錠を持つ時間の
    /// 上限は保証しない (レビュー 3c0c986 §1)。残りは、呼んだ側が錠を譲って取り直してから同じ時刻で続ける
    /// ([`Host::catch_up`]。レビュー 3d324ba §4)。
    /// `now` は [`crate::Clock::at_least`] で kome の時刻以上にしてある。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ぶ。`now` は kome の時刻以上 @caller
    /// - 拒む: kome の失敗は `Kernel` (`now` が kome の時刻より前なら `Kernel(Refused(TimeReversed))`)
    /// - 後: kome の `advance` を一度だけ呼んだ。残っていなければ kome の時刻が `now` で、`now` までの期限が残っていない。期限が来たか、残っているかを返す @test(a_deadline_at_the_current_time_fires_once_without_the_clock_moving) @test(a_restored_kernel_keeps_its_deadlines_under_the_real_clock) @test(one_settle_fires_at_most_one_batch_of_deadlines)
    /// - 変える: behind.state
    /// - 失敗: 何も変えない
    fn fire_due(&self, behind: &mut Behind<C, P>, now: Instant) -> Result<Fired, HostFault> {
        let advanced = behind.keeper.advance(&mut behind.state.kernel, now)?;
        Ok(Fired { fired: advanced.fired() != 0, more: advanced.more() })
    }

    /// kome が外へ頼んだ仕事を、残りが無くなるまで処理する。一つでも処理したとき真。
    ///
    /// # 契約
    /// - 前: 錠の中で呼ぶ @caller
    /// - 拒む: kome か Personality の失敗は `Kernel`。名指しの worker が無ければ `NoWorker`
    /// - 後: 頼まれた仕事が残っていない。割り込みは名指しの worker の置き場へ渡し、終了したスレッドの文脈は捨て、他は段階が `Failed` でなければ Personality へ、`Failed` なら `unhandled` へ渡した。一つでも処理したとき真 @test(a_deadline_set_by_an_effect_at_the_current_time_fires_before_the_host_returns) @test(a_thread_ended_while_not_running_leaves_no_context_behind) @test(a_failed_host_still_returns_permits_drops_contexts_and_delivers_interrupts)
    /// - 変える: state.kernel, state.contexts, state.stage, state.unhandled
    /// - 失敗: 変えうる state.kernel, state.contexts, state.stage, state.unhandled — 仕事を途中まで処理した後に失敗しうる。呼んだ側が同じ錠の中で `Failed` に確定する
    fn drain_effects(&self, state: &mut State<C, P>) -> Result<bool, HostFault> {
        let mut drained = false;
        while let Some(effect) = state.kernel.poll_effect() {
            drained = true;
            if let Effect::Interrupt { worker, run, .. } = effect {
                self.seat(worker)?.interrupt.ask(run);
                continue;
            }
            if let Effect::ThreadExited { thread, .. } = effect {
                // 実行していない間に終了したスレッドの文脈を捨てる。実行して終了したものは
                // finish_run が既に取り除いているので、無いのは誤りではない。
                match state.contexts.remove(thread) {
                    Ok(_) | Err(Error::Refused(Refusal::NoContext)) => {}
                    Err(error) => return Err(HostFault::Kernel(error)),
                }
            }
            match state.live() {
                Some(mut live) => live.effect(effect)?,
                None => state.unhandled.push(effect),
            }
        }
        Ok(drained)
    }
}
