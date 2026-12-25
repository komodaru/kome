//! プロセス間の通信路: 上限つきのメッセージの列と、バイトの流れ。
//!
//! kome が持つのは、容量の決まった入れ物、両端の保持、読める・書けるの通知である。名前つき
//! パイプ、ソケット、ポートといった個々の OS の意味は Personality がこの上に定義する。
//!
//! - **形**: [`ChannelSpec::messages`] は境界を保つ (一度の送信が一度の受信になる)。
//!   [`ChannelSpec::stream`] は境界の無いバイトの流れで、入るぶんだけ受け付ける。
//! - **端**: 送る端と受ける端 ([`End`]) を、プロセスが別々に保持する。送る端の保持が無くなると、
//!   受け手は残りを読み切った後に [`Received::Ended`] を受け取る。受ける端の保持が無くなると、
//!   残っていた中身は捨てられ、送信は [`Sent::NoReceiver`] になる。両方が無くなれば回収する。
//! - **通知**: 通信路は、読めるときに数が 1 になる資源と、書けるときに数が 1 になる資源を持つ。
//!   スレッドは [`Kernel::wait`] でこれを待つ。数は kome が中身から決め、外からは変えられない。
//! - **資源の受け渡し**: メッセージは、待機可能な資源か実体の保持を一つ運べる ([`Parcel`])。
//!   送り手の保持は送信で通信路へ移り、受信で受け手へ移る。運ばれている間、資源は破棄されない。
//!
//! 容量は作るときに確保する。送信と解放は確保しない。

use crate::save::{persist_enum, persist_record};
use crate::error::{Error, Invariant, Refusal, Resource};
use crate::id::{BackingId, ChannelId, ObjectId, ProcessId};
use crate::kernel::Kernel;
use crate::process::{Metered, Sender};
use crate::object::Object;
use crate::store::{Queue, TryClone, plain_try_clone};

/// 通信路の端。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// 送る端。
    Send,
    /// 受ける端。
    Receive,
}

/// 通信路の形。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    /// 境界を保つメッセージの列。
    Messages {
        /// 持てるメッセージの数。
        count: u32,
        /// 一つのメッセージの長さの上限。
        max_len: u32,
    },
    /// 境界の無いバイトの流れ。
    Stream {
        /// 持てるバイト数。
        bytes: u32,
    },
}

/// 通信路の形と容量。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelSpec {
    framing: Framing,
}

/// メッセージの数まで決めた、作りかけの通信路の形。[`Messages::each_up_to`] で長さの上限を決める。
#[must_use = "each_up_to で一つのメッセージの長さの上限を決める"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Messages {
    count: u32,
}

impl Messages {
    /// 一つのメッセージを `max_len` バイトまでにする。
    ///
    /// # 契約
    /// - 後: `count` 個まで、一つ `max_len` バイトまでのメッセージの列の形。`max_len` が 0 なら長さ 0 のメッセージだけの列で、容量は 0 バイト (数と、運ぶ資源だけを伝える) @test(messages_keep_their_boundaries_and_order) @test(a_channel_of_empty_messages_holds_only_their_count)
    #[must_use]
    pub const fn each_up_to(self, max_len: u32) -> ChannelSpec {
        ChannelSpec { framing: Framing::Messages { count: self.count, max_len } }
    }
}

impl ChannelSpec {
    /// 境界を保つメッセージの列。`count` 個まで持つ。数と長さを並べて一度に渡す形にしないのは、
    /// 同じ型の数が二つ並ぶと、取り違えてもコンパイルが通るからである。
    ///
    /// # 契約
    /// - 後: メッセージの数だけを決めた作りかけの形 @test(messages_keep_their_boundaries_and_order)
    pub const fn messages(count: u32) -> Messages {
        Messages { count }
    }

    /// 境界の無いバイトの流れ。`bytes` バイトまで持つ。
    ///
    /// # 契約
    /// - 後: `bytes` バイトまで持つ流れの形 @test(a_stream_takes_what_fits_and_has_no_boundaries)
    #[must_use]
    pub const fn stream(bytes: u32) -> ChannelSpec {
        ChannelSpec { framing: Framing::Stream { bytes } }
    }

    /// 形と容量。
    ///
    /// # 契約
    /// - 後: 作ったときの形と容量 @test(accessors_return_what_was_stored)
    #[must_use]
    pub const fn framing(&self) -> Framing {
        self.framing
    }

    /// `len` バイトの送信のうち、受け付けるバイト数。空きが無ければ `None`。
    ///
    /// `queued` は持っているバイト数、`frames` は持っているメッセージの数。整数だけで決まる。
    /// 受け付けた送信が通信路に収まることは、Kani の `an_admitted_send_fits_the_channel` が示す。
    ///
    /// # 契約
    /// - 拒む: メッセージが `max_len` より長ければ `MessageTooLong`、流れで資源を運ぼうとすれば `ParcelOnStream` @test(a_stream_takes_what_fits_and_has_no_boundaries)
    /// - 後: 受け付けるバイト数。メッセージは全部か `None`、流れは空いているぶん (空きが無ければ `None`)。受け付けたものは容量に収まる @kani(an_admitted_send_fits_the_channel)
    pub(crate) fn admit(self, len: u32, queued: u64, frames: u64, parcel: bool) -> Result<Option<u32>, Refusal> {
        match self.framing {
            Framing::Messages { max_len, .. } if len > max_len => Err(Refusal::MessageTooLong),
            Framing::Messages { count, .. } => Ok((frames < u64::from(count)).then_some(len)),
            Framing::Stream { .. } if parcel => Err(Refusal::ParcelOnStream),
            Framing::Stream { bytes } => {
                let free = u64::from(bytes).saturating_sub(queued);
                Ok((free != 0).then(|| len.min(u32::try_from(free).unwrap_or(u32::MAX))))
            }
        }
    }

