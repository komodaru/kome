//! 状態の書き出しと読み込み (どこでも保存)。
//!
//! [`Kernel::save`] は `Kernel` の状態をバイト列にし、[`Kernel::load`] はそれを別の実行インスタンスの
//! `Kernel` にする。バイト列はホストの OS、CPU、ポインタの幅、バイトの順に依らない。形式は
//! `docs/save.md` にある。
//!
//! 書き出すのは、他から数え直せない値だけである。参照の数、バイト数の合計、予約した `Effect` の席、
//! ヒープの中の位置は、読み込みが状態から数え直す。kome が数え方を変えても、前の版の保存は読める。
//!
//! 版をまたぐ約束は三つある。欄には番号があり、番号は使い回さない。欄の名前や順番を変えても番号は
//! 変えない。前の版が書いた保存 (`testdata/save/`) は、後の版が読めることを試験が確かめる。

use crate::audit::Violation;
use crate::effect::{Effect, Effects};
use crate::error::{Error, Refusal, Resource};
use crate::id::{Arena, BackingId, IoId, Lineage, SavedArena};
use crate::kernel::{DueEntry, InstanceId, Kernel};
use crate::limits::Limits;
use crate::runq::Waiting;
use crate::store::{List, Queue};
use crate::time::Instant;
use crate::timer::Timekeeper;

/// 保存の先頭の印。
const MAGIC: &[u8] = b"kome";
/// 形式の版。欄の足し引きでは変えない。値の並べ方そのものを変えるときだけ変える。
const FORMAT: u64 = 1;

/// [`Kernel::save`] が書いた保存。
#[derive(Debug, PartialEq, Eq)]
pub struct Saved {
    bytes: List<u8>,
}

impl Saved {
    /// 保存のバイト列。ホストはこの列をそのまま置き、[`Kernel::load`] に渡す。
    ///
    /// # 契約
    /// - 後: 書いた順の全てのバイト @test(saves_of_every_released_format_still_load)
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

/// 読み込みを拒んだ理由。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadError {
    /// 保存の形をしていない。
    Malformed,
    /// この版が知らない形式、欄、種類がある (後の版が書いた保存)。
    Newer,
    /// 形は読めたが、状態が不変条件を満たさない。
    Inconsistent(Violation),
    /// 読み込み先が使えないか、記憶域を確保できない。
    Kernel(Error),
}

impl From<Error> for LoadError {
    fn from(error: Error) -> LoadError {
        LoadError::Kernel(error)
    }
}

impl From<Violation> for LoadError {
    fn from(violation: Violation) -> LoadError {
        LoadError::Inconsistent(violation)
    }
}

/// 保存の中の一つの値。
pub(crate) trait Persist {
    /// 値を `out` の末尾に書く。
    ///
    /// # 契約
    /// - 拒む: 記憶域を確保できなければ `Exhausted(HostMemory)`、保存できない状態なら `Broken`
    /// - 後: `load` が同じ値を返すバイト列を足す
    /// - 変える: out
    /// - 失敗: 変えうる out — 途中まで書いた `out` は呼んだ側が捨てる
    fn save(&self, out: &mut Writer) -> Result<(), Error>;
}

/// [`Persist::save`] が書いたバイト列から作り直せる値。
pub(crate) trait Restore: Sized {
    /// `input` の全体を一つの値として読む。
    ///
    /// # 契約
    /// - 拒む: 形が違えば `Malformed`、知らない欄や種類があれば `Newer`
    /// - 後: 書いた値と同じ値
    fn load(input: &[u8]) -> Result<Self, LoadError>;
}

/// 保存を書き足す先。
pub(crate) struct Writer {
    bytes: List<u8>,
}

impl Writer {
    /// # 契約
    /// - 後: 空
    pub(crate) const fn new() -> Writer {
        Writer { bytes: List::new() }
    }

    /// # 契約
    /// - 後: 書いたバイト列
    pub(crate) fn as_slice(&self) -> &[u8] {
        self.bytes.as_slice()
    }

