//! プロセス: 所属するスレッド、参照、アドレス空間、寿命、終了処理。
//!
//! 実行形式、DLL、起動環境は Personality が持つ。kome のプロセスは資源の所有者である。
//!
//! 寿命は三段階ある。`Alive` から、終了要求または最後のスレッドの終了で `Exiting` に
//! 入る。実行中のスレッドが実行権を返し終えると、タイマ・I/O・参照・アドレス空間を
//! 手放して `Draining` になり、終了を通知する。ホストの応答を待つ I/O がすべて終端
//! したとき、プロセスの記録を回収する。

use crate::addr::{AddrWidth, PageSize};
use crate::effect::Effect;
use crate::error::{Error, Invariant, Refusal, Resource};
use crate::id::{Id, Kind, ObjectId, ProcessId, ThreadId, kind};
use crate::ipc::End;
use crate::kernel::Kernel;
use crate::mem::Space;
use crate::object::Object;
use crate::store::{List, TryClone};
use crate::thread::Run;

/// 終了コード。意味は Personality が決める。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitCode(u64);

impl ExitCode {
    /// 数値から作る。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 数値が `value` の終了コード @test(process_is_created_run_exited_and_reclaimed)
    #[must_use]
    pub const fn new(value: u64) -> ExitCode {
        ExitCode(value)
    }

    /// 終了コードの数値。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 作ったときの数値 @test(process_is_created_run_exited_and_reclaimed)
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Life {
    Alive,
    /// 終了が決まった。実行中のスレッドが実行権を返すのを待っている。
    Exiting(ExitCode),
    /// スレッドも参照も無い。ホストの応答を待つ I/O だけが残っている。
    Draining(ExitCode),
}

/// プロセスの寿命の段階。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessPhase {
    /// 生きている。
    Alive,
    /// 終了が決まり、実行中のスレッドが止まるのを待っている。
    Exiting,
    /// 終了を通知済みで、未完了 I/O の終端を待っている。
    Draining,
}

/// プロセスが作られたときに返すもの: プロセスと、終了時に数が 1 になる資源 (数は kome が決める)。
pub type ProcessCreated = (ProcessId, ObjectId);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Held<K: Kind> {
    id: Id<K>,
    count: u32,
}

impl<K: Kind> TryClone for Held<K> {
    /// # 契約
    /// - 前: なし
    /// - 拒む: なし
    /// - 後: 等しい写し
    fn try_clone(&self) -> Result<Held<K>, Error> {
        Ok(Held { id: self.id, count: self.count })
    }
}

impl<K: Kind> TryClone for Holdings<K> {
    /// # 契約
    /// - 前: なし
    /// - 拒む: 一覧を写す容量が取れなければ `Exhausted(..)`
    /// - 後: 等しい写し @test(holdings_notice_a_zero_count_and_a_wrong_order)
    fn try_clone(&self) -> Result<Holdings<K>, Error> {
        Ok(Holdings { list: self.list.try_clone()?, carried: self.carried })
    }
}

/// 一つのプロセスが持つ参照。ID の昇順。
///
/// 種類数の上限 (`holdings`) には、一覧の種類数に加えて、このプロセスが送ってまだ届いていない
/// (通信路が運んでいる) 資源を一つにつき一つ数える。数えないと、送るたびに保持が減るので、
/// 割り当ての何倍もの資源を通信路に置いて生かし続けられる (自前レビュー 538391c S2)。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Holdings<K: Kind> {
    list: List<Held<K>>,
    /// このプロセスが送って、通信路が運んでいる資源の数。
    carried: u32,
}

impl<K: Kind> Holdings<K> {
    /// # 契約
    /// - 前: なし
    /// - 後: 空の一覧。確保しない @test(holdings_notice_a_zero_count_and_a_wrong_order)
    pub(crate) const fn new() -> Holdings<K> {
        Holdings { list: List::new(), carried: 0 }
    }

    /// 上限に数える量: 一覧の種類数と、運ばれている資源の数の和。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 種類数と運ばれている数の和 (溢れれば `u64::MAX`) @test(a_carried_resource_counts_against_the_holdings_of_its_sender)
    fn used(&self) -> u64 {
        u64::try_from(self.list.len()).unwrap_or(u64::MAX).saturating_add(u64::from(self.carried))
    }

    /// # 契約
    /// - 前: 一覧は ID の昇順
    /// - 拒む: `id` が無ければ、順を保って入れる位置を `Err` で返す
    /// - 後: `id` の位置 @test(holdings_count_and_stay_sorted)
    fn find(&self, id: Id<K>) -> Result<usize, usize> {
        self.list.as_slice().binary_search_by(|held| held.id.cmp(&id))
    }