    /// メッセージ一通ごとに通信路が持つ記録 (長さと運ぶ資源) のバイト数。メッセージの列は、中身のバイトに
    /// 加えて、数の上限ぶんのこの記録を作るときに確保する。上限 ([`crate::Limits::channel_bytes`]) と
    /// 割り当て ([`crate::Quota::channel_bytes`]) はこの分も数える (レビュー 538391c §S1)。
    pub const FRAME_BYTES: u64 = 48;

    /// 持てるメッセージの数、持てる中身のバイト数、上限と割り当てに数える記憶域のバイト数
    /// (中身のバイト数に、メッセージの数 × [`ChannelSpec::FRAME_BYTES`] を足したもの)。
    ///
    /// # 契約
    /// - 拒む: メッセージの数が 0 か、流れのバイト数が 0 か、合計が `u64` を超えれば `None`。メッセージの長さの上限が 0 (中身 0 バイト) なら拒まない @test(a_channel_of_empty_messages_holds_only_their_count)
    /// - 後: 持てるメッセージの数、持てる中身のバイト数、記憶域のバイト数。記憶域はメッセージの記録を含むので、長さ 0 のメッセージでも数の分だけ増える @test(channels_are_bounded_by_the_limits) @test(the_frame_records_of_a_channel_count_against_its_limits)
    pub(crate) fn sizes(self) -> Option<(u32, u64, u64)> {
        match self.framing {
            Framing::Messages { count, max_len } if count != 0 => {
                let capacity = u64::from(count).checked_mul(u64::from(max_len))?;
                let records = u64::from(count).checked_mul(ChannelSpec::FRAME_BYTES)?;
                Some((count, capacity, capacity.checked_add(records)?))
            }
            Framing::Stream { bytes } if bytes != 0 => Some((0, u64::from(bytes), u64::from(bytes))),
            Framing::Messages { .. } | Framing::Stream { .. } => None,
        }
    }
}

/// メッセージが運ぶ資源の保持。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parcel {
    /// 待機可能な資源の保持。
    Object(ObjectId),
    /// 実体の保持 (共有メモリの受け渡し)。
    Backing(BackingId),
}

/// 通信路を作ったときに返すもの。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelCreated {
    channel: ChannelId,
    readable: ObjectId,
    writable: ObjectId,
}

impl ChannelCreated {
    /// 通信路。
    ///
    /// # 契約
    /// - 後: 作った通信路 @test(messages_keep_their_boundaries_and_order)
    #[must_use]
    pub const fn channel(&self) -> ChannelId {
        self.channel
    }

    /// 読めるとき (中身がある、または送る端が無い) に数が 1 になる資源。
    ///
    /// # 契約
    /// - 後: 読めるときに数が 1 になる資源 @test(readers_and_writers_wait_on_the_channel)
    #[must_use]
    pub const fn readable(&self) -> ObjectId {
        self.readable
    }

    /// 書けるとき (空きがある、または受ける端が無い) に数が 1 になる資源。
    ///
    /// # 契約
    /// - 後: 書けるときに数が 1 になる資源 @test(readers_and_writers_wait_on_the_channel)
    #[must_use]
    pub const fn writable(&self) -> ObjectId {
        self.writable
    }
}

/// 送信の結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// このバイト数を受け付けた。メッセージは全部、流れは入ったぶん。
    Accepted(u64),
    /// 空きが無い。何も変えていない。
    Full,
    /// 受ける端が無い。何も変えていない。
    NoReceiver,
}

/// 受信の結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Received {
    /// バッファの先頭へこのバイト数を書いた。メッセージが資源を運んでいれば、その保持は受け手へ移った。
    Data {
        /// 書いたバイト数。
        bytes: u64,
        /// 受け取った資源の保持。
        parcel: Option<Parcel>,
    },
    /// 中身が無い。送る端はまだある。
    Empty,
    /// 中身が無く、送る端も無い。これ以上は届かない。
    Ended,
}

/// 通信路が運んでいる資源と、それを送ったプロセス。送ったプロセスの保持の上限に、届くか
/// 捨てられるまで数える (自前レビュー 538391c S2)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Carried {
    pub(crate) parcel: Parcel,
    pub(crate) sender: ProcessId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) len: u32,
    pub(crate) carried: Option<Carried>,
}

// 一通の記録の大きさを、上限に数える値と一致させる (型を変えたら数える値も見直す)。
const _: () = assert!(core::mem::size_of::<Frame>() == 48 && ChannelSpec::FRAME_BYTES == 48);

plain_try_clone!(Frame, u8);

