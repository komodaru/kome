//! プロセス: 所属するスレッド、参照、アドレス空間、寿命、終了処理。
//!
//! 実行形式、DLL、起動環境は Personality が持つ。kome のプロセスは資源の所有者である。
//!
//! 寿命は三段階ある。`Alive` から、終了要求または最後のスレッドの終了で `Exiting` に
//! 入る。実行中のスレッドが実行権を返し終えると、タイマ・I/O・参照・アドレス空間を
//! 手放して `Draining` になり、終了を通知する。ホストの応答を待つ I/O がすべて終端
//! したとき、プロセスの記録を回収する。

use crate::save::{LoadError, Persist, Restore, Writer, persist_enum, persist_newtype, persist_record, record};
use crate::addr::{AddrWidth, PageSize};
use crate::effect::Effect;
use crate::error::{Error, Invariant, Refusal, Resource};
use crate::id::{ChannelId, Id, Kind, ObjectId, ProcessId, ThreadId, kind};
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
    /// - 後: 数値が `value` の終了コード @test(process_is_created_run_exited_and_reclaimed)
    #[must_use]
    pub const fn new(value: u64) -> ExitCode {
        ExitCode(value)
    }

    /// 終了コードの数値。
    ///
    /// # 契約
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
    /// - 拒む: なし
    /// - 後: 等しい写し
    fn try_clone(&self) -> Result<Held<K>, Error> {
        Ok(Held { id: self.id, count: self.count })
    }
}

impl<K: Kind> TryClone for Holdings<K> {
    /// # 契約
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

/// 受け取る参照を送ったのが、受け取るプロセス自身か。自身なら、その運ばれている数を受け取りと同時に減らす。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sender {
    /// 受け取るプロセス自身が送った。
    Myself,
    /// 他のプロセスが送ったか、運ばれていた参照ではない。
    Other,
}

impl<K: Kind> Holdings<K> {
    /// # 契約
    /// - 後: 空の一覧。確保しない @test(holdings_notice_a_zero_count_and_a_wrong_order)
    pub(crate) const fn new() -> Holdings<K> {
        Holdings { list: List::new(), carried: 0 }
    }

    /// 上限に数える量: 一覧の種類数と、運ばれている資源の数の和。
    ///
    /// # 契約
    /// - 後: 種類数と運ばれている数の和 (溢れれば `u64::MAX`) @test(a_carried_resource_counts_against_the_holdings_of_its_sender)
    pub(crate) fn used(&self) -> u64 {
        u64::try_from(self.list.len()).unwrap_or(u64::MAX).saturating_add(u64::from(self.carried))
    }

    /// # 契約
    /// - 前: 一覧は ID の昇順
    /// - 拒む: `id` が無ければ、順を保って入れる位置を `Err` で返す
    /// - 後: `id` の位置 @test(holdings_count_and_stay_sorted)
    fn find(&self, id: Id<K>) -> Result<usize, usize> {
        self.list.as_slice().binary_search_by(|held| held.id.cmp(&id))
    }

    /// 新しい種類の参照を一つ追加できることを保証する。種類数が一つ増える操作なので、増えた後の数が
    /// 上限を超えれば拒む。
    ///
    /// # 契約
    /// - 拒む: 種類数と運ばれている数の和が一つ増えて `ceiling` を超えるか、一つ分の容量が取れなければ `Exhausted(..)` @test(holdings_limit_counts_kinds_not_references)
    /// - 後: 新しい種類を一つ確保なしで入れられる。中身は変えない
    /// - 変える: self.list @capacity
    /// - 失敗: 何も変えない
    pub(crate) fn room_for_new(&mut self, ceiling: Ceiling) -> Result<(), Error> {
        let before = self.used();
        ceiling.admit(before, before.saturating_add(1), Resource::Holdings)?;
        self.list.reserve(1)
    }