    /// # 契約
    /// - 拒む: 記憶域を確保できなければ `Exhausted(HostMemory)`
    /// - 後: `part` を末尾に足す
    /// - 変える: self.bytes
    /// - 失敗: 何も変えない
    pub(crate) fn raw(&mut self, part: &[u8]) -> Result<(), Error> {
        self.bytes.append(part)
    }

    /// 可変長の整数 (下位 7 ビットから。続きがあれば最上位ビットが 1)。
    ///
    /// # 契約
    /// - 拒む: 記憶域を確保できなければ `Exhausted(HostMemory)`
    /// - 後: `value` を最も短い形で末尾に足す
    /// - 変える: self
    /// - 失敗: 変えうる self — 途中まで書いた列は呼んだ側が捨てる
    pub(crate) fn number(&mut self, mut value: u64) -> Result<(), Error> {
        loop {
            let [low, ..] = value.to_le_bytes();
            value >>= 7;
            if value == 0 {
                return self.raw(&[low & 0x7f]);
            }
            self.raw(&[low | 0x80])?;
        }
    }

    /// 長さを前に置いた一区切り。中身は `write` が書く。
    ///
    /// # 契約
    /// - 拒む: `write` が拒むか、記憶域を確保できなければ、その誤り
    /// - 後: 長さと中身を末尾に足す
    /// - 変える: self
    /// - 失敗: 変えうる self — 途中まで書いた列は呼んだ側が捨てる
    pub(crate) fn chunk(&mut self, write: impl FnOnce(&mut Writer) -> Result<(), Error>) -> Result<(), Error> {
        let mut inner = Writer::new();
        write(&mut inner)?;
        self.number(u64::try_from(inner.bytes.len()).map_err(|_| Error::Exhausted(Resource::HostMemory))?)?;
        self.raw(inner.as_slice())
    }

    /// 番号の無い並び。一つずつ区切って置く。
    ///
    /// # 契約
    /// - 拒む: 値を書けなければ、その誤り
    /// - 後: `items` を順に、長さと中身で末尾に足す
    /// - 変える: self
    /// - 失敗: 変えうる self — 途中まで書いた列は呼んだ側が捨てる
    fn items<'a, T: Persist + 'a>(&mut self, items: impl Iterator<Item = &'a T>) -> Result<(), Error> {
        for item in items {
            self.chunk(|out| item.save(out))?;
        }
        Ok(())
    }

    /// 番号の付いた欄。
    ///
    /// # 契約
    /// - 拒む: 値を書けなければ、その誤り
    /// - 後: 番号、長さ、中身を末尾に足す
    /// - 変える: self
    /// - 失敗: 変えうる self — 途中まで書いた列は呼んだ側が捨てる
    pub(crate) fn field(&mut self, number: u64, value: &impl Persist) -> Result<(), Error> {
        self.number(number)?;
        self.chunk(|out| value.save(out))
    }
}

/// 先頭の可変長の整数と、残り。
///
/// # 契約
/// - 拒む: 途中で切れているか、64 ビットを超えるか、最も短い形でなければ `Malformed`
/// - 後: [`Writer::number`] が書いた値と、その後ろ
pub(crate) fn number(input: &[u8]) -> Result<(u64, &[u8]), LoadError> {
    let mut value = 0u64;
    let mut rest = input;
    for shift in (0..u64::BITS).step_by(7) {
        let (&byte, after) = rest.split_first().ok_or(LoadError::Malformed)?;
        rest = after;
        let part = u64::from(byte & 0x7f);
        let placed = part.checked_shl(shift).ok_or(LoadError::Malformed)?;
        if placed.checked_shr(shift) != Some(part) {
            return Err(LoadError::Malformed);
        }
        value |= placed;
        if byte & 0x80 == 0 {
            return if byte == 0 && shift != 0 { Err(LoadError::Malformed) } else { Ok((value, rest)) };
        }
    }
    Err(LoadError::Malformed)
}

/// 先頭の一区切りと、残り。
///
/// # 契約
/// - 拒む: 長さが読めないか、中身が足りなければ `Malformed`
/// - 後: [`Writer::chunk`] が書いた中身と、その後ろ
pub(crate) fn chunk(input: &[u8]) -> Result<(&[u8], &[u8]), LoadError> {
    let (len, rest) = number(input)?;
    let len = usize::try_from(len).map_err(|_| LoadError::Malformed)?;
    rest.split_at_checked(len).ok_or(LoadError::Malformed)
}