    /// 新しい種類の参照を一つ追加できることを保証する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 種類数が `limit` 以上か、一つ分の容量が取れなければ `Exhausted(..)` @test(holdings_limit_counts_kinds_not_references)
    /// - 後: 新しい種類を一つ確保なしで入れられる。中身は変えない
    /// - 変える: self.list @capacity
    /// - 失敗: 何も変えない
    pub(crate) fn room_for_new(&mut self, limit: u32) -> Result<(), Error> {
        if self.used() >= u64::from(limit) {
            return Err(Error::Exhausted(Resource::Holdings));
        }
        self.list.reserve(1)
    }

    /// 参照を一つ増やす。失敗したら何も変えない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 数が `u32` を超えれば `Refused(HoldOverflow)`、新しい種類が `limit` を超えるか容量が取れなければ `Exhausted(Holdings)` @test(holdings_limit_counts_kinds_not_references)
    /// - 後: `id` の数が一つ増え、一覧は ID の昇順のまま @test(holdings_count_and_stay_sorted)
    /// - 変える: self.list
    /// - 失敗: 何も変えない @test(holdings_limit_counts_kinds_not_references)
    pub(crate) fn add(&mut self, id: Id<K>, limit: u32) -> Result<(), Error> {
        match self.find(id) {
            Ok(at) => {
                let held = self.list.get_mut(at).ok_or(Error::Broken(Invariant::ObjectRefs))?;
                held.count = held.count.checked_add(1).ok_or(Error::Refused(Refusal::HoldOverflow))?;
                Ok(())
            }
            Err(at) => {
                self.room_for_new(limit)?;
                self.list.insert(at, Held { id, count: 1 }, Invariant::ObjectRefs)
            }
        }
    }

    /// 前もって [`Holdings::room_for_new`] で場所を取った一覧へ、持っていない `id` を一つ目の参照として入れる。
    /// 場所を取った後なら失敗しない (確保もしない)。
    ///
    /// # 契約
    /// - 前: `room_for_new` が、同じ上限で成功した後である @caller
    /// - 拒む: `id` を既に持っているか、場所を取っていなければ、何も変えずに `Broken(ObjectRefs)` @test(holdings_take_a_new_kind_only_into_a_reserved_place)
    /// - 後: `id` の数が 1 で、一覧は ID の昇順のまま。確保しない @test(holdings_take_a_new_kind_only_into_a_reserved_place)
    /// - 変える: self.list
    /// - 失敗: 何も変えない @test(holdings_take_a_new_kind_only_into_a_reserved_place)
    pub(crate) fn add_new(&mut self, id: Id<K>) -> Result<(), Error> {
        let Err(at) = self.find(id) else { return Err(Error::Broken(Invariant::ObjectRefs)) };
        self.list.insert_within(at, Held { id, count: 1 }, Invariant::ObjectRefs)
    }

    /// 参照を一つ減らす。持っていなければ拒否する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `id` を持っていなければ `Refused(NotHeld)` @test(holdings_count_and_stay_sorted)
    /// - 後: `id` の数が一つ減り、0 になれば一覧から外れる @test(holdings_count_and_stay_sorted)
    /// - 変える: self.list
    /// - 失敗: 何も変えない @test(holdings_count_and_stay_sorted)
    pub(crate) fn sub(&mut self, id: Id<K>) -> Result<(), Error> {
        let at = self.find(id).map_err(|_| Error::Refused(Refusal::NotHeld))?;
        let held = self.list.get_mut(at).ok_or(Error::Broken(Invariant::ObjectRefs))?;
        held.count = held.count.checked_sub(1).ok_or(Error::Broken(Invariant::ObjectRefs))?;
        if held.count == 0 {
            self.list.remove(at).ok_or(Error::Broken(Invariant::ObjectRefs))?;
        }
        Ok(())
    }

    /// 参照を一つ、通信路で運ばれる状態へ移せるか。受理前の検査。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `id` を持っていなければ `Refused(NotHeld)`。移した後の種類数と運ばれている数の和が `limit` を超えるか、運ばれている数が溢れれば `Exhausted(Holdings)` @test(a_carried_resource_counts_against_the_holdings_of_its_sender)
    /// - 後: [`Holdings::depart`] が同じ `id` で失敗しない
    pub(crate) fn can_depart(&self, id: Id<K>, limit: u32) -> Result<(), Error> {
        let count = self.count_of(id);
        if count == 0 {
            return Err(Error::Refused(Refusal::NotHeld));
        }
        self.carried.checked_add(1).ok_or(Error::Exhausted(Resource::Holdings))?;
        // 最後の一つを送れば種類が一つ減り、運ばれている数が一つ増えるので、和は変わらない。
        let after = if count == 1 { self.used() } else { self.used().saturating_add(1) };
        if after > u64::from(limit) { Err(Error::Exhausted(Resource::Holdings)) } else { Ok(()) }
    }