    /// 参照を一つ増やす。失敗したら何も変えない。
    ///
    /// # 契約
    /// - 拒む: 数が `u32` を超えれば `Refused(HoldOverflow)`、新しい種類が `ceiling` を超えるか容量が取れなければ `Exhausted(Holdings)` @test(holdings_limit_counts_kinds_not_references)
    /// - 後: `id` の数が一つ増え、一覧は ID の昇順のまま @test(holdings_count_and_stay_sorted)
    /// - 変える: self.list, self.carried
    /// - 失敗: 何も変えない @test(holdings_limit_counts_kinds_not_references)
    pub(crate) fn add(&mut self, id: Id<K>, ceiling: Ceiling) -> Result<(), Error> {
        self.arrive(id, ceiling, Sender::Other)
    }

    /// 運ばれていた参照 (送り手が `sender`) を一つ受け取る。送り手が自分なら、運ばれている数を一つ減らし、
    /// その一つ分と合わせて判定する。上限と比べるのは、公開操作の全体の前後の数 (種類数と運ばれている数の
    /// 和) で、増えないなら上限が今の数より小さくても拒まない (レビュー 3d324ba §1)。割り当てによる拒否と、
    /// 新しい種類を入れる場所の確保は別で、増えなくても場所は確保する。失敗したら何も変えない。
    ///
    /// # 契約
    /// - 拒む: 数が `u32` を超えれば `Refused(HoldOverflow)`。送り手が自分で運ばれている数が 0 なら `Broken(ChannelKept)`。全体の前後で和が増え、後の和が `ceiling` を超えれば `Exhausted(Holdings)`。新しい種類の場所が取れなければ `Exhausted(HostMemory)` @test(a_lowered_holdings_quota_refuses_only_growth_of_the_whole_operation) @test(holdings_limit_counts_kinds_not_references)
    /// - 後: `id` の数が一つ増え、送り手が自分なら運ばれている数が一つ減る。一覧は ID の昇順のまま @test(a_lowered_holdings_quota_refuses_only_growth_of_the_whole_operation)
    /// - 変える: self.list, self.carried
    /// - 失敗: 何も変えない @test(a_lowered_holdings_quota_refuses_only_growth_of_the_whole_operation)
    pub(crate) fn arrive(&mut self, id: Id<K>, ceiling: Ceiling, sender: Sender) -> Result<(), Error> {
        let carried = match sender {
            Sender::Myself => self.carried.checked_sub(1).ok_or(Error::Broken(Invariant::ChannelKept))?,
            Sender::Other => self.carried,
        };
        let before = self.used();
        match self.find(id) {
            Ok(at) => {
                // 種類は増えない。運ばれている数が減るか同じなので、和は増えない。
                let held = self.list.get_mut(at).ok_or(Error::Broken(Invariant::ObjectRefs))?;
                held.count = held.count.checked_add(1).ok_or(Error::Refused(Refusal::HoldOverflow))?;
            }
            Err(at) => {
                let after = wide(self.list.len()).saturating_add(1).saturating_add(u64::from(carried));
                ceiling.admit(before, after, Resource::Holdings)?;
                self.list.insert(at, Held { id, count: 1 }, Invariant::ObjectRefs)?;
            }
        }
        self.carried = carried;
        Ok(())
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

    /// 参照を一つ、通信路で運ばれる状態へ移せるか。受理前の検査。送る操作の全体の前後で、種類数と運ばれて
    /// いる数の和を比べる。最後の一つを送れば種類が一つ減り運ばれている数が一つ増えるので、和は変わらず、
    /// 上限が今の和より小さくても拒まない (レビュー 3d324ba §1)。
    ///
    /// # 契約
    /// - 拒む: `id` を持っていなければ `Refused(NotHeld)`。運ばれている数が溢れるか、和が増えて後の和が `ceiling` を超えれば `Exhausted(Holdings)` @test(a_carried_resource_counts_against_the_holdings_of_its_sender) @test(a_lowered_holdings_quota_refuses_only_growth_of_the_whole_operation)
    /// - 後: [`Holdings::depart`] が同じ `id` で失敗しない
    pub(crate) fn can_depart(&self, id: Id<K>, ceiling: Ceiling) -> Result<(), Error> {
        let count = self.count_of(id);
        if count == 0 {
            return Err(Error::Refused(Refusal::NotHeld));
        }
        let carried = self.carried.checked_add(1).ok_or(Error::Exhausted(Resource::Holdings))?;
        let kinds = if count == 1 { self.list.len().saturating_sub(1) } else { self.list.len() };
        ceiling.admit(self.used(), wide(kinds).saturating_add(u64::from(carried)), Resource::Holdings)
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
    /// - 拒む: 運ばれている数が 0 なら `Broken(ChannelKept)` で、何も変えない
    /// - 後: 運ばれている数が一つ減る @test(a_carried_resource_counts_against_the_holdings_of_its_sender)
    /// - 変える: self.carried
    /// - 失敗: 何も変えない
    pub(crate) fn landed(&mut self) -> Result<(), Error> {
        self.carried = self.carried.checked_sub(1).ok_or(Error::Broken(Invariant::ChannelKept))?;
        Ok(())
    }

    /// 運ばれている数を一つ減らせるか ([`Holdings::landed`] の前の検査)。
    ///
    /// # 契約
    /// - 拒む: 運ばれている数が 0 なら `Broken(ChannelKept)` @test(holdings_refuse_to_count_carried_resources_past_zero_or_max)
    /// - 後: `landed` が失敗しない
    pub(crate) fn can_land(&self) -> Result<(), Error> {
        if self.carried == 0 { Err(Error::Broken(Invariant::ChannelKept)) } else { Ok(()) }
    }

    /// 運ばれている数を書き換える。検査が違反を検出できることを確かめる試験のための入口。
    #[cfg(test)]
    pub(crate) fn corrupt_carried(&mut self, carried: u32) {
        self.carried = carried;
    }

    /// # 契約
    /// - 後: このプロセスが送って、通信路が運んでいる資源の数 @test(a_carried_resource_counts_against_the_holdings_of_its_sender)
    pub(crate) const fn carried(&self) -> u32 {
        self.carried
    }

    /// 参照を一つ取り出して記録から消す。終了処理で使う。
    ///
    /// # 契約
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
    /// - 後: `id` の数。持っていなければ 0 @test(holdings_count_and_stay_sorted)
    pub(crate) fn count_of(&self, id: Id<K>) -> u32 {
        self.find(id).ok().and_then(|at| self.list.get(at)).map_or(0, |held| held.count)
    }

    /// `id` を一つ以上持っていることを確かめる。持っていなければ `Refused(NotHeld)`。資源を名指す操作が、
    /// 名指したプロセスの保持を確かめるのに使う (レビュー 38ccff8 §7.3)。
    ///
    /// # 契約
    /// - 拒む: 持っていなければ `Refused(NotHeld)` @test(only_a_holder_may_name_a_resource)
    /// - 後: `id` を一つ以上持っている
    pub(crate) fn require(&self, id: Id<K>) -> Result<(), Error> {
        if self.count_of(id) == 0 { Err(Error::Refused(Refusal::NotHeld)) } else { Ok(()) }
    }

    /// # 契約
    /// - 後: 何も持っていないときちょうど真 @test(holdings_count_and_stay_sorted)
    pub(crate) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// # 契約
    /// - 後: 保持している ID を昇順に返す
    pub(crate) fn ids(&self) -> impl Iterator<Item = Id<K>> {
        self.list.iter().map(|held| held.id)
    }

    /// 読み込みが、通信路の中身から数え直した値を入れる。
    ///
    /// # 契約
    /// - 後: 運ばれている数は `carried`
    /// - 変える: self.carried
    pub(crate) fn set_carried(&mut self, carried: u32) {
        self.carried = carried;
    }

    /// 昇順で、数が 0 の項目が無いか。
    ///
    /// # 契約
    /// - 後: ID が狭義の昇順で、数が 0 の項目が無いときちょうど真 @test(holdings_notice_a_zero_count_and_a_wrong_order)
    pub(crate) fn well_formed(&self) -> bool {
        let list = self.list.as_slice();
        list.iter().all(|held| held.count > 0) && list.iter().zip(list.iter().skip(1)).all(|(a, b)| a.id < b.id)
    }
}

impl TryClone for Process {
    /// # 契約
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
    /// 割り当て。読むのは [`Kernel::ceiling`] だけで、比べ方は [`Ceiling::refuses`] の一つになる (レビュー 3d324ba §1)。
    quota: Quota,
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

impl Process {
    /// 通信路のどちらかの端を保持しているか。
    ///
    /// # 契約
    /// - 拒む: どちらの端も保持していなければ `Refused(NotHeld)` @test(reading_a_resource_needs_a_hold_like_naming_it)
    /// - 後: どちらかの端を保持している
    pub(crate) fn require_end(&self, channel: ChannelId) -> Result<(), Error> {
        if self.senders.count_of(channel) == 0 {
            self.receivers.require(channel)?;
        }
        Ok(())
    }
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
    ($($(#[$doc:meta])* $number:literal => $name:ident / $with:ident : $ty:ty;)*) => {
        /// 一つのプロセスへの割り当て。[`crate::Limits`] が状態全体の上限を決め、これは
        /// その中で一つのプロセスが使える量を決める。効くのは、二つのうち小さい方である。
        ///
        /// 割り当てを今の使用量より小さくしても、既にあるものは取り上げない。それ以上
        /// 増やす操作を、状態を変えずに `Exhausted` で拒否する。
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct Quota {
            $($name: $ty,)*
        }

        persist_record!(Quota { $($number => $name),* });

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
    1 => threads / with_threads: u32;
    /// I/O 要求の数 (回収されるまで数える)。超えると `Exhausted(ProcessIos)`。
    2 => ios / with_ios: u32;
    /// 参照できる資源の種類数 (待機可能な資源、実体、通信路の端のそれぞれ)。超えると `Exhausted(Holdings)`。
    3 => holdings / with_holdings: u32;
    /// アドレス空間のマッピング数。超えると `Exhausted(Mappings)`。
    4 => mappings / with_mappings: u32;
    /// 実体つきで対応づけているバイト数。超えると `Exhausted(MappedBytes)`。
    5 => mapped_bytes / with_mapped_bytes: u64;
    /// タイマの数。超えると `Exhausted(Timers)`。
    6 => timers / with_timers: u32;
    /// このプロセスが作った実体の長さの合計 (実体が回収されるまで数える。保持を手放しても、他へ渡しても
    /// 作ったプロセスに数える)。超えると `Exhausted(BackingBytes)`。
    7 => backing_bytes / with_backing_bytes: u64;
    /// このプロセスが作った通信路の記憶域の合計 (中身とメッセージの記録、[`crate::ChannelSpec::FRAME_BYTES`]。通信路が回収されるまで数える)。超えると `Exhausted(ChannelBytes)`。
    8 => channel_bytes / with_channel_bytes: u64;
}

/// 数の上限。中の数は読めず、比べられるのは公開操作の前後の数 ([`Ceiling::refuses`]) だけである。
///
/// 割り当ては使用量より下げてもよく、既にあるものは取り上げない。そのため上限は「操作の後の数」と
/// 比べるのではなく、数を増やす操作にだけ当てる (レビュー cfdfa0a §1.3)。後の数だけと比べる書き方は、
/// 中の数を読めないので書けない。前と後は、公開操作の全体 (受理を確かめる前と、全てを変えた後) の数で
/// ある。操作の途中の数で判定すると、全体では増えない操作を拒む (レビュー 3d324ba §1)。
///
/// 割り当て ([`Quota`]) は、プロセスの記録の外からは [`Kernel::ceiling`] を通してだけ読める。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ceiling(u64);

impl Ceiling {
    /// 上限なし。検査が違反を検出できることを確かめる試験が、壊した状態を作るのに使う。
    #[cfg(test)]
    pub(crate) const UNBOUNDED: Ceiling = Ceiling(u64::MAX);

    /// Kani の証明だけが、任意の上限から作る。
    ///
    /// # 契約
    /// - 後: 上限 `limit` @kani(a_ceiling_refuses_only_growth_past_it)
    #[cfg(kani)]
    pub(crate) const fn of(limit: u64) -> Ceiling {
        Ceiling(limit)
    }

    /// 数を `before` から `after` に変える操作を、この上限で拒むか。増やす操作で、後の数が上限を
    /// 超えるときだけ拒む。同じか減らす操作は、上限が今の数より小さくても拒まない。
    ///
    /// # 契約
    /// - 後: `after > before` かつ `after` が上限を超えるときだけ真 @test(a_lowered_mapping_quota_refuses_only_growth) @kani(a_ceiling_refuses_only_growth_past_it)
    pub(crate) fn refuses(self, before: u64, after: u64) -> bool {
        after > before && after > self.0
    }

    /// [`Ceiling::refuses`] が真なら `Exhausted(over)`。
    ///
    /// # 契約
    /// - 拒む: `after > before` かつ `after` が上限を超えれば `Exhausted(over)` @test(a_lowered_quota_refuses_only_operations_that_grow_the_count)
    /// - 後: 拒まなければ `Ok`
    pub(crate) fn admit(self, before: u64, after: u64, over: Resource) -> Result<(), Error> {
        if self.refuses(before, after) { Err(Error::Exhausted(over)) } else { Ok(()) }
    }
}

/// 数の幅を揃える (`usize` は 64 ビットを超えない機械でだけ動かすが、超えても上へ丸めて比べる)。
///
/// # 契約
/// - 後: `count` を `u64` で表した値。表せなければ `u64::MAX` @test(a_lowered_quota_refuses_only_operations_that_grow_the_count)
pub(crate) fn wide(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

/// 割り当てで縛る量。[`Kernel::ceiling`] が、その量の上限を作る。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Metered {
    /// スレッドの数。
    Threads,
    /// I/O 要求の数。
    Ios,
    /// 参照できる資源の種類数 (送ってまだ届いていない資源を含む)。状態全体の上限とも比べる。
    Holdings,
    /// アドレス空間のマッピング数。状態全体の上限とも比べる。
    Mappings,
    /// 実体つきで対応づけているバイト数。
    MappedBytes,
    /// 作ったタイマの数。
    Timers,
    /// 作った実体の長さの合計。
    BackingBytes,
    /// 作った通信路の記憶域の合計。
    ChannelBytes,
}

impl Kernel {
    /// プロセスへの割り当てを変える。変える前の値を返す。
    ///
    /// # 契約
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
    /// - 拒む: `Kernel::alive` と同じ
    /// - 後: 生きているプロセスの記録への書き換えられる参照
    /// - 変える: self.processes
    /// - 失敗: 何も変えない
    /// - 不変: 貸すだけで書き込まない @inv(PROC-1)
    pub(crate) fn alive_mut(&mut self, process: ProcessId) -> Result<&mut Process, Error> {
        self.alive(process)?;
        self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ProcessTree))
    }

    /// `process` の量 `what` の上限。保持の種類数とマッピング数は、状態全体の上限とプロセスへの割り当ての
    /// 小さい方。他は割り当て (状態全体の上限は、全体の量と別に比べる)。プロセスが無ければ割り当ては無い
    /// として扱う。割り当てを読むのはここだけで、比べ方は [`Ceiling::refuses`] の一つだけになる。
    ///
    /// # 契約
    /// - 後: `what` の上限 (保持の種類数とマッピング数は、状態全体の上限との小さい方) @test(a_quota_bounds_one_process_and_leaves_the_others_alone) @test(a_lowered_quota_refuses_only_operations_that_grow_the_count)
    pub(crate) fn ceiling(&self, process: ProcessId, what: Metered) -> Ceiling {
        let quota = self.processes.get(process).map_or(Quota::UNLIMITED, |entry| entry.quota);
        let limit = match what {
            Metered::Threads => u64::from(quota.threads),
            Metered::Ios => u64::from(quota.ios),
            Metered::Holdings => u64::from(self.limits.holdings().min(quota.holdings)),
            Metered::Mappings => u64::from(self.limits.mappings().min(quota.mappings)),
            Metered::MappedBytes => quota.mapped_bytes,
            Metered::Timers => u64::from(quota.timers),
            Metered::BackingBytes => quota.backing_bytes,
            Metered::ChannelBytes => quota.channel_bytes,
        };
        Ceiling(limit)
    }

    /// プロセスと、その終了時に数が 1 になる資源を作る。資源の数は kome が決める (スレッドの終了の通知と同じ)。
    ///
    /// 終了通知の資源は誰にも保持されていない。待つ側のプロセスが
    /// [`Kernel::retain_object`] で保持する。
    ///
    /// # 契約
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

persist_newtype!(ExitCode(u64));
persist_enum!(Life { 1 => Alive {}, 2 => Exiting { 1 => 0 as code }, 3 => Draining { 1 => 0 as code } });
persist_record!(Process { 1 => life, 2 => quota, 3 => exit_signal, 4 => threads, 5 => objects, 6 => backings, 7 => senders, 8 => receivers, 9 => space } derived { ios: 0, stale_runners: 0, charged: Charged::NONE });

impl<K: Kind> Persist for Held<K> {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        let Held { id, count } = self;
        out.field(1, id)?;
        out.field(2, count)
    }
}

impl<K: Kind> Restore for Held<K> {
    fn load(input: &[u8]) -> Result<Held<K>, LoadError> {
        let [id, count] = record(input, [1, 2])?;
        Ok(Held { id: Restore::load(id)?, count: Restore::load(count)? })
    }
}

/// 運ばれている数は通信路の中身から数え直す。
impl<K: Kind> Persist for Holdings<K> {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        let Holdings { list, carried: _ } = self;
        list.save(out)
    }
}

impl<K: Kind> Restore for Holdings<K> {
    fn load(input: &[u8]) -> Result<Holdings<K>, LoadError> {
        Ok(Holdings { list: Restore::load(input)?, carried: 0 })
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
        held.add(a, Ceiling(8)).unwrap();
        held.add(b, Ceiling(8)).unwrap();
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
        held.add(b, Ceiling(8)).unwrap();
        held.add(a, Ceiling(8)).unwrap();
        held.add(b, Ceiling(8)).unwrap();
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
        assert_eq!(held.can_land(), Err(Error::Broken(Invariant::ChannelKept)));
        let mut arena = Arena::<kind::Object, ()>::new(crate::InstanceId::new(1), 8);
        let absent = arena.insert(()).unwrap();
        // 自分が送った資源を、運ばれている数が 0 のまま受け取ることはない (内部の食い違い)。何も変えない。
        assert_eq!(held.arrive(absent, Ceiling(u64::MAX), Sender::Myself), Err(Error::Broken(Invariant::ChannelKept)));
        assert!(held.is_empty() && held.carried() == 0);
        held.carried = u32::MAX;
        held.can_land().unwrap();
        // 持っていない資源は送り出せない (送る前に確かめる)。
        assert_eq!(held.can_depart(absent, Ceiling(u64::MAX)), Err(Error::Refused(Refusal::NotHeld)));
        // 運ばれている数が溢れるなら送り出せない。
        held.add(absent, Ceiling(u64::MAX)).unwrap();
        assert_eq!(held.can_depart(absent, Ceiling(u64::MAX)), Err(Error::Exhausted(Resource::Holdings)));
        held.landed().unwrap();
        assert_eq!(held.carried(), u32::MAX - 1);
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
        held.add(a, Ceiling(1)).unwrap();
        held.add(a, Ceiling(1)).unwrap();
        assert_eq!(held.add(b, Ceiling(1)), Err(Error::Exhausted(Resource::Holdings)));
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
        held.room_for_new(Ceiling(8)).unwrap();
        held.add_new(ids[1]).unwrap();
        // 既に持っている種類は、一つ目の参照として入れられない。
        assert_eq!(held.add_new(ids[1]), Err(Error::Broken(Invariant::ObjectRefs)));
        held.room_for_new(Ceiling(8)).unwrap();
        held.add_new(ids[0]).unwrap();
        held.room_for_new(Ceiling(8)).unwrap();
        held.add_new(ids[2]).unwrap();
        assert!(held.well_formed());
        assert_eq!(ids.map(|id| held.count_of(id)), [1, 1, 1]);
    }

    /// 一覧の種類数 `kinds` (最初の `kinds` 個の ID を、`twice` なら最初の一つを二つ) と運ばれている数
    /// `carried` を持つ保持。
    fn holdings_of(ids: &[Id<kind::Object>], kinds: usize, carried: u32, twice: bool) -> Holdings<kind::Object> {
        let mut held = Holdings::new();
        for id in ids.iter().take(kinds) {
            held.add(*id, Ceiling(u64::MAX)).unwrap();
        }
        if twice && kinds > 0 && let Some(first) = ids.first() {
            held.add(*first, Ceiling(u64::MAX)).unwrap();
        }
        held.carried = carried;
        held
    }

    /// 割り当てを下げても、操作の全体で種類数と運ばれている数の和が増えなければ拒まない。増えて上限を超えれば
    /// 拒み、何も変えない (レビュー 3d324ba §1)。送り出し・自分が送ったものの受け取り・他から受け取りの全ての
    /// 形を、種類数・運ばれている数・上限の組み合わせで、和の前後から決めた答えと比べる。
    #[test]
    fn a_lowered_holdings_quota_refuses_only_growth_of_the_whole_operation() {
        let mut arena = Arena::<kind::Object, ()>::new(crate::InstanceId::new(1), 8);
        let ids = [(), (), (), ()].map(|()| arena.insert(()).unwrap());
        let mut seen = [false; 4];
        for kinds in 0..=3usize {
            for carried in 0..=2u32 {
                for limit in 0..=6u64 {
                    for twice in [false, true] {
                        let before = wide(kinds).saturating_add(u64::from(carried));
                        let refused = |after: u64| after > before && after > limit;
                        // 送り出す: 最後の一つなら和は変わらない、二つ以上持つなら一つ増える。
                        if let Some(first) = ids.first().filter(|_| kinds > 0) {
                            let held = holdings_of(&ids, kinds, carried, twice);
                            let after = if twice { before.saturating_add(1) } else { before };
                            let got = held.can_depart(*first, Ceiling(limit));
                            assert_eq!(got.is_err(), refused(after), "送り出し {kinds} {carried} {limit} {twice}");
                            if got.is_ok() && !twice && before > limit {
                                seen[0] = true;
                            }
                        }
                        // 受け取る: 持っている種類か新しい種類か、送り手が自分か他か。
                        for (new, sender) in [(false, Sender::Myself), (true, Sender::Myself), (false, Sender::Other), (true, Sender::Other)] {
                            if (sender == Sender::Myself && carried == 0) || (!new && kinds == 0) || (new && kinds == ids.len()) {
                                continue;
                            }
                            let mut held = holdings_of(&ids, kinds, carried, twice);
                            let copy = held.try_clone().unwrap();
                            let id = if new { ids[kinds] } else { ids[0] };
                            let after = before.saturating_add(u64::from(new)).saturating_sub(u64::from(sender == Sender::Myself));
                            match held.arrive(id, Ceiling(limit), sender) {
                                Err(error) => {
                                    assert!(refused(after), "受け取り {kinds} {carried} {limit} {new} {sender:?}: {error:?}");
                                    assert_eq!(error, Error::Exhausted(Resource::Holdings));
                                    assert_eq!(held, copy, "拒んだ受け取りが保持を変えた");
                                }
                                Ok(()) => {
                                    assert!(!refused(after), "受け取り {kinds} {carried} {limit} {new} {sender:?} を受理した");
                                    assert_eq!(held.used(), after);
                                    assert_eq!(held.count_of(id), copy.count_of(id).saturating_add(1));
                                    assert!(held.well_formed());
                                    if before > limit {
                                        seen[if sender == Sender::Myself { 1 } else { 2 }] = true;
                                    }
                                    if refused(before.saturating_add(1)) && new && sender == Sender::Myself {
                                        seen[3] = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // 上限より多く使っている所で、増えない送り出し・受け取りを受理した (空回りしていない)。
        assert_eq!(seen, [true; 4]);
    }
}
