//! 資源の上限。kome の表はすべてここで上限を持つ。

use core::num::NonZeroU32;

use crate::error::Error;
use crate::save::{LoadError, Persist, Restore, Writer, persist_record};
use crate::sched::Budget;
use crate::time::{Duration, Period};

macro_rules! limits {
    ($($(#[$doc:meta])* $number:literal => $name:ident / $with:ident : $ty:ty = $default:expr;)*) => {
        /// 一つの [`crate::Kernel`] が持てる資源の上限。
        ///
        /// 製品の品質設定や利用方針から値を決めるのは kome の外の仕事である。
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct Limits {
            $($name: $ty,)*
        }

        persist_record!(Limits { $($number => $name),* });

        impl Limits {
            /// 試験と小さな構成のための既定値。
            pub const DEFAULT: Limits = Limits { $($name: $default,)* };

            $(
                $(#[$doc])*
                #[must_use]
                pub const fn $name(&self) -> $ty {
                    self.$name
                }

                $(#[$doc])*
                #[must_use]
                pub const fn $with(mut self, value: $ty) -> Limits {
                    self.$name = value;
                    self
                }
            )*

            /// 全ての上限の名前と値。記録が、どの上限で動かしたかを残すのに使う。
            pub fn each(&self, mut visit: impl FnMut(&'static str, u64)) {
                $(visit(stringify!($name), Word::word(self.$name));)*
            }

            /// 名前で一つの上限を置き換える。その名前の上限が無いか、値が型に収まらなければ `None`。
            #[must_use]
            pub fn with_named(mut self, name: &str, value: u64) -> Option<Limits> {
                $(if name == stringify!($name) {
                    self.$name = Word::from_word(value)?;
                    return Some(self);
                })*
                None
            }
        }
    };
}

/// 一つの整数として書き出せる値。上限と割り当てを、名前と数の組として記録に残すのに使う。
pub(crate) trait Word: Sized {
    /// # 契約
    /// - 後: 値を一つの整数で表したもの。`from_word` に渡すと同じ値に戻る
    fn word(self) -> u64;
    /// # 契約
    /// - 拒む: `word` がこの型の値を表さなければ `None`
    /// - 後: `word` を値に戻したもの。`word` へ戻すと `word` になる
    fn from_word(word: u64) -> Option<Self>;
}

impl Word for u64 {
    fn word(self) -> u64 {
        self
    }

    fn from_word(word: u64) -> Option<u64> {
        Some(word)
    }
}

impl Word for u32 {
    fn word(self) -> u64 {
        u64::from(self)
    }

    fn from_word(word: u64) -> Option<u32> {
        u32::try_from(word).ok()
    }
}

impl Word for NonZeroU32 {
    fn word(self) -> u64 {
        u64::from(self.get())
    }

    fn from_word(word: u64) -> Option<NonZeroU32> {
        NonZeroU32::new(u32::try_from(word).ok()?)
    }
}

impl Word for Budget {
    fn word(self) -> u64 {
        self.get()
    }

    fn from_word(word: u64) -> Option<Budget> {
        Some(Budget::new(word))
    }
}

impl Word for Period {
    fn word(self) -> u64 {
        self.get().nanos()
    }

    fn from_word(word: u64) -> Option<Period> {
        Period::new(Duration::from_nanos(word))
    }
}

limits! {
    /// プロセスの数。
    1 => processes / with_processes: u32 = 16;
    /// スレッドの数。
    2 => threads / with_threads: u32 = 256;
    /// 待機可能な資源の数。
    3 => objects / with_objects: u32 = 4096;
    /// メモリの実体の数。
    4 => backings / with_backings: u32 = 1024;
    /// 実体の合計バイト数。
    5 => backing_bytes / with_backing_bytes: u64 = 1 << 32;
    /// タイマの数。
    6 => timers / with_timers: u32 = 256;
    /// I/O 要求の数。
    7 => ios / with_ios: u32 = 1024;
    /// 通信路の数。
    8 => channels / with_channels: u32 = 1024;
    /// 通信路が持つ記憶域のバイト数の合計 (中身のバイトと、メッセージ一通ごとの記録 [`crate::ChannelSpec::FRAME_BYTES`])。
    9 => channel_bytes / with_channel_bytes: u64 = 1 << 26;
    /// 同時に実行権を持てる worker の数。
    10 => workers / with_workers: u32 = 1;
    /// ホストが取り出すまで保持できる `Effect` の数 (予約を含む)。
    11 => effects / with_effects: u32 = 16384;
    /// 一つのアドレス空間のマッピング数。
    12 => mappings / with_mappings: u32 = 4096;
    /// 一つの待機の対象数。
    13 => wait_targets / with_wait_targets: u32 = 64;
    /// 一つのプロセスが参照できる資源の種類数 (待機可能な資源と実体のそれぞれ)。
    14 => holdings / with_holdings: u32 = 4096;
    /// 一度の実行権で実行してよい量。0 の実行権は貸さない。
    15 => quantum / with_quantum: Budget = Budget::new(100_000);
    /// 周期タイマの周期の下限。これより短い周期は拒否する。0 にはできない。
    16 => min_period / with_min_period: Period = DEFAULT_MIN_PERIOD;
    /// 一度の [`crate::Timekeeper::advance`] の仕事の量 ([`crate::Advanced::taken`]) の目安。これに達したら、同じ時刻の
    /// 期限を処理し終えたところで返る。上限ではない: 同じ時刻に並ぶ期限と、周期タイマのまとめ処理一回
    /// (O(D + T log T)。D は期限の列の長さ、T は進めるタイマの数) の分だけ超えうる。0 にはできない。
    17 => advance_batch / with_advance_batch: NonZeroU32 = DEFAULT_ADVANCE_BATCH;
}

const DEFAULT_MIN_PERIOD: Period = match Period::new(Duration::from_nanos(100_000)) {
    Some(period) => period,
    None => Period::MIN,
};

const DEFAULT_ADVANCE_BATCH: NonZeroU32 = match NonZeroU32::new(4096) {
    Some(batch) => batch,
    None => NonZeroU32::MIN,
};

impl Default for Limits {
    fn default() -> Limits {
        Limits::DEFAULT
    }
}

impl Persist for NonZeroU32 {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        self.get().save(out)
    }
}

impl Restore for NonZeroU32 {
    fn load(input: &[u8]) -> Result<NonZeroU32, LoadError> {
        NonZeroU32::new(u32::load(input)?).ok_or(LoadError::Malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_limit_is_written_and_read_back_by_name() {
        // どの上限も既定値と違う値にして、名前と数の組から同じものを作り直す。
        let mut changed = Limits::DEFAULT;
        let mut names = Vec::new();
        let mut written = Vec::new();
        Limits::DEFAULT.each(|name, value| {
            changed = changed.with_named(name, value / 2 + 3).unwrap();
            names.push(name);
            written.push((name, value / 2 + 3));
        });
        // 書いた値を、そのまま読み戻す。
        let mut read = Vec::new();
        changed.each(|name, value| read.push((name, value)));
        assert_eq!(read, written);
        let mut rebuilt = Limits::DEFAULT;
        changed.each(|name, value| {
            assert_ne!(Limits::DEFAULT.with_named(name, value), Some(Limits::DEFAULT), "{name}");
            rebuilt = rebuilt.with_named(name, value).unwrap();
        });
        assert_eq!(rebuilt, changed);
        assert_eq!(names.len(), 17);
        // 無い名前と、型に収まらない値は断る。
        assert_eq!(Limits::DEFAULT.with_named("nothing", 1), None);
        assert_eq!(Limits::default(), Limits::DEFAULT);
        assert_eq!(Limits::DEFAULT.with_named("threads", u64::MAX), None);
        assert_eq!(Limits::DEFAULT.with_named("min_period", 0), None);
        assert_eq!(Limits::DEFAULT.with_named("advance_batch", 0), None);
    }

    #[test]
    fn with_changes_only_that_limit() {
        let limits = Limits::DEFAULT.with_threads(3);
        assert_eq!(limits.threads(), 3);
        assert_eq!(limits.with_threads(Limits::DEFAULT.threads()), Limits::DEFAULT);
    }
}