    /// 参照を一つ減らし、運ばれている数を一つ増やす。[`Holdings::can_depart`] で確かめた後に呼ぶ。
    ///
    /// # 契約
    /// - 前: `can_depart` が成功した @caller
    /// - 拒む: `id` を持っていなければ `Refused(NotHeld)`、運ばれている数が溢れれば `Broken(ChannelKept)`
    /// - 後: `id` の数が一つ減り、運ばれている数が一つ増える @test(a_carried_resource_counts_against_the_holdings_of_its_sender)
    /// - 変える: self.list, self.carried
    /// - 失敗: 何も変えない
    pub(crate) fn depart(&mut self, id: Id<K>) -> Result<(), Error> {
        let carried = self.carried.checked_add(1).ok_or(Error::Broken(Invariant::ChannelKept))?;
        self.sub(id)?;
        self.carried = carried;
        Ok(())
    }

    /// 運ばれていた資源が届いたか捨てられたので、運ばれている数を一つ減らす。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 運ばれている数が 0 なら `Broken(ChannelKept)` で、何も変えない
    /// - 後: 運ばれている数が一つ減る @test(a_carried_resource_counts_against_the_holdings_of_its_sender)
    /// - 変える: self.carried
    /// - 失敗: 何も変えない
    pub(crate) fn landed(&mut self) -> Result<(), Error> {
        self.carried = self.carried.checked_sub(1).ok_or(Error::Broken(Invariant::ChannelKept))?;
        Ok(())
    }

    /// [`Holdings::landed`] で減らした数を戻す。受け手が受け取れなかったときに使う。
    ///
    /// # 契約
    /// - 前: 直前に `landed` が成功した @caller
    /// - 拒む: 運ばれている数が溢れれば `Broken(ChannelKept)` で、何も変えない
    /// - 後: 運ばれている数が一つ増える @test(a_carried_resource_counts_against_the_holdings_of_its_sender)
    /// - 変える: self.carried
    /// - 失敗: 何も変えない
    pub(crate) fn relaunch(&mut self) -> Result<(), Error> {
        self.carried = self.carried.checked_add(1).ok_or(Error::Broken(Invariant::ChannelKept))?;
        Ok(())
    }

    /// # 契約
    /// - 前: なし
    /// - 後: このプロセスが送って、通信路が運んでいる資源の数 @test(a_carried_resource_counts_against_the_holdings_of_its_sender)
    pub(crate) const fn carried(&self) -> u32 {
        self.carried
    }

    /// 参照を一つ取り出して記録から消す。終了処理で使う。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 一覧が空なら `None` で、何も変えない
    /// - 後: 最後の項目の ID を返し、その数を一つ減らし、0 になれば外す @test(holdings_count_and_stay_sorted)
    /// - 変える: self.list
    pub(crate) fn take_one(&mut self) -> Option<Id<K>> {
        let at = self.list.len().checked_sub(1)?;
        let held = self.list.get(at)?;
        let id = held.id;
        if held.count <= 1 {
            // 外せなければ同じ参照を繰り返し取り出すことになるので、ここで止める (外せないときは何も変えない)。
            self.list.remove(at)?;
        } else {
            let held = self.list.get_mut(at)?;
            held.count = held.count.saturating_sub(1);
        }
        Some(id)
    }

    /// 先頭の参照の数を書き換える。検査が違反を検出できることを確かめる試験のための入口。
    #[cfg(test)]
    pub(crate) fn corrupt_first_count(&mut self, count: u32) {
        if let Some(held) = self.list.get_mut(0) {
            held.count = count;
        }
    }

    /// # 契約
    /// - 前: なし
    /// - 後: `id` の数。持っていなければ 0 @test(holdings_count_and_stay_sorted)
    pub(crate) fn count_of(&self, id: Id<K>) -> u32 {
        self.find(id).ok().and_then(|at| self.list.get(at)).map_or(0, |held| held.count)
    }

