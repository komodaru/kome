//! 保持を確かめない読み出し。決定的シミュレーションとモデルの照合が、どのプロセスも保持していない資源
//! (回収した通信路の残った通知など) の状態まで比べるために使う。
//!
//! Personality とホストは使わない。読む口 ([`Kernel::signal_count`] など) は、名指したプロセスが保持している
//! 資源に限る (自前レビュー e1d5472 §S2)。この口は ID の取り違えで呼ばれることは無く (名前で選ぶ)、呼んでよいのは
//! kome の試験と kome-testkit だけである (kome-lint `observe-only-in-tests`、sake-lint `kome-observe`)。
//! kome は機能フラグを持たない (lint `no-deps`) ので、口そのものは常にある。

use crate::error::Error;
use crate::id::{BackingId, ChannelId, ObjectId};
use crate::kernel::Kernel;

/// 保持を確かめずに状態を読む口 ([`Kernel::observe`])。
#[derive(Clone, Copy, Debug)]
pub struct Observe<'a> {
    kernel: &'a Kernel,
}

impl Kernel {
    /// 保持を確かめずに状態を読む口。試験とモデルの照合だけが使う (Personality とホストは使わない)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: この状態を読む口 @test(reading_a_resource_needs_a_hold_like_naming_it)
    /// - 順序: なし
    #[must_use]
    pub const fn observe(&self) -> Observe<'_> {
        Observe { kernel: self }
    }
}

impl Observe<'_> {
    /// 資源の現在の数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `object` が生きていなければ `Stale`/`Foreign`
    /// - 後: 現在の数 @test(reading_a_resource_needs_a_hold_like_naming_it)
    pub fn signal_count(&self, object: ObjectId) -> Result<u64, Error> {
        self.kernel.count_unheld(object)
    }

    /// 通信路が持っているバイト数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `channel` が生きていなければ `Stale`/`Foreign`
    /// - 後: 持っているバイト数 @test(reading_a_resource_needs_a_hold_like_naming_it)
    pub fn channel_queued(&self, channel: ChannelId) -> Result<u64, Error> {
        self.kernel.queued_unheld(channel).map(|(queued, _)| queued)
    }

    /// 次に受け取るメッセージの長さ。中身が無ければ `None`。流れでは、持っているバイト数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `channel` が生きていなければ `Stale`/`Foreign`
    /// - 後: 先頭のメッセージの長さ (流れでは持っているバイト数)。中身が無ければ `None` @test(reading_a_resource_needs_a_hold_like_naming_it)
    pub fn next_message_len(&self, channel: ChannelId) -> Result<Option<u64>, Error> {
        self.kernel.queued_unheld(channel).map(|(_, next)| next)
    }

    /// 実体の長さ。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `backing` が無ければ `Stale`/`Foreign`
    /// - 後: 実体の長さ @test(reading_a_resource_needs_a_hold_like_naming_it)
    pub fn backing_len(&self, backing: BackingId) -> Result<u64, Error> {
        self.kernel.len_unheld(backing)
    }
}