/// 欄の集まりを、番号ごとの中身にする。無い欄は `None`。やめた欄 `retired` は読み飛ばす。
///
/// # 契約
/// - 拒む: `numbers` にも `retired` にも無い欄があれば `Newer`、同じ欄が二つあれば `Malformed` @test(a_save_of_another_shape_is_named)
/// - 後: `numbers` のそれぞれの欄の中身
pub(crate) fn sparse<'a, const N: usize>(mut input: &'a [u8], numbers: [u64; N], retired: &[u64]) -> Result<[Option<&'a [u8]>; N], LoadError> {
    let mut found: [Option<&[u8]>; N] = [None; N];
    while !input.is_empty() {
        let (field, rest) = number(input)?;
        let (payload, rest) = chunk(rest)?;
        input = rest;
        match numbers.iter().zip(found.iter_mut()).find(|(known, _)| **known == field) {
            Some((_, slot)) if slot.is_none() => *slot = Some(payload),
            Some(_) => return Err(LoadError::Malformed),
            None if retired.contains(&field) => {}
            None => return Err(LoadError::Newer),
        }
    }
    Ok(found)
}

/// 欄が全て揃っている集まり。
///
/// # 契約
/// - 拒む: [`sparse`] が拒むとき、欄が足りなければ `Malformed`
/// - 後: `numbers` のそれぞれの欄の中身
pub(crate) fn record<const N: usize>(input: &[u8], numbers: [u64; N]) -> Result<[&[u8]; N], LoadError> {
    let found = sparse(input, numbers, &[])?;
    if found.iter().any(Option::is_none) {
        return Err(LoadError::Malformed);
    }
    Ok(found.map(Option::unwrap_or_default))
}

/// 番号が重なっていないか。欄の定義をコンパイルするときに確かめる。
///
/// # 契約
/// - 後: 同じ番号が二つ無ければ真
pub(crate) const fn distinct(numbers: &[u64]) -> bool {
    let mut rest = numbers;
    while let Some((first, tail)) = rest.split_first() {
        let mut others = tail;
        while let Some((other, after)) = others.split_first() {
            if *first == *other {
                return false;
            }
            others = after;
        }
        rest = tail;
    }
    true
}

/// 種類の番号と、その中身。
///
/// # 契約
/// - 拒む: ちょうど一つの欄でなければ `Malformed`
/// - 後: 欄の番号と中身
pub(crate) fn variant(input: &[u8]) -> Result<(u64, &[u8]), LoadError> {
    let (tag, rest) = number(input)?;
    let (payload, rest) = chunk(rest)?;
    if rest.is_empty() { Ok((tag, payload)) } else { Err(LoadError::Malformed) }
}

/// 構造体の欄に番号を付ける。欄を全て分解して並べるので、欄を足すと番号を決めるまでコンパイルできない。
/// `derived` の欄は書かず、読み込みは書いた値を入れて、後で数え直す。
///
/// 後の版で足した欄は `9 => name or 値` と書き、その欄の無い前の保存には値を入れる。やめた欄の番号は
/// `retired [7]` に残して読み飛ばす。番号の重なりはコンパイルの誤りになる。
macro_rules! persist_record {
    ($type:ident { $($number:literal => $field:ident $(or $absent:expr)?),* $(,)? } $(retired [$($gone:literal),*])? $(derived { $($skipped:ident: $value:expr),* $(,)? })?) => {
        impl $crate::save::Persist for $type {
            fn save(&self, out: &mut $crate::save::Writer) -> Result<(), $crate::error::Error> {
                let $type { $($field,)* $($($skipped: _,)*)? } = self;
                $(out.field($number, $field)?;)*
                Ok(())
            }
        }
        impl $crate::save::Restore for $type {
            fn load(input: &[u8]) -> Result<$type, $crate::save::LoadError> {
                const { assert!($crate::save::distinct(&[$($number,)* $($($gone),*)?]), "欄の番号が重なっている") };
                let [$($field),*] = $crate::save::sparse(input, [$($number),*], &[$($($gone),*)?])?;
                Ok($type {
                    $($field: match $field {
                        Some(payload) => $crate::save::Restore::load(payload)?,
                        None => $crate::save::persist_absent!($($absent)?),
                    },)*
                    $($($skipped: $value,)*)?
                })
            }
        }
    };
}