    /// `id` を一つ以上持っていることを確かめる。持っていなければ `Refused(NotHeld)`。資源を名指す操作が、
    /// 名指したプロセスの保持を確かめるのに使う (レビュー 38ccff8 §7.3)。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 持っていなければ `Refused(NotHeld)` @test(only_a_holder_may_name_a_resource)
    /// - 後: `id` を一つ以上持っている
    pub(crate) fn require(&self, id: Id<K>) -> Result<(), Error> {
        if self.count_of(id) == 0 { Err(Error::Refused(Refusal::NotHeld)) } else { Ok(()) }
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 何も持っていないときちょうど真 @test(holdings_count_and_stay_sorted)
    pub(crate) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// 昇順で、数が 0 の項目が無いか。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: ID が狭義の昇順で、数が 0 の項目が無いときちょうど真 @test(holdings_notice_a_zero_count_and_a_wrong_order)
    pub(crate) fn well_formed(&self) -> bool {
        let list = self.list.as_slice();
        list.iter().all(|held| held.count > 0) && list.iter().zip(list.iter().skip(1)).all(|(a, b)| a.id < b.id)
    }
}

impl TryClone for Process {
    /// # 契約
    /// - 前: なし
    /// - 拒む: 一覧やアドレス空間を写す容量が取れなければ `Exhausted(..)`
    /// - 後: 等しい写し @test(a_restored_state_behaves_like_the_original)
    fn try_clone(&self) -> Result<Process, Error> {
        let Process { life, quota, exit_signal, threads, objects, backings, senders, receivers, space, ios, stale_runners, charged } = self;
        Ok(Process {
            life: *life,
            quota: *quota,
            exit_signal: *exit_signal,
            threads: threads.try_clone()?,
            objects: objects.try_clone()?,
            backings: backings.try_clone()?,
            senders: senders.try_clone()?,
            receivers: receivers.try_clone()?,
            space: space.try_clone()?,
            ios: *ios,
            stale_runners: *stale_runners,
            charged: *charged,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Process {
    pub(crate) life: Life,
    pub(crate) quota: Quota,
    pub(crate) exit_signal: ObjectId,
    pub(crate) threads: List<ThreadId>,
    pub(crate) objects: Holdings<kind::Object>,
    pub(crate) backings: Holdings<kind::Backing>,
    /// 通信路の送る端の保持。
    pub(crate) senders: Holdings<kind::Channel>,
    /// 通信路の受ける端の保持。
    pub(crate) receivers: Holdings<kind::Channel>,
    pub(crate) space: Space,
    /// このプロセスが持つ I/O 要求の数。
    pub(crate) ios: u32,
    /// 権限を減らす変更より前の世代で実行中のスレッドの数。
    pub(crate) stale_runners: u32,
    /// このプロセスが作って、まだ回収されていないタイマ・実体・通信路の量。割り当てと比べる値で、
    /// 作るたびに表を数え直さない (数え直すと、作る手数が表の大きさに比例する。レビュー 38ccff8 §P3)。
    pub(crate) charged: Charged,
}

/// プロセスが作った資源の量 ([`Quota`] の `timers`、`backing_bytes`、`channel_bytes` と比べる)。
/// 作ったプロセスが表から消えた後に回収された資源は、どのプロセスの量からも引かない。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Charged {
    pub(crate) timers: u32,
    pub(crate) backing_bytes: u64,
    pub(crate) channel_bytes: u64,
}

impl Charged {
    pub(crate) const NONE: Charged = Charged { timers: 0, backing_bytes: 0, channel_bytes: 0 };
}

macro_rules! quota {
    ($($(#[$doc:meta])* $name:ident / $with:ident : $ty:ty;)*) => {
        /// 一つのプロセスへの割り当て。[`crate::Limits`] が状態全体の上限を決め、これは
        /// その中で一つのプロセスが使える量を決める。効くのは、二つのうち小さい方である。
        ///
        /// 割り当てを今の使用量より小さくしても、既にあるものは取り上げない。それ以上
        /// 増やす操作を、状態を変えずに `Exhausted` で拒否する。
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct Quota {
            $($name: $ty,)*
        }

        impl Quota {
            /// 割り当てなし (状態全体の上限だけが効く)。作った直後のプロセスの値。
            pub const UNLIMITED: Quota = Quota { $($name: <$ty>::MAX,)* };

            $(
                $(#[$doc])*
                #[must_use]
                pub const fn $name(&self) -> $ty {
                    self.$name
                }

                $(#[$doc])*
                #[must_use]
                pub const fn $with(mut self, value: $ty) -> Quota {
                    self.$name = value;
                    self
                }
            )*

            /// 全ての割り当ての名前と値。
            pub fn each(&self, mut visit: impl FnMut(&'static str, u64)) {
                $(visit(stringify!($name), crate::limits::Word::word(self.$name));)*
            }

            /// 名前で一つの割り当てを置き換える。その名前が無いか、値が型に収まらなければ `None`。
            #[must_use]
            pub fn with_named(mut self, name: &str, value: u64) -> Option<Quota> {
                $(if name == stringify!($name) {
                    self.$name = crate::limits::Word::from_word(value)?;
                    return Some(self);
                })*
                None
            }
        }
    };
}

quota! {
    /// スレッドの数。超えると `Exhausted(ProcessThreads)`。
    threads / with_threads: u32;
    /// I/O 要求の数 (回収されるまで数える)。超えると `Exhausted(ProcessIos)`。
    ios / with_ios: u32;
    /// 参照できる資源の種類数 (待機可能な資源、実体、通信路の端のそれぞれ)。超えると `Exhausted(Holdings)`。
    holdings / with_holdings: u32;
    /// アドレス空間のマッピング数。超えると `Exhausted(Mappings)`。
    mappings / with_mappings: u32;
    /// 実体つきで対応づけているバイト数。超えると `Exhausted(MappedBytes)`。
    mapped_bytes / with_mapped_bytes: u64;
    /// タイマの数。超えると `Exhausted(Timers)`。
    timers / with_timers: u32;
    /// このプロセスが作った実体の長さの合計 (実体が回収されるまで数える。保持を手放しても、他へ渡しても
    /// 作ったプロセスに数える)。超えると `Exhausted(BackingBytes)`。
    backing_bytes / with_backing_bytes: u64;
    /// このプロセスが作った通信路の記憶域の合計 (中身とメッセージの記録、[`crate::ChannelSpec::FRAME_BYTES`]。通信路が回収されるまで数える)。超えると `Exhausted(ChannelBytes)`。
    channel_bytes / with_channel_bytes: u64;
}

/// 数の上限。中の数は読めず、比べられるのは操作の前後の数 ([`Ceiling::refuses`]) だけである。
///
/// 割り当ては使用量より下げてもよく、既にあるものは取り上げない。そのため上限は「操作の後の数」と
/// 比べるのではなく、数を増やす操作にだけ当てる (レビュー cfdfa0a §1.3)。後の数だけと比べる書き方は、
/// 中の数を読めないので書けない。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ceiling(u32);

impl Ceiling {
    /// Kani の証明だけが、任意の上限から作る。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 上限 `limit` @kani(a_ceiling_refuses_only_growth_past_it)
    #[cfg(kani)]
    pub(crate) const fn of(limit: u32) -> Ceiling {
        Ceiling(limit)
    }

    /// 数を `before` から `after` に変える操作を、この上限で拒むか。増やす操作で、後の数が上限を
    /// 超えるときだけ拒む。同じか減らす操作は、上限が今の数より小さくても拒まない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: `after > before` かつ `after` が上限を超えるときだけ真 @test(a_lowered_mapping_quota_refuses_only_growth) @kani(a_ceiling_refuses_only_growth_past_it)
    pub(crate) fn refuses(self, before: usize, after: usize) -> bool {
        after > before && u64::try_from(after).unwrap_or(u64::MAX) > u64::from(self.0)
    }
}

impl Kernel {
    /// プロセスへの割り当てを変える。変える前の値を返す。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が生きていなければ `Stale`/`Foreign`
    /// - 後: 変える前の割り当てを返し、割り当てが `quota` になる。既にあるものは取り上げない @test(a_quota_bounds_one_process_and_leaves_the_others_alone)
    /// - 変える: self.processes
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 以後の操作だけが新しい割り当てで拒まれる @test(a_quota_bounds_one_process_and_leaves_the_others_alone)
    /// - 不変: 割り当ては使用量を変えない @inv(PROC-1)
    pub fn set_quota(&mut self, process: ProcessId, quota: Quota) -> Result<Quota, Error> {
        let entry = self.processes.find_mut(process, &self.lineage)?;
        Ok(core::mem::replace(&mut entry.quota, quota))
    }

    /// プロセスへの割り当て。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が生きていなければ `Stale`/`Foreign`
    /// - 後: いまの割り当て @test(a_quota_bounds_one_process_and_leaves_the_others_alone)
    /// - 順序: なし
    pub fn quota(&self, process: ProcessId) -> Result<Quota, Error> {
        Ok(self.processes.find(process, &self.lineage)?.quota)
    }

    /// `process` が参照できる資源の種類数: 状態全体の上限と、プロセスへの割り当ての小さい方。
    /// 終了していないプロセス。終了を求められたプロセスには、新しい資源も操作も受け付けない。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Stale`/`Foreign`、終了が決まっていれば `Refused(ProcessExiting)` @test(exit_process_waits_for_running_threads_to_stop)
    /// - 後: 生きているプロセスの記録
    pub(crate) fn alive(&self, process: ProcessId) -> Result<&Process, Error> {
        let entry = self.processes.find(process, &self.lineage)?;
        if entry.life != Life::Alive {
            return Err(Error::Refused(Refusal::ProcessExiting));
        }
        Ok(entry)
    }

    /// [`Kernel::alive`] の、書き換えられる版。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `Kernel::alive` と同じ
    /// - 後: 生きているプロセスの記録への書き換えられる参照
    /// - 変える: self.processes
    /// - 失敗: 何も変えない
    /// - 不変: 貸すだけで書き込まない @inv(PROC-1)
    pub(crate) fn alive_mut(&mut self, process: ProcessId) -> Result<&mut Process, Error> {
        self.alive(process)?;
        self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))
    }

    /// # 契約
    /// - 前: なし
    /// - 後: 状態全体の上限と、プロセスの割り当ての小さい方 (プロセスが無ければ状態全体の上限) @test(a_quota_bounds_one_process_and_leaves_the_others_alone)
    pub(crate) fn holdings_limit(&self, process: ProcessId) -> u32 {
        let quota = self.processes.get(process).map_or(u32::MAX, |entry| entry.quota.holdings);
        self.limits.holdings().min(quota)
    }

    /// `process` のアドレス空間のマッピング数: 状態全体の上限と、プロセスへの割り当ての小さい方。
    ///
    /// # 契約
    /// - 前: なし
    /// - 後: 状態全体の上限と、プロセスの割り当ての小さい方 (プロセスが無ければ状態全体の上限) @test(a_quota_bounds_one_process_and_leaves_the_others_alone)
    pub(crate) fn mappings_limit(&self, process: ProcessId) -> Ceiling {
        let quota = self.processes.get(process).map_or(u32::MAX, |entry| entry.quota.mappings);
        Ceiling(self.limits.mappings().min(quota))
    }

    /// プロセスと、その終了時に数が 1 になる資源を作る。資源の数は kome が決める (スレッドの終了の通知と同じ)。
    ///
    /// 終了通知の資源は誰にも保持されていない。待つ側のプロセスが
    /// [`Kernel::retain_object`] で保持する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: 表か `Effect` の席が取れなければ `Exhausted(..)` @test(limits_are_refusals)
    /// - 後: スレッドも保持も無い生きたプロセスと、誰も保持していない、kome が数を決める終了の資源を返す @test(process_is_created_run_exited_and_reclaimed) @test(an_exit_signal_moves_only_with_the_exit)
    /// - 変える: self.processes, self.objects, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 終了の資源の破棄・`ProcessExited`・`ProcessReclaimed` の席を作るときに予約する @test(a_full_effect_queue_refuses_before_accepting)
    /// - 不変: 予約した席は出す `Effect` の数と一致する @inv(FX-1) @inv(PROC-1) @inv(OBJ-1)
    pub fn create_process(&mut self, width: AddrWidth, page: PageSize) -> Result<ProcessCreated, Error> {
        self.processes.reserve()?;
        self.objects.reserve()?;
        // 終了通知の資源の破棄、プロセスの終了、プロセスの回収。
        self.effects.promise(3)?;
        let exit_signal = self.objects.insert_reserved(Object::driven(false))?;
        let process = self.processes.insert_reserved(Process {
            life: Life::Alive,
            quota: Quota::UNLIMITED,
            exit_signal,
            threads: List::new(),
            objects: Holdings::new(),
            backings: Holdings::new(),
            senders: Holdings::new(),
            receivers: Holdings::new(),
            space: Space::new(width, page),
            ios: 0,
            stale_runners: 0,
            charged: Charged::NONE,
        })?;
        Ok((process, exit_signal))
    }

    /// プロセスを終了させる。実行中でないスレッドはここで終了し、実行中のスレッドは
    /// 実行権を返した時点で終了する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Stale`/`Foreign`、既に終了が決まっていれば `Refused(ProcessExiting)` @test(exit_process_waits_for_running_threads_to_stop)
    /// - 後: 終了が決まる。実行中でないスレッドはここで終わり、実行中のスレッドには終了と中断を求める。スレッドが残らなければ資源を手放して `ProcessExited` を出す @test(exit_process_waits_for_running_threads_to_stop) @test(process_exit_releases_holds_and_mappings) @test(process_exit_closes_its_ends)
    /// - 変える: self.processes, self.threads, self.objects, self.ready, self.due, self.effects, self.ios, self.channels, self.channel_bytes, self.backings, self.backing_bytes, self.timers
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 終了は一度だけで、未完了の I/O が終端してから回収する @tla(ProcessExit:ExitsOnce) @tla(ProcessExit:NoReclaimInFlight) @test(process_exit_drains_in_flight_io_before_reclaim)
    /// - 不変: 終了したプロセスは資源を持たない @inv(PROC-1) @inv(OBJ-1) @inv(MEM-1) @inv(IPC-1) @inv(FX-1)
    pub fn exit_process(&mut self, process: ProcessId, code: ExitCode) -> Result<(), Error> {
        let entry = self.alive_mut(process)?;
        entry.life = Life::Exiting(code);
        let mut at = 0usize;
        loop {
            let Some(entry) = self.processes.get(process) else { return Ok(()) };
            let Some(thread) = entry.threads.get(at).copied() else { break };
            let running = {
                let thread = self.threads.get_mut(thread).ok_or(Error::Broken(Invariant::ProcessTree))?;
                match thread.run {
                    Run::Running { .. } => {
                        thread.kill = thread.kill.or(Some(code));
                        true
                    }
                    Run::Ready | Run::Servicing | Run::Blocked(_) => false,
                }
            };
            if running {
                self.interrupt(thread)?;
                at = at.saturating_add(1);
            } else {
                self.exit_thread_now(thread, code)?;
                if self.threads.contains(thread) {
                    return Err(Error::Broken(Invariant::ProcessTree));
                }
            }
        }
        let idle = self
            .processes
            .get(process)
            .is_some_and(|entry| entry.threads.is_empty() && matches!(entry.life, Life::Exiting(_)));
        if idle { self.finish_process(process) } else { Ok(()) }
    }

    /// プロセスの寿命の段階。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Stale`/`Foreign`
    /// - 後: 寿命の段階 @test(process_exit_drains_in_flight_io_before_reclaim)
    /// - 順序: 段階は 生きている → 終了待ち → 終端待ち の順にだけ進む @tla(ProcessExit:ExitFinishes)
    pub fn process_phase(&self, process: ProcessId) -> Result<ProcessPhase, Error> {
        let entry = self.processes.find(process, &self.lineage)?;
        Ok(match entry.life {
            Life::Alive => ProcessPhase::Alive,
            Life::Exiting(_) => ProcessPhase::Exiting,
            Life::Draining(_) => ProcessPhase::Draining,
        })
    }

    /// プロセスに所属するスレッドの数。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Stale`/`Foreign`
    /// - 後: 所属するスレッドの数 @test(exit_process_waits_for_running_threads_to_stop)
    /// - 順序: なし
    pub fn thread_count(&self, process: ProcessId) -> Result<usize, Error> {
        Ok(self.processes.find(process, &self.lineage)?.threads.len())
    }

    /// スレッドがすべて止まったプロセスの資源を手放し、終了を通知する。
    ///
    /// # 契約
    /// - 前: `process` は終了が決まり、スレッドも古い世代の実行も残っていない
    /// - 拒む: そうでなければ `Broken(ProcessTree)`。他は呼んだ関数の `Broken` @test(finishing_a_process_with_threads_is_an_internal_fault)
    /// - 後: タイマ・I/O・保持・実体・通信路の端・アドレス空間を手放し、終了の資源を立て、`ProcessExited` を出して終端待ちになる。未完了の I/O が無ければ回収する @test(process_exit_releases_holds_and_mappings) @test(process_exit_closes_its_ends)
    /// - 変える: self.processes, self.threads, self.objects, self.due, self.effects, self.ios, self.channels, self.channel_bytes, self.backings, self.backing_bytes, self.timers
    /// - 失敗: 何も変えない
    /// - 不変: 終了したプロセスは資源を持たない @inv(PROC-1) @inv(OBJ-1) @inv(MEM-1) @inv(IPC-1) @inv(FX-1)
    pub(crate) fn finish_process(&mut self, process: ProcessId) -> Result<(), Error> {
        let entry = self.processes.get(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        let Life::Exiting(code) = entry.life else { return Err(Error::Broken(Invariant::ProcessTree)) };
        if !entry.threads.is_empty() || entry.stale_runners != 0 {
            return Err(Error::Broken(Invariant::ProcessTree));
        }
        let exit_signal = entry.exit_signal;
        self.drop_timers_of(process)?;
        self.abandon_ios_of(process)?;
        loop {
            let entry = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
            let Some(object) = entry.objects.take_one() else { break };
            self.drop_handle(object)?;
        }
        loop {
            let entry = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
            let Some(backing) = entry.backings.take_one() else { break };
            self.drop_backing_hold(backing)?;
        }
        loop {
            let entry = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
            let Some(channel) = entry.senders.take_one() else { break };
            self.drop_end(channel, End::Send)?;
        }
        loop {
            let entry = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
            let Some(channel) = entry.receivers.take_one() else { break };
            self.drop_end(channel, End::Receive)?;
        }
        self.clear_space(process)?;
        self.raise(exit_signal)?;
        self.unpin(exit_signal)?;
        self.effects.emit(Effect::ProcessExited { process, code })?;
        let entry = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        entry.life = Life::Draining(code);
        self.reclaim_process_if_drained(process)
    }

    /// 未完了 I/O が無くなった `Draining` のプロセスを回収する。
    ///
    /// # 契約
    /// - 前: なし
    /// - 拒む: `process` が無ければ `Broken(ProcessTree)`
    /// - 後: 終端待ちで I/O が無ければ記録を消して `ProcessReclaimed` を出す。そうでなければ何もしない @test(process_exit_drains_in_flight_io_before_reclaim)
    /// - 変える: self.processes, self.effects
    /// - 失敗: 何も変えない
    /// - 不変: 回収するのは I/O が全て終端してから @inv(IO-1) @inv(FX-1)
    pub(crate) fn reclaim_process_if_drained(&mut self, process: ProcessId) -> Result<(), Error> {
        let entry = self.processes.get(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        if !matches!(entry.life, Life::Draining(_)) || entry.ios != 0 {
            return Ok(());
        }
        self.processes.remove(process).ok_or(Error::Broken(Invariant::ProcessTree))?;
        self.effects.emit(Effect::ProcessReclaimed { process })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::Arena;

    #[test]
    fn holdings_notice_a_zero_count_and_a_wrong_order() {
        let mut arena = Arena::<kind::Object, ()>::new(crate::InstanceId::new(1), 8);
        let a = arena.insert(()).unwrap();
        let b = arena.insert(()).unwrap();
        let mut held = Holdings::new();
        assert!(held.is_empty() && held.well_formed());
        held.add(a, 8).unwrap();
        held.add(b, 8).unwrap();
        assert!(!held.is_empty() && held.well_formed());
        let mut zero = held.try_clone().unwrap();
        zero.corrupt_first_count(0);
        assert!(!zero.well_formed());
        // 同じ ID が二度並ぶ (昇順は「より小さい」でなければならない)。
        let mut twice = Holdings::new();
        twice.list.push(Held { id: a, count: 1 }).unwrap();
        twice.list.push(Held { id: a, count: 1 }).unwrap();
        assert!(!twice.well_formed());
        let mut reversed = Holdings::new();
        reversed.list.push(Held { id: b, count: 1 }).unwrap();
        reversed.list.push(Held { id: a, count: 1 }).unwrap();
        assert!(!reversed.well_formed());
    }

    #[test]
    fn holdings_count_and_stay_sorted() {
        let mut arena = Arena::<kind::Object, ()>::new(crate::InstanceId::new(1), 8);
        let a = arena.insert(()).unwrap();
        let b = arena.insert(()).unwrap();
        let mut held = Holdings::new();
        held.add(b, 8).unwrap();
        held.add(a, 8).unwrap();
        held.add(b, 8).unwrap();
        assert!(held.well_formed());
        assert_eq!((held.count_of(a), held.count_of(b)), (1, 2));
        held.sub(b).unwrap();
        held.sub(b).unwrap();
        assert_eq!(held.sub(b), Err(Error::Refused(Refusal::NotHeld)));
        assert_eq!(held.take_one(), Some(a));
        assert!(held.is_empty());
    }

    #[test]
    fn holdings_refuse_to_count_carried_resources_past_zero_or_max() {
        let mut held: Holdings<kind::Object> = Holdings::new();
        assert_eq!(held.landed(), Err(Error::Broken(Invariant::ChannelKept)));
        assert_eq!(held.carried(), 0);
        held.carried = u32::MAX;
        assert_eq!(held.relaunch(), Err(Error::Broken(Invariant::ChannelKept)));
        assert_eq!(held.carried(), u32::MAX);
        held.landed().unwrap();
        held.relaunch().unwrap();
        assert_eq!(held.carried(), u32::MAX);
        // 持っていない資源は送り出せない (送る前に確かめる)。
        let mut arena = Arena::<kind::Object, ()>::new(crate::InstanceId::new(1), 8);
        let absent = arena.insert(()).unwrap();
        assert_eq!(held.can_depart(absent, u32::MAX), Err(Error::Refused(Refusal::NotHeld)));
    }

    #[test]
    fn holdings_limit_counts_kinds_not_references() {
        let mut arena = Arena::<kind::Object, ()>::new(crate::InstanceId::new(1), 8);
        let a = arena.insert(()).unwrap();
        let b = arena.insert(()).unwrap();
        let mut held = Holdings::new();
        // 空の一覧には、書き換える先頭が無い。
        held.corrupt_first_count(0);
        assert!(held.is_empty() && held.well_formed());
        held.add(a, 1).unwrap();
        held.add(a, 1).unwrap();
        assert_eq!(held.add(b, 1), Err(Error::Exhausted(Resource::Holdings)));
        assert_eq!(held.count_of(a), 2);
    }

    #[test]
    fn holdings_take_a_new_kind_only_into_a_reserved_place() {
        let mut arena = Arena::<kind::Object, ()>::new(crate::InstanceId::new(1), 8);
        let ids = [(), (), ()].map(|()| arena.insert(()).unwrap());
        let mut held = Holdings::new();
        // 場所を取っていなければ、確保せずに内部の誤りとして拒み、何も変えない。
        assert_eq!(held.add_new(ids[1]), Err(Error::Broken(Invariant::ObjectRefs)));
        assert!(held.is_empty());
        held.room_for_new(8).unwrap();
        held.add_new(ids[1]).unwrap();
        // 既に持っている種類は、一つ目の参照として入れられない。
        assert_eq!(held.add_new(ids[1]), Err(Error::Broken(Invariant::ObjectRefs)));
        held.room_for_new(8).unwrap();
        held.add_new(ids[0]).unwrap();
        held.room_for_new(8).unwrap();
        held.add_new(ids[2]).unwrap();
        assert!(held.well_formed());
        assert_eq!(ids.map(|id| held.count_of(id)), [1, 1, 1]);
    }
}