impl TryClone for Channel {
    /// # 契約
    /// - 拒む: 中身を写す容量が取れなければ `Exhausted(..)`
    /// - 後: 等しい写し @test(a_restored_state_carries_the_channel_content)
    fn try_clone(&self) -> Result<Channel, Error> {
        let Channel { spec, owner, capacity, footprint, bytes, frames, senders, receivers, readable, writable } = self;
        Ok(Channel {
            spec: *spec,
            owner: *owner,
            capacity: *capacity,
            footprint: *footprint,
            bytes: bytes.try_clone()?,
            frames: frames.try_clone()?,
            senders: *senders,
            receivers: *receivers,
            readable: *readable,
            writable: *writable,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Channel {
    spec: ChannelSpec,
    /// 作ったプロセス。容量は、回収されるまでこのプロセスの割り当て ([`crate::Quota::channel_bytes`]) に数える。
    pub(crate) owner: ProcessId,
    /// 持てる中身のバイト数。
    pub(crate) capacity: u64,
    /// 上限と割り当てに数える記憶域のバイト数 (中身とメッセージの記録。[`ChannelSpec::sizes`])。
    pub(crate) footprint: u64,
    pub(crate) bytes: Queue<u8>,
    /// メッセージの列でだけ使う。メッセージごとの長さと、運んでいる資源。
    pub(crate) frames: Queue<Frame>,
    /// 送る端の保持の合計。
    pub(crate) senders: u32,
    /// 受ける端の保持の合計。
    pub(crate) receivers: u32,
    pub(crate) readable: ObjectId,
    pub(crate) writable: ObjectId,
}

impl Channel {
    /// # 契約
    /// - 後: 持っているバイト数
    fn queued(&self) -> u64 {
        u64::try_from(self.bytes.len()).unwrap_or(u64::MAX)
    }

    /// 次に受け取るメッセージの長さ (流れでは持っているバイト数)。中身が無ければ `None`。
    ///
    /// # 契約
    /// - 拒む: 中身が無ければ `None`
    /// - 後: 先頭のメッセージの長さ (流れでは持っているバイト数) @test(messages_keep_their_boundaries_and_order)
    fn next_len(&self) -> Option<u64> {
        match self.frames.get(0) {
            Some(frame) => Some(u64::from(frame.len)),
            None => Some(self.queued()).filter(|queued| *queued != 0),
        }
    }

    /// 読み込んだ通信路の容量と記憶域の量を、形式の指定から入れ直し、記憶域を確保する。
    ///
    /// # 契約
    /// - 拒む: 指定が通信路を作れない値なら `Refused(BadChannelSpec)`、確保できなければ `Exhausted(HostMemory)`
    /// - 後: 容量と記憶域の量は、指定から作ったときと同じ
    /// - 変える: self.capacity, self.footprint, self.bytes, self.frames
    /// - 失敗: 変えうる self.capacity, self.footprint, self.bytes, self.frames — 読み込みは失敗した `Kernel` を捨てる
    pub(crate) fn size_from_spec(&mut self) -> Result<(), Error> {
        let (frames, capacity, footprint) = self.spec.sizes().ok_or(Error::Refused(Refusal::BadChannelSpec))?;
        self.capacity = capacity;
        self.footprint = footprint;
        let bytes = usize::try_from(capacity).map_err(|_| Error::Exhausted(Resource::HostMemory))?;
        self.bytes.reserve_total(bytes)?;
        let frames = usize::try_from(frames).map_err(|_| Error::Exhausted(Resource::HostMemory))?;
        self.frames.reserve_total(frames)
    }

    /// 持てるメッセージの数 (流れでは 0)。
    ///
    /// # 契約
    /// - 後: 持てるメッセージの数 (流れでは 0)
    pub(crate) fn frame_limit(&self) -> usize {
        match self.spec.framing {
            Framing::Messages { count, .. } => usize::try_from(count).unwrap_or(usize::MAX),
            Framing::Stream { .. } => 0,
        }
    }

    /// # 契約
    /// - 後: メッセージか、流れのバイトがあるときちょうど真
    pub(crate) fn has_content(&self) -> bool {
        match self.spec.framing {
            Framing::Messages { .. } => !self.frames.is_empty(),
            Framing::Stream { .. } => !self.bytes.is_empty(),
        }
    }

    /// # 契約
    /// - 後: メッセージの数か、流れのバイト数が上限より少ないときちょうど真
    pub(crate) fn has_room(&self) -> bool {
        match self.spec.framing {
            Framing::Messages { .. } => self.frames.len() < self.frame_limit(),
            Framing::Stream { .. } => self.queued() < self.capacity,
        }
    }

    /// 読めるか (中身がある、または送る端が無い)。
    ///
    /// # 契約
    /// - 後: 中身があるか送る端が無いときちょうど真 @test(a_closed_end_is_seen_by_the_other_side)
    pub(crate) fn readable_now(&self) -> bool {
        self.has_content() || self.senders == 0
    }

    /// 書けるか (空きがある、または受ける端が無い)。
    ///
    /// # 契約
    /// - 後: 空きがあるか受ける端が無いときちょうど真 @test(a_closed_end_is_seen_by_the_other_side)
    pub(crate) fn writable_now(&self) -> bool {
        self.has_room() || self.receivers == 0
    }

    /// メッセージの長さの合計が、持っているバイト数と一致するか (流れでは列が空であること)。
    ///
    /// # 契約
    /// - 後: メッセージの長さの合計が持っているバイト数と一致し、どれも上限以下 (流れでは列が空) のときちょうど真 @test(audit_detects_a_channel_out_of_step)
    pub(crate) fn framed(&self) -> bool {
        let total = self.frames.iter().map(|frame| u64::from(frame.len)).fold(0u64, u64::saturating_add);
        match self.spec.framing {
            Framing::Messages { max_len, .. } => {
                total == self.queued() && self.frames.iter().all(|frame| frame.len <= max_len)
            }
            Framing::Stream { .. } => self.frames.is_empty(),
        }
    }

    /// 長さの記録を書き換える。検査が違反を検出できることを確かめる試験のための入口。
    #[cfg(test)]
    pub(crate) fn corrupt_senders(&mut self, senders: u32) {
        self.senders = senders;
    }
}

impl Kernel {
    /// 通信路を作る。`process` が送る端と受ける端を一つずつ保持する。
    ///
    /// 読める・書けるの通知の資源は誰にも保持されていない。通信路がある間は破棄されない。
    /// 通知を待つプロセスと、通信路より長く使うプロセスは [`Kernel::retain_object`] で保持する
    /// (保持していない資源を名指した待機は `Refused(NotHeld)`)。
    ///
    /// # 契約
    /// - 拒む: メッセージの数が 0 か、流れのバイト数が 0 なら `Refused(BadChannelSpec)` (メッセージの長さの上限が 0 の列は受け付ける @test(a_channel_of_empty_messages_holds_only_their_count))。記憶域 (中身とメッセージの記録、`ChannelSpec::sizes`) の合計が上限を超えれば `Exhausted(ChannelBytes)` @test(the_frame_records_of_a_channel_count_against_its_limits)。`process` が生きていなければ `Stale`/`Foreign`、終了中なら `Refused`。`process` が作った回収されていない通信路の記憶域の合計が割り当てを超えれば `Exhausted(ChannelBytes)` @test(a_quota_bounds_the_timers_and_bytes_a_process_creates)。保持の割り当て・表・容量・`Effect` の席が取れなければ `Exhausted(..)` @test(channels_are_bounded_by_the_limits)
    /// - 後: 空の通信路と、読めない・書ける状態の通知の資源を返す。`process` が両端を一つずつ保持する。容量はここで全て確保する @test(messages_keep_their_boundaries_and_order) @test(readers_and_writers_wait_on_the_channel)
    /// - 変える: self.channels, self.channel_bytes, self.objects, self.processes, self.effects
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 両端の保持が無くなるまで通信路と通知の資源は残る @test(a_closed_end_is_seen_by_the_other_side)
    /// - 不変: 中身は容量に収まり、端の保持と通知は中身と一致する @inv(IPC-1) @inv(OBJ-1) @inv(FX-1)
    pub fn create_channel(&mut self, process: ProcessId, spec: ChannelSpec) -> Result<ChannelCreated, Error> {
        let (count, capacity, footprint) = spec.sizes().ok_or(Error::Refused(Refusal::BadChannelSpec))?;
        let total = self
            .channel_bytes
            .checked_add(footprint)
            .filter(|total| *total <= self.limits.channel_bytes())
            .ok_or(Error::Exhausted(Resource::ChannelBytes))?;
        let ceiling = self.ceiling(process, Metered::Holdings);
        let before = self.alive(process)?.charged.channel_bytes;
        let charged = before.checked_add(footprint).ok_or(Error::Exhausted(Resource::ChannelBytes))?;
        self.ceiling(process, Metered::ChannelBytes).admit(before, charged, Resource::ChannelBytes)?;
        let owner = self.alive_mut(process)?;
        owner.senders.room_for_new(ceiling)?;
        owner.receivers.room_for_new(ceiling)?;
        self.channels.reserve()?;
        self.objects.reserve_many(2)?;
        let mut bytes = Queue::new();
        bytes.reserve_total(usize::try_from(capacity).map_err(|_| Error::Exhausted(Resource::HostMemory))?)?;
        let mut frames = Queue::new();
        frames.reserve_total(usize::try_from(count).map_err(|_| Error::Exhausted(Resource::HostMemory))?)?;
        // 通知の資源二つの破棄。
        self.effects.promise(2)?;
        let readable = self.objects.insert_reserved(Object::driven(false))?;
        let writable = self.objects.insert_reserved(Object::driven(true))?;
        let channel = self.channels.insert_reserved(Channel {
            spec,
            owner: process,
            capacity,
            footprint,
            bytes,
            frames,
            senders: 1,
            receivers: 1,
            readable,
            writable,
        })?;
        let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ChannelKept))?;
        owner.senders.add_new(channel)?;
        owner.receivers.add_new(channel)?;
        owner.charged.channel_bytes = charged;
        self.channel_bytes = total;
        Ok(ChannelCreated { channel, readable, writable })
    }

    /// `process` の、`end` の保持を一つ増やす。保持が無くなった端は増やせない。
    ///
    /// # 契約
    /// - 拒む: `channel` か `process` が生きていなければ `Stale`/`Foreign`、終了中なら `Refused`。その端の保持が無くなっていれば `Refused(EndClosed)`、数が溢れれば `Refused(HoldOverflow)`。割り当てが尽きれば `Exhausted(..)` @test(a_closed_end_is_seen_by_the_other_side)
    /// - 後: `process` と通信路の、その端の保持が一つずつ増える @test(a_closed_end_is_seen_by_the_other_side)
    /// - 変える: self.channels, self.processes
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 一度閉じた端は開き直さない @test(a_closed_end_is_seen_by_the_other_side)
    /// - 不変: 端の保持の数は保持者の数と一致する @inv(IPC-1)
    pub fn retain_channel(&mut self, process: ProcessId, channel: ChannelId, end: End) -> Result<(), Error> {
        let ceiling = self.ceiling(process, Metered::Holdings);
        let entry = self.channels.find(channel, &self.lineage)?;
        let held = match end {
            End::Send => entry.senders,
            End::Receive => entry.receivers,
        };
        if held == 0 {
            return Err(Error::Refused(Refusal::EndClosed));
        }
        let held = held.checked_add(1).ok_or(Error::Refused(Refusal::HoldOverflow))?;
        let owner = self.alive_mut(process)?;
        match end {
            End::Send => owner.senders.add(channel, ceiling)?,
            End::Receive => owner.receivers.add(channel, ceiling)?,
        }
        let entry = self.channels.get_mut(channel).ok_or(Error::Broken(Invariant::ChannelKept))?;
        match end {
            End::Send => entry.senders = held,
            End::Receive => entry.receivers = held,
        }
        Ok(())
    }

    /// `process` の、`end` の保持を一つ減らす。
    ///
    /// # 契約
    /// - 拒む: `channel` か `process` が生きていなければ `Stale`/`Foreign`、その端を保持していなければ `Refused(NotHeld)`
    /// - 後: その端の保持が一つ減る。受ける端が無くなれば中身と運ばれていた保持を捨て、両端が無くなれば通信路を回収する @test(a_channel_without_receivers_drops_its_content) @test(a_carried_backing_is_released_when_nobody_can_receive_it)
    /// - 変える: self.processes, self.channels, self.channel_bytes, self.objects, self.threads, self.due, self.effects, self.backings, self.backing_bytes, self.timers
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: 送る端が無くなった後、受け手は残りを読み切ってから `Ended` を受け取る @test(a_closed_end_is_seen_by_the_other_side)
    /// - 不変: 端の保持・運ばれている保持・通知は中身と一致する @inv(IPC-1) @inv(OBJ-1) @inv(MEM-1) @inv(WAIT-2)
    pub fn release_channel(&mut self, process: ProcessId, channel: ChannelId, end: End) -> Result<(), Error> {
        self.channels.find(channel, &self.lineage)?;
        let owner = self.processes.find_mut(process, &self.lineage)?;
        match end {
            End::Send => owner.senders.sub(channel)?,
            End::Receive => owner.receivers.sub(channel)?,
        }
        self.drop_end(channel, end)
    }

    /// `bytes` を送る。`process` は送る端を保持していなければならない。
    ///
    /// メッセージの列では、全部を受け付けるか、何も受け付けない。`parcel` があれば、`process` の
    /// その資源の保持が一つ、メッセージへ移る。流れでは、空いているぶんだけ受け付ける。
    ///
    /// # 契約
    /// - 拒む: `channel` か `process` が生きていなければ `Stale`/`Foreign`。送る端か運ぶ資源を保持していなければ `Refused(NotHeld)` @test(only_a_holder_may_name_a_resource)。長すぎれば `Refused(MessageTooLong)`、流れで資源を運べば `Refused(ParcelOnStream)`。運ぶ資源の固定が溢れれば `Exhausted(Pins)` @test(a_stream_takes_what_fits_and_has_no_boundaries) @test(a_message_carries_a_hold_from_sender_to_receiver)
    /// - 後: 受ける端が無ければ `NoReceiver`、空きが無ければ `Full` で、どちらも何も変えない。そうでなければメッセージは全部、流れは入るぶんを受け付けて数を返し、運ぶ保持を通信路へ移し、通知を中身に合わせる @test(messages_keep_their_boundaries_and_order) @test(a_stream_takes_what_fits_and_has_no_boundaries) @test(a_message_carries_a_hold_from_sender_to_receiver)
    /// - 変える: self.channels, self.processes, self.objects, self.threads, self.due, self.effects, self.backings, self.backing_bytes, self.timers
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame
    /// - 順序: メッセージは送った順に受け取られ、読める・書けるの通知は二つとも新しい値にしてから待機を判定する @test(messages_keep_their_boundaries_and_order) @tla(ChannelWait:Truthful) @test(waiting_for_both_ends_never_mixes_old_and_new_levels)
    /// - 不変: 中身は容量に収まり、通知は中身と一致する。確保しない @inv(IPC-1) @inv(WAIT-2) @inv(OBJ-1)
    pub fn send(
        &mut self,
        process: ProcessId,
        channel: ChannelId,
        bytes: &[u8],
        parcel: Option<Parcel>,
    ) -> Result<Sent, Error> {
        let entry = self.channels.find(channel, &self.lineage)?;
        let owner = self.processes.find(process, &self.lineage)?;
        if owner.senders.count_of(channel) == 0 {
            return Err(Error::Refused(Refusal::NotHeld));
        }
        let len = u32::try_from(bytes.len()).map_err(|_| Error::Refused(Refusal::MessageTooLong))?;
        let frames = u64::try_from(entry.frames.len()).unwrap_or(u64::MAX);
        let admitted = entry.spec.admit(len, entry.queued(), frames, parcel.is_some()).map_err(Error::Refused)?;
        if let Some(parcel) = parcel {
            self.parcel_sendable(process, parcel)?;
        }
        if entry.receivers == 0 {
            return Ok(Sent::NoReceiver);
        }
        let Some(take) = admitted else { return Ok(Sent::Full) };
        let framed = matches!(entry.spec.framing, Framing::Messages { .. });
        // ここから下は確定。
        if let Some(parcel) = parcel {
            self.parcel_depart(process, parcel)?;
        }
        let part = usize::try_from(take).ok().and_then(|take| bytes.get(..take));
        let part = part.ok_or(Error::Broken(Invariant::ChannelKept))?;
        let entry = self.channels.get_mut(channel).ok_or(Error::Broken(Invariant::ChannelKept))?;
        entry.bytes.extend_within(part).map_err(|()| Error::Broken(Invariant::ChannelKept))?;
        if framed {
            let frame = Frame { len: take, carried: parcel.map(|parcel| Carried { parcel, sender: process }) };
            entry.frames.push_back_within(frame).map_err(|_| Error::Broken(Invariant::ChannelKept))?;
        }
        self.sync_channel(channel)?;
        Ok(Sent::Accepted(u64::from(take)))
    }

    /// 中身を `buffer` の先頭へ受け取る。`process` は受ける端を保持していなければならない。
    ///
    /// メッセージの列では、先頭の一つを丸ごと受け取る。`buffer` が足りなければ、何も変えずに
    /// 拒否する (長さは [`Kernel::next_message_len`] で分かる)。流れでは、`buffer` に入るぶんを受け取る。
    ///
    /// # 契約
    /// - 拒む: `channel` か `process` が生きていなければ `Stale`/`Foreign`。受ける端を保持していなければ `Refused(NotHeld)`。先頭のメッセージが `buffer` に入らなければ `Refused(BufferTooSmall)`。運ばれた保持を受け取れなければ (割り当て・数の溢れ・終了中) その拒否 @test(messages_keep_their_boundaries_and_order) @test(a_message_carries_a_hold_from_sender_to_receiver)
    /// - 後: 中身が無ければ `Empty` か (送る端が無ければ) `Ended`。そうでなければ先頭のメッセージか入るぶんのバイトを `buffer` の先頭へ写して取り除き、運ばれた保持を受け手へ移し、通知を中身に合わせる @test(messages_keep_their_boundaries_and_order) @test(a_stream_takes_what_fits_and_has_no_boundaries) @test(a_message_carries_a_hold_from_sender_to_receiver)
    /// - 変える: buffer, self.channels, self.processes, self.objects, self.threads, self.due, self.effects, self.backings, self.timers
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence) @frame @rollback(a_carried_resource_counts_against_the_holdings_of_its_sender)
    /// - 順序: メッセージは送った順に一度ずつ受け取られる @test(messages_keep_their_boundaries_and_order) @tla(ChannelWait:NoLostWake)
    /// - 不変: 通知は中身と一致する @inv(IPC-1) @inv(WAIT-2) @inv(OBJ-1)
    pub fn receive(&mut self, process: ProcessId, channel: ChannelId, buffer: &mut [u8]) -> Result<Received, Error> {
        let entry = self.channels.find(channel, &self.lineage)?;
        let owner = self.processes.find(process, &self.lineage)?;
        if owner.receivers.count_of(channel) == 0 {
            return Err(Error::Refused(Refusal::NotHeld));
        }
        if !entry.has_content() {
            return Ok(if entry.senders == 0 { Received::Ended } else { Received::Empty });
        }
        let (room, carried) = match entry.frames.get(0).copied() {
            Some(frame) => {
                let len = usize::try_from(frame.len).map_err(|_| Error::Broken(Invariant::ChannelKept))?;
                (buffer.get_mut(..len).ok_or(Error::Refused(Refusal::BufferTooSmall))?, frame.carried)
            }
            None => (buffer, None),
        };
        if let Some(carried) = carried {
            // 受け手の保持を増やす。失敗したら何も変えていない。
            self.parcel_arrive(process, carried)?;
        }
        let parcel = carried.map(|carried| carried.parcel);
        let entry = self.channels.get_mut(channel).ok_or(Error::Broken(Invariant::ChannelKept))?;
        let _ = entry.frames.pop_front();
        let bytes = u64::try_from(entry.bytes.drain_into(room)).unwrap_or(u64::MAX);
        self.sync_channel(channel)?;
        Ok(Received::Data { bytes, parcel })
    }

    /// 通信路が持っているバイト数。読むだけでも、名指したプロセスがどちらかの端を保持している通信路に限る
    /// (自前レビュー e1d5472 §S2)。
    ///
    /// # 契約
    /// - 拒む: `channel` が生きていなければ `Stale`/`Foreign`、`process` が生きていなければ `Stale`/`Foreign`、`process` がどちらの端も保持していなければ `Refused(NotHeld)` @test(reading_a_resource_needs_a_hold_like_naming_it)
    /// - 後: 持っているバイト数 @test(a_stream_takes_what_fits_and_has_no_boundaries)
    /// - 順序: なし
    pub fn channel_queued(&self, process: ProcessId, channel: ChannelId) -> Result<u64, Error> {
        let entry = self.channels.find(channel, &self.lineage)?;
        self.processes.find(process, &self.lineage)?.require_end(channel)?;
        Ok(entry.queued())
    }

    /// 次に受け取るメッセージの長さ。中身が無ければ `None`。流れでは、持っているバイト数。読むだけでも、
    /// 名指したプロセスが受ける端を保持している通信路に限る (自前レビュー e1d5472 §S2)。
    ///
    /// # 契約
    /// - 拒む: `channel` が生きていなければ `Stale`/`Foreign`、`process` が生きていなければ `Stale`/`Foreign`、`process` が受ける端を保持していなければ `Refused(NotHeld)` @test(reading_a_resource_needs_a_hold_like_naming_it)
    /// - 後: 先頭のメッセージの長さ (流れでは持っているバイト数)。中身が無ければ `None` @test(messages_keep_their_boundaries_and_order)
    /// - 順序: なし
    pub fn next_message_len(&self, process: ProcessId, channel: ChannelId) -> Result<Option<u64>, Error> {
        let entry = self.channels.find(channel, &self.lineage)?;
        self.processes.find(process, &self.lineage)?.receivers.require(channel)?;
        Ok(entry.next_len())
    }

    /// 通信路が持っているバイト数と、次に受け取るメッセージの長さ。保持を確かめない ([`crate::Observe`] と
    /// kome の中の試験だけが使う)。
    ///
    /// # 契約
    /// - 拒む: `channel` が生きていなければ `Stale`/`Foreign`
    /// - 後: 持っているバイト数と、先頭のメッセージの長さ (流れでは持っているバイト数。中身が無ければ `None`) @test(reading_a_resource_needs_a_hold_like_naming_it)
    /// - 順序: なし
    pub(crate) fn queued_unheld(&self, channel: ChannelId) -> Result<(u64, Option<u64>), Error> {
        let entry = self.channels.find(channel, &self.lineage)?;
        Ok((entry.queued(), entry.next_len()))
    }

    /// 端の保持を一つ外す。プロセス側の記録は呼び出し側が既に減らしている。確保しない。
    ///
    /// # 契約
    /// - 前: プロセス側の保持の記録は呼んだ側が減らしてある
    /// - 拒む: 通信路が無いか端の保持が 0 なら `Broken(ChannelKept)`。他は呼んだ関数の `Broken`
    /// - 後: その端の保持が一つ減る。受ける端が無ければ中身と運ばれていた保持を捨てる。どの場合も通知を中身と残った端に合わせて待機を確定し、その後で両端が無ければ通信路を回収して通知の資源の固定を外す。確保しない @test(a_channel_without_receivers_drops_its_content) @test(process_exit_closes_its_ends) @test(the_last_close_leaves_retained_notifications_at_their_final_levels) @tla(ChannelWait:LevelsMatch)
    /// - 変える: self.channels, self.channel_bytes, self.objects, self.threads, self.due, self.effects, self.backings, self.backing_bytes, self.processes, self.timers
    /// - 失敗: 何も変えない
    /// - 不変: 端の保持の数は保持者の数と一致する @inv(IPC-1) @inv(OBJ-1) @inv(MEM-1)
    pub(crate) fn drop_end(&mut self, channel: ChannelId, end: End) -> Result<(), Error> {
        let entry = self.channels.get_mut(channel).ok_or(Error::Broken(Invariant::ChannelKept))?;
        let held = match end {
            End::Send => &mut entry.senders,
            End::Receive => &mut entry.receivers,
        };
        *held = held.checked_sub(1).ok_or(Error::Broken(Invariant::ChannelKept))?;
        if entry.receivers == 0 {
            // 受け取る者がいない中身は捨てる。運んでいた資源の保持も手放す。
            entry.bytes.clear();
            loop {
                let entry = self.channels.get_mut(channel).ok_or(Error::Broken(Invariant::ChannelKept))?;
                let Some(frame) = entry.frames.pop_front() else { break };
                if let Some(carried) = frame.carried {
                    self.parcel_drop(carried)?;
                }
            }
        }
        // 最後の端を外したときも通知を最後の状態へ合わせる。通知の資源は通信路より長く保持されうる。
        self.sync_channel(channel)?;
        let entry = self.channels.get(channel).ok_or(Error::Broken(Invariant::ChannelKept))?;
        if entry.senders != 0 || entry.receivers != 0 {
            return Ok(());
        }
        let (readable, writable, footprint, maker) = (entry.readable, entry.writable, entry.footprint, entry.owner);
        self.channels.remove(channel).ok_or(Error::Broken(Invariant::ChannelKept))?;
        self.channel_bytes = self.channel_bytes.checked_sub(footprint).ok_or(Error::Broken(Invariant::ChannelKept))?;
        if let Some(maker) = self.processes.get_mut(maker) {
            maker.charged.channel_bytes = maker.charged.channel_bytes.checked_sub(footprint).ok_or(Error::Broken(Invariant::ChannelKept))?;
        }
        self.unpin(readable)?;
        self.unpin(writable)
    }

    /// 通知の資源の数を中身に合わせ、成立した待機を確定する。
    ///
    /// 読める通知と書ける通知は、中身の一つの変化で同時に変わる。だから、二つの数を両方とも
    /// 新しい値にしてから、待機を判定する。片方を書いた所で判定すると、両方を待つ待機が、新しい
    /// 「読める」と古い「書ける」の組で成立してしまう。
    ///
    /// # 契約
    /// - 拒む: 通信路か通知の資源が無ければ `Broken(ChannelKept)`。他は呼んだ関数の `Broken`
    /// - 後: 二つの通知の数をどちらも中身に合わせてから、変わった資源の待機を確定する @test(waiting_for_both_ends_never_mixes_old_and_new_levels) @tla(ChannelWait:LevelsMatch)
    /// - 変える: self.objects, self.threads, self.due, self.effects, self.timers
    /// - 失敗: 何も変えない
    /// - 不変: 通知は中身と一致し、成立した待機を残さない @inv(IPC-1) @inv(WAIT-2)
    fn sync_channel(&mut self, channel: ChannelId) -> Result<(), Error> {
        let entry = self.channels.get(channel).ok_or(Error::Broken(Invariant::ChannelKept))?;
        let levels = [(entry.readable, entry.readable_now()), (entry.writable, entry.writable_now())];
        let mut changed = [false; 2];
        for ((object, on), changed) in levels.into_iter().zip(&mut changed) {
            let entry = self.objects.get(object).ok_or(Error::Broken(Invariant::ChannelKept))?;
            let next = u64::from(on);
            *changed = entry.count() != next;
            if *changed {
                self.set_count(object, next)?;
            }
        }
        for ((object, _), changed) in levels.into_iter().zip(changed) {
            if changed {
                self.settle(object)?;
            }
        }
        Ok(())
    }

    /// `process` が `parcel` を送り出せるか。受理前の検査。
    ///
    /// # 契約
    /// - 拒む: `process` か資源が生きていなければ `Stale`/`Foreign`。固定の数が溢れれば `Exhausted(Pins)`。保持していなければ `Refused(NotHeld)` @test(a_message_carries_a_hold_from_sender_to_receiver)
    /// - 後: `parcel_depart` が失敗せずに保持を移せる
    fn parcel_sendable(&self, process: ProcessId, parcel: Parcel) -> Result<(), Error> {
        let ceiling = self.ceiling(process, Metered::Holdings);
        let owner = self.processes.find(process, &self.lineage)?;
        match parcel {
            Parcel::Object(object) => {
                self.can_pin(process, object, 1)?;
                owner.objects.can_depart(object, ceiling)
            }
            Parcel::Backing(backing) => {
                let entry = self.backings.find(backing, &self.lineage)?;
                owner.backings.require(backing)?;
                entry.transit.checked_add(1).ok_or(Error::Exhausted(Resource::Pins))?;
                owner.backings.can_depart(backing, ceiling)
            }
        }
    }

    /// `process` の保持を一つ、運ばれている状態へ移す。[`Kernel::parcel_sendable`] で確かめた後に呼ぶ。
    ///
    /// # 契約
    /// - 前: `parcel_sendable` が成功した
    /// - 拒む: 記録が食い違えば `Broken(ChannelKept)`。他は呼んだ関数の `Broken`
    /// - 後: `process` の保持が一つ減り、運ばれている状態の固定が一つ増える @test(a_message_carries_a_hold_from_sender_to_receiver)
    /// - 変える: self.processes, self.objects, self.effects, self.backings, self.backing_bytes
    /// - 失敗: 何も変えない
    /// - 不変: 運ばれている資源は破棄されない @inv(OBJ-1) @inv(MEM-1) @inv(IPC-1)
    fn parcel_depart(&mut self, process: ProcessId, parcel: Parcel) -> Result<(), Error> {
        match parcel {
            Parcel::Object(object) => {
                self.pin(object)?;
                let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ChannelKept))?;
                owner.objects.depart(object).map_err(|_| Error::Broken(Invariant::ChannelKept))?;
                self.drop_handle(object)
            }
            Parcel::Backing(backing) => {
                let entry = self.backings.get_mut(backing).ok_or(Error::Broken(Invariant::ChannelKept))?;
                entry.transit = entry.transit.checked_add(1).ok_or(Error::Broken(Invariant::ChannelKept))?;
                let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ChannelKept))?;
                owner.backings.depart(backing).map_err(|_| Error::Broken(Invariant::ChannelKept))?;
                self.drop_backing_hold(backing)
            }
        }
    }

    /// 運ばれている保持を `process` へ渡す。失敗したら何も変えない。
    ///
    /// # 契約
    /// - 前: `parcel` は通信路が運んでいる保持
    /// - 拒む: 数が溢れれば `Refused(HoldOverflow)`。`process` が生きていなければ `Stale`/`Foreign`、終了中なら `Refused`。割り当てが尽きれば `Exhausted(..)`。記録が食い違えば `Broken(ChannelKept)` @test(a_message_carries_a_hold_from_sender_to_receiver)
    /// - 後: 運ばれている固定が外れ、`process` の保持が一つ増える @test(a_message_carries_a_hold_from_sender_to_receiver)
    /// - 変える: self.processes, self.objects, self.effects, self.backings
    /// - 失敗: 何も変えない @rollback(a_carried_resource_counts_against_the_holdings_of_its_sender)
    /// - 不変: 運ばれている保持の数は通信路の中身と一致する @inv(OBJ-1) @inv(MEM-1) @inv(IPC-1)
    fn parcel_arrive(&mut self, process: ProcessId, carried: Carried) -> Result<(), Error> {
        let ceiling = self.ceiling(process, Metered::Holdings);
        self.alive(process)?;
        // 送り手が受け手自身なら、運ばれている数を減らすのと保持を増やすのを一つの判定で行う (全体では和が
        // 増えないことがある。レビュー 3d324ba §1)。他のプロセスなら、受け手が受け取った後で送り手の数を減らす
        // (減らせることを先に確かめる)。
        let sender = if carried.sender == process { Sender::Myself } else { Sender::Other };
        if sender == Sender::Other {
            self.parcel_can_land(carried)?;
        }
        match carried.parcel {
            Parcel::Object(object) => {
                let handles = self.objects.get(object).ok_or(Error::Broken(Invariant::ChannelKept))?.handles;
                let handles = handles.checked_add(1).ok_or(Error::Refused(Refusal::HoldOverflow))?;
                let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ChannelKept))?;
                owner.objects.arrive(object, ceiling, sender)?;
                self.objects.get_mut(object).ok_or(Error::Broken(Invariant::ChannelKept))?.handles = handles;
                self.unpin(object)?;
            }
            Parcel::Backing(backing) => {
                let entry = self.backings.get(backing).ok_or(Error::Broken(Invariant::ChannelKept))?;
                let holds = entry.holds.checked_add(1).ok_or(Error::Refused(Refusal::HoldOverflow))?;
                let transit = entry.transit.checked_sub(1).ok_or(Error::Broken(Invariant::ChannelKept))?;
                let owner = self.processes.get_mut(process).ok_or(Error::Broken(Invariant::ChannelKept))?;
                owner.backings.arrive(backing, ceiling, sender)?;
                let entry = self.backings.get_mut(backing).ok_or(Error::Broken(Invariant::ChannelKept))?;
                entry.holds = holds;
                entry.transit = transit;
            }
        }
        match sender {
            Sender::Myself => Ok(()),
            Sender::Other => self.parcel_landed(carried),
        }
    }

    /// 送ったプロセスが表に残っていれば、その運ばれている数を一つ減らせるか ([`Kernel::parcel_landed`] の前の検査)。
    ///
    /// # 契約
    /// - 前: `carried` は通信路が運んでいる資源
    /// - 拒む: 送ったプロセスの運ばれている数が 0 なら `Broken(ChannelKept)`
    /// - 後: 同じ `carried` の `parcel_landed` が失敗しない
    fn parcel_can_land(&self, carried: Carried) -> Result<(), Error> {
        let Some(sender) = self.processes.get(carried.sender) else { return Ok(()) };
        match carried.parcel {
            Parcel::Object(_) => sender.objects.can_land(),
            Parcel::Backing(_) => sender.backings.can_land(),
        }
    }

    /// 運ばれていた資源が届いたか捨てられたので、送ったプロセスが表に残っていれば、その運ばれている数を一つ減らす。
    ///
    /// # 契約
    /// - 前: `carried` は通信路が運んでいる資源
    /// - 拒む: 送ったプロセスの運ばれている数が 0 なら `Broken(ChannelKept)` で、何も変えない
    /// - 後: 送ったプロセスが表にあれば、その種類の運ばれている数が一つ減る。表に無ければ何もしない @test(a_carried_resource_counts_against_the_holdings_of_its_sender)
    /// - 変える: self.processes
    /// - 失敗: 何も変えない @rollback(holdings_refuse_to_count_carried_resources_past_zero_or_max)
    /// - 不変: 運ばれている数は通信路の中身と一致する @inv(IPC-1)
    fn parcel_landed(&mut self, carried: Carried) -> Result<(), Error> {
        let Some(sender) = self.processes.get_mut(carried.sender) else { return Ok(()) };
        match carried.parcel {
            Parcel::Object(_) => sender.objects.landed(),
            Parcel::Backing(_) => sender.backings.landed(),
        }
    }

    /// 運ばれている保持を、誰にも渡さずに手放す。確保しない。
    ///
    /// # 契約
    /// - 前: `parcel` は捨てる中身が運んでいた保持
    /// - 拒む: 記録が食い違えば `Broken(ChannelKept)`。他は呼んだ関数の `Broken`
    /// - 後: 運ばれている固定が外れ、誰も使わなくなった資源は破棄される。確保しない @test(a_carried_backing_is_released_when_nobody_can_receive_it)
    /// - 変える: self.objects, self.effects, self.backings, self.backing_bytes, self.processes
    /// - 失敗: 何も変えない
    /// - 不変: 使用中の資源を破棄しない @inv(OBJ-1) @inv(MEM-1)
    fn parcel_drop(&mut self, carried: Carried) -> Result<(), Error> {
        self.parcel_landed(carried)?;
        match carried.parcel {
            Parcel::Object(object) => self.unpin(object),
            Parcel::Backing(backing) => {
                let entry = self.backings.get_mut(backing).ok_or(Error::Broken(Invariant::ChannelKept))?;
                entry.transit = entry.transit.checked_sub(1).ok_or(Error::Broken(Invariant::ChannelKept))?;
                self.reclaim_backing_if_unused(backing)
            }
        }
    }
}

persist_record!(ChannelSpec { 1 => framing });
persist_enum!(Framing { 1 => Messages { 1 => count as count, 2 => max_len as max_len }, 2 => Stream { 1 => bytes as bytes } });
persist_record!(Channel { 1 => spec, 2 => owner, 3 => bytes, 4 => frames, 5 => readable, 6 => writable } derived { capacity: 0, footprint: 0, senders: 0, receivers: 0 });
persist_record!(Frame { 1 => len, 2 => carried });
persist_record!(Carried { 1 => parcel, 2 => sender });
persist_enum!(Parcel { 1 => Object { 1 => 0 as object }, 2 => Backing { 1 => 0 as backing } });