/// 無い欄に入れる値。決めていなければ、欄の足りない保存として拒む。
macro_rules! persist_absent {
    () => {
        return Err($crate::save::LoadError::Malformed)
    };
    ($value:expr) => {
        $value
    };
}

/// 列挙の種類と欄に番号を付ける。`match` に全ての種類を並べるので、種類や欄を足すと番号を決めるまで
/// コンパイルできない。
macro_rules! persist_enum {
    ($type:ident { $($tag:literal => $variant:ident { $($number:literal => $field:tt as $bind:ident),* $(,)? }),* $(,)? }) => {
        impl $crate::save::Persist for $type {
            fn save(&self, out: &mut $crate::save::Writer) -> Result<(), $crate::error::Error> {
                match self {
                    $($type::$variant { $($field: $bind),* } => {
                        out.number($tag)?;
                        out.chunk(|_body| {
                            $(_body.field($number, $bind)?;)*
                            Ok(())
                        })
                    })*
                }
            }
        }
        impl $crate::save::Restore for $type {
            fn load(input: &[u8]) -> Result<$type, $crate::save::LoadError> {
                let (tag, body) = $crate::save::variant(input)?;
                match tag {
                    $($tag => {
                        let [$($bind),*] = $crate::save::record(body, [$($number),*])?;
                        Ok($type::$variant { $($field: $crate::save::Restore::load($bind)?),* })
                    })*
                    _ => Err($crate::save::LoadError::Newer),
                }
            }
        }
    };
}

/// 一つの値を包むだけの型。中身をそのまま書く。
macro_rules! persist_newtype {
    ($($type:ident($inner:ty)),* $(,)?) => {$(
        impl $crate::save::Persist for $type {
            fn save(&self, out: &mut $crate::save::Writer) -> Result<(), $crate::error::Error> {
                let $type(value) = self;
                $crate::save::Persist::save(value, out)
            }
        }
        impl $crate::save::Restore for $type {
            fn load(input: &[u8]) -> Result<$type, $crate::save::LoadError> {
                <$inner as $crate::save::Restore>::load(input).map($type)
            }
        }
    )*};
}

pub(crate) use {persist_absent, persist_enum, persist_newtype, persist_record};

impl Persist for u64 {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        out.number(*self)
    }
}

impl Restore for u64 {
    fn load(input: &[u8]) -> Result<u64, LoadError> {
        let (value, rest) = number(input)?;
        if rest.is_empty() { Ok(value) } else { Err(LoadError::Malformed) }
    }
}

impl Persist for u32 {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        out.number(u64::from(*self))
    }
}

impl Restore for u32 {
    fn load(input: &[u8]) -> Result<u32, LoadError> {
        u32::try_from(u64::load(input)?).map_err(|_| LoadError::Malformed)
    }
}

impl Persist for bool {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        out.number(u64::from(*self))
    }
}

impl Restore for bool {
    fn load(input: &[u8]) -> Result<bool, LoadError> {
        match u64::load(input)? {
            0 => Ok(false),
            1 => Ok(true),
            2..=u64::MAX => Err(LoadError::Malformed),
        }
    }
}

impl<T: Persist> Persist for Option<T> {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        match self {
            None => Ok(()),
            Some(value) => out.field(1, value),
        }
    }
}

impl<T: Restore> Restore for Option<T> {
    fn load(input: &[u8]) -> Result<Option<T>, LoadError> {
        if input.is_empty() {
            return Ok(None);
        }
        let [value] = record(input, [1])?;
        T::load(value).map(Some)
    }
}

impl<T: Persist> Persist for List<T> {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        out.items(self.iter())
    }
}

