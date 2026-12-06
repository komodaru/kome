//! ホストの段階と Personality を一緒に持つ。
//!
//! Personality への書き換えられる参照は、段階が `Failed` でないときだけ [`Stage::live`] が渡す。
//! 中身の欄はこのモジュールの外から見えないので、ホストのほかのコードが `Failed` の後に
//! Personality を呼ぶ経路 (`Personality::effect(&mut ..)` のような書き方を含む) は型の上で無い
//! (レビュー e1a4c2c §2.8)。外から読むだけなら [`Stage::personality`] を使う。

use crate::{HostFault, Phase};

/// ホストの段階と、ゲスト OS の側 (Personality)。
#[derive(Debug)]
pub(crate) struct Stage<P> {
    phase: Phase,
    personality: P,
}

impl<P> Stage<P> {
    /// 開いている段階。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 段階が `Open` で、`personality` を持つ @test(workers_run_every_thread_to_its_end) @kani(the_host_stage_moves_only_forward_and_keeps_its_first_failure)
    pub(crate) const fn new(personality: P) -> Stage<P> {
        Stage { phase: Phase::Open, personality }
    }

    /// 今の段階。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 今の段階。`Failed` なら最初の失敗を持つ @test(a_failed_personality_is_never_called_again) @kani(the_host_stage_moves_only_forward_and_keeps_its_first_failure)
    pub(crate) const fn phase(&self) -> Phase {
        self.phase
    }

    /// Personality を読む。段階によらない (読むだけで、呼び口は呼ばない)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: Personality への読むだけの参照 @test(workers_run_every_thread_to_its_end) @kani(the_host_stage_moves_only_forward_and_keeps_its_first_failure)
    pub(crate) const fn personality(&self) -> &P {
        &self.personality
    }

    /// Personality への書き換えられる参照。段階が `Failed` なら `None`。ホストの中で Personality を
    /// 書き換えられる参照を得る道は、これだけである。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 段階が `Failed` なら `None` @test(a_failed_personality_is_never_called_again)
    /// - 後: Personality への書き換えられる参照 @test(workers_run_every_thread_to_its_end) @kani(the_host_stage_moves_only_forward_and_keeps_its_first_failure)
    /// - 変える: self.personality
    pub(crate) fn live(&mut self) -> Option<&mut P> {
        match self.phase {
            Phase::Failed(_) => None,
            Phase::Open | Phase::Closing => Some(&mut self.personality),
        }
    }

    /// 終わるよう求める。開いていれば `Closing` にする。`Closing` と `Failed` は変えない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 段階が `Open` なら `Closing`、他はそのまま @test(workers_run_every_thread_to_its_end) @test(a_failed_host_keeps_its_first_failure) @kani(the_host_stage_moves_only_forward_and_keeps_its_first_failure)
    /// - 変える: self.phase
    pub(crate) fn close(&mut self) {
        match self.phase {
            Phase::Open => self.phase = Phase::Closing,
            Phase::Closing | Phase::Failed(_) => {}
        }
    }

    /// 失敗を確定する。最初の失敗だけを残し、渡された失敗をそのまま返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 段階が `Failed` でなければ `Failed(fault)`、`Failed` なら最初の失敗のまま。`fault` を返す @test(a_failed_personality_is_never_called_again) @test(a_failing_worker_closes_the_host_for_the_others) @kani(the_host_stage_moves_only_forward_and_keeps_its_first_failure)
    /// - 変える: self.phase
    pub(crate) fn fail(&mut self, fault: HostFault) -> HostFault {
        match self.phase {
            Phase::Open | Phase::Closing => self.phase = Phase::Failed(fault),
            Phase::Failed(_) => {}
        }
        fault
    }
}