impl<T: Restore> Restore for List<T> {
    fn load(mut input: &[u8]) -> Result<List<T>, LoadError> {
        let mut list = List::new();
        while !input.is_empty() {
            let (item, rest) = chunk(input)?;
            input = rest;
            list.push(T::load(item)?)?;
        }
        Ok(list)
    }
}

impl<T: Persist> Persist for Queue<T> {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        out.items(self.iter())
    }
}

impl<T: Restore> Restore for Queue<T> {
    fn load(mut input: &[u8]) -> Result<Queue<T>, LoadError> {
        let mut queue = Queue::new();
        while !input.is_empty() {
            let (item, rest) = chunk(input)?;
            input = rest;
            queue.reserve(1)?;
            queue.push_back_within(T::load(item)?).map_err(|_| Error::Exhausted(Resource::HostMemory))?;
        }
        Ok(queue)
    }
}

/// 通信路の中身は、一バイトずつ区切らずにそのまま書く。
impl Persist for Queue<u8> {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        let (front, back) = self.as_slices();
        out.raw(front)?;
        out.raw(back)
    }
}

impl Restore for Queue<u8> {
    fn load(input: &[u8]) -> Result<Queue<u8>, LoadError> {
        let mut queue = Queue::new();
        queue.reserve_total(input.len())?;
        queue.extend_within(input).map_err(|()| Error::Exhausted(Resource::HostMemory))?;
        Ok(queue)
    }
}

impl Persist for Kernel {
    fn save(&self, out: &mut Writer) -> Result<(), Error> {
        // 数え直す欄と、実行権を貸していなければ空の欄は書かない。
        let Kernel { lineage, limits, now, seq, processes, threads, objects, backings, timers, ios, channels, ready, running: _, due, effects, backing_bytes: _, channel_bytes: _, code_sets } = self;
        out.field(1, lineage)?;
        out.field(2, limits)?;
        out.field(3, now)?;
        out.field(4, seq)?;
        out.field(5, processes)?;
        out.field(6, threads)?;
        out.field(7, objects)?;
        out.field(8, backings)?;
        out.field(9, timers)?;
        out.field(10, ios)?;
        out.field(11, channels)?;
        out.field(12, ready)?;
        out.field(13, due)?;
        out.field(14, effects)?;
        out.field(15, code_sets)
    }
}

impl Kernel {
    /// 状態をバイト列にする。ゲストのメモリの中身と CPU の状態はホストが持つので、ホストが別に保存する。
    ///
    /// 応答待ちの I/O は状態に含める。読み込んだ側は [`Kernel::unanswered_ios`] で数える。
    ///
    /// # 契約
    /// - 拒む: 実行権を貸していれば `Refused(PermitsLent)`、記憶域を確保できなければ `Exhausted(HostMemory)` @test(a_lent_permit_cannot_be_saved)
    /// - 後: [`Kernel::load`] が同じ状態にするバイト列 @test(every_property_holds_for_any_operation_sequence)
    /// - 順序: なし
    pub fn save(&self) -> Result<Saved, Error> {
        if !self.running.is_empty() {
            return Err(Error::Refused(Refusal::PermitsLent));
        }
        let mut out = Writer::new();
        out.raw(MAGIC)?;
        out.number(FORMAT)?;
        Persist::save(self, &mut out)?;
        Ok(Saved { bytes: out.bytes })
    }

    /// 保存した状態を、実行インスタンス `instance` の `Kernel` にする。保存の時点までに発行された ID は
    /// 引き続き使える。保存した側が後で発行する ID は、読み込んだ側の資源を指さない。
    ///
    /// # 契約
    /// - 拒む: 保存の形でなければ `Malformed`、後の版の保存なら `Newer`、状態が不変条件を満たさなければ `Inconsistent`、`instance` が保存した側か祖先と同じなら `Refused(SameInstance)`、保存が持つ上限に状態が収まらないか確保に失敗すれば `Exhausted` @test(a_damaged_save_is_refused_or_loads_a_consistent_state) @test(a_save_is_loaded_only_as_another_instance) @test(a_save_over_its_own_limits_is_refused)
    /// - 後: 保存したときと同じ状態 (発行元の識別を除く) @test(every_property_holds_for_any_operation_sequence)
    /// - 順序: なし
    pub fn load(saved: &[u8], instance: InstanceId) -> Result<(Kernel, Timekeeper), LoadError> {
        let rest = saved.strip_prefix(MAGIC).ok_or(LoadError::Malformed)?;
        let (format, body) = number(rest)?;
        if format != FORMAT {
            return Err(LoadError::Newer);
        }
        let [lineage, limits, now, seq, processes, threads, objects, backings, timers, ios, channels, ready, due, effects, code_sets] =
            record(body, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15])?;
        let saved = Lineage::load(lineage)?;
        // 祖先の識別は使えない。祖先が発行した ID と、これから発行する ID の見分けが付かなくなる。
        if saved.includes(instance) {
            return Err(LoadError::Kernel(Error::Refused(Refusal::SameInstance)));
        }
        let limits = Limits::load(limits)?;
        let mut queued = Queue::<Effect>::load(effects)?;
        let mut kernel = Kernel {
            lineage: saved.succeeded_by(instance)?,
            limits,
            now: Instant::load(now)?,
            seq: u64::load(seq)?,
            processes: Arena::assemble(SavedArena::load(processes)?, instance, limits.processes())?,
            threads: Arena::assemble(SavedArena::load(threads)?, instance, limits.threads())?,
            objects: Arena::assemble(SavedArena::load(objects)?, instance, limits.objects())?,
            backings: Arena::assemble(SavedArena::load(backings)?, instance, limits.backings())?,
            timers: Arena::assemble(SavedArena::load(timers)?, instance, limits.timers())?,
            ios: Arena::assemble(SavedArena::load(ios)?, instance, limits.ios())?,
            channels: Arena::assemble(SavedArena::load(channels)?, instance, limits.channels())?,
            ready: List::<Waiting>::load(ready)?,
            running: List::new(),
            due: List::<DueEntry>::load(due)?,
            effects: Effects::new(limits.effects())?,
            backing_bytes: 0,
            channel_bytes: 0,
            code_sets: u64::load(code_sets)?,
        };
        kernel.recount()?;
        // 積まれた Effect の席も予約してから、出した順のまま積み直す。
        let seats = u64::try_from(queued.len()).unwrap_or(u64::MAX).saturating_add(kernel.expected_promises());
        kernel.effects.promise(u32::try_from(seats).map_err(|_| Error::Exhausted(Resource::Effects))?)?;
        while let Some(effect) = queued.pop_front() {
            kernel.effects.emit(effect)?;
        }
        kernel.audit()?;
        Ok((kernel, Timekeeper::new(instance)))
    }

    /// ホストが取り出した開始の要求のうち、完了の通知をまだ受けていないもの。
    ///
    /// 読み込みの直後は、これらを実行しているホストがいない。`IoPhase::Issued` のものはホストが
    /// もう一度開始するか失敗として完了させ、`IoPhase::CancelRequested` のものは取消として完了させる。
    /// 開始の要求がまだ `Effect` に積まれているものは含まない (取り出せば届く)。
    ///
    /// # 契約
    /// - 後: 進行状態が `Issued` か `CancelRequested` で、開始の `Effect` がキューに無い I/O を、表の順に返す @test(a_request_in_flight_is_listed_until_it_completes)
    /// - 順序: なし
    pub fn unanswered_ios(&self) -> impl Iterator<Item = IoId> {
        let effects = &self.effects;
        self.ios.iter().filter_map(move |(id, io)| (io.state.awaits_host() && !effects.submitting(id)).then_some(id))
    }

    /// 生きている全てのメモリの実体と、その長さ。
    ///
    /// 実体の内容はホストが保存する。読み込んだホストは、戻した内容がこの状態と組になっているかを、これと比べて確かめる。
    ///
    /// # 契約
    /// - 後: 回収していない実体を、表の順に、長さと組で返す @test(a_host_checks_its_contents_against_the_loaded_backings)
    /// - 順序: なし
    pub fn backings(&self) -> impl Iterator<Item = (BackingId, u64)> {
        self.backings.iter().map(|(id, backing)| (id, backing.len))
    }
}
