//! 入力の一行を、語の列として書く・読む。
//!
//! 書く側 ([`write_input`]) は [`Input`] の全ての項目を並べる (項目が増えると、ここがコンパイル
//! できなくなる)。読む側 ([`apply_input`]) は項目の名前で分ける。両方に全ての項目があることは、
//! 全ての項目を記録して再生する試験と、lint `trace-complete` が確かめる。

use std::fmt::Write as _;
use std::str::FromStr;

use kome::{
    Access, AddrWidth, BackingOffset, Budget, ChannelSpec, Completion, CompletionKind, Deadline, Duration, End, Error, ExitCode,
    Framing, GuestAddr, GuestRange, HostError, Input, InstanceId, Instant, Interruptible, IoLinks, IoOutcome, Kernel, Limits,
    MapSource, MemFault, MemFaultKind, ObjectId, PageSize, Parcel, Period, Priority, Prot, Quota, Reply, RunPermit,
    SignalMode, SignalOp, SignalSpec, Start, Stop, Timekeeper, WaitMode, WorkerId,
};

use crate::{Names, Tables, permit_key};

/// 16 進の文字列。空の列は `-`。
///
/// # 契約
/// - 後: 各バイトを 2 桁の小文字の 16 進で並べた文字列。空の列は `-`。`unhex` の逆である @test(received_bytes_and_parcels_are_part_of_the_record)
pub(crate) fn hex(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "-".to_owned();
    }
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        // String への書き込みは失敗しない。
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// # 契約
/// - 拒む: 桁数が奇数か、16 進でない文字があれば、その語を添えた失敗
/// - 後: `hex` が書いたバイト列 @test(received_bytes_and_parcels_are_part_of_the_record)
fn unhex(word: &str) -> Result<Vec<u8>, String> {
    if word == "-" {
        return Ok(Vec::new());
    }
    let digits = word.as_bytes();
    if !digits.len().is_multiple_of(2) {
        return Err(format!("16 進の桁数が奇数: {word}"));
    }
    digits
        .chunks(2)
        .map(|pair| std::str::from_utf8(pair).ok().and_then(|pair| u8::from_str_radix(pair, 16).ok()))
        .collect::<Option<Vec<u8>>>()
        .ok_or_else(|| format!("16 進ではない: {word}"))
}

/// 上限の行。
///
/// # 契約
/// - 後: 全ての上限を名前と値で並べた行 @test(the_saved_recording_still_replays)
pub(crate) fn limits_line(limits: &Limits) -> String {
    let mut line = "limits".to_owned();
    limits.each(|name, value| {
        let _ = write!(line, " {name}={value}");
    });
    line
}

/// 上限の行を読む。全ての上限がちょうど一度ずつ無ければ `None`。
///
/// # 契約
/// - 拒む: `limits` で始まらないか、知らない名前や読めない値があるか、全ての上限がちょうど一度ずつ無ければ `None` @test(any_damage_to_the_text_stops_the_replay)
/// - 後: `limits_line` が書いた上限 @test(the_saved_recording_still_replays)
pub(crate) fn read_limits(line: &str) -> Option<Limits> {
    let mut words = line.split_ascii_whitespace();
    if words.next() != Some("limits") {
        return None;
    }
    let mut limits = Limits::DEFAULT;
    let mut seen = Vec::new();
    for word in words {
        let (name, value) = word.split_once('=')?;
        if seen.contains(&name) {
            return None;
        }
        seen.push(name);
        limits = limits.with_named(name, value.parse().ok()?)?;
    }
    let mut all = 0usize;
    limits.each(|_, _| all = all.saturating_add(1));
    (seen.len() == all).then_some(limits)
}

// ---- 書く ----

/// # 契約
/// - 拒む: `value` に番号が無ければ `None` @test(an_input_the_kernel_never_issued_is_recorded_but_not_replayed)
/// - 後: `prefix` に番号を続けた語 @test(every_operation_is_recorded_and_replayed)
fn named<T: Copy + Ord>(prefix: char, names: &Names<T>, value: T) -> Option<String> {
    Some(format!("{prefix}{}", names.name(value)?))
}

/// # 契約
/// - 拒む: `object` に番号が無ければ `None`
/// - 後: `o` に番号を続けた語 @test(every_operation_is_recorded_and_replayed)
fn object(tables: &Tables, object: ObjectId) -> Option<String> {
    named('o', &tables.objects, object)
}

/// # 契約
/// - 後: アドレスの幅の名前 @test(every_operation_is_recorded_and_replayed)
const fn width_word(width: AddrWidth) -> &'static str {
    match width {
        AddrWidth::Bits32 => "Bits32",
        AddrWidth::Bits64 => "Bits64",
    }
}

/// # 契約
/// - 後: 始め方の名前 @test(every_operation_is_recorded_and_replayed)
const fn start_word(start: Start) -> &'static str {
    match start {
        Start::Ready => "Ready",
        Start::Suspended => "Suspended",
    }
}

/// # 契約
/// - 後: 合図の扱いの名前 @test(every_operation_is_recorded_and_replayed)
const fn mode_word(mode: SignalMode) -> &'static str {
    match mode {
        SignalMode::Keep => "Keep",
        SignalMode::Consume => "Consume",
    }
}

/// # 契約
/// - 後: 待ち方の名前 @test(every_operation_is_recorded_and_replayed)
const fn wait_word(mode: WaitMode) -> &'static str {
    match mode {
        WaitMode::Any => "Any",
        WaitMode::All => "All",
    }
}

/// # 契約
/// - 後: 割り込めるかの名前 @test(every_operation_is_recorded_and_replayed)
const fn interruptible_word(interruptible: Interruptible) -> &'static str {
    match interruptible {
        Interruptible::Yes => "Yes",
        Interruptible::No => "No",
    }
}

/// # 契約
/// - 後: 通信路の端の名前 @test(every_operation_is_recorded_and_replayed)
const fn end_word(end: End) -> &'static str {
    match end {
        End::Send => "Send",
        End::Receive => "Receive",
    }
}

/// # 契約
/// - 後: メモリの失敗の種類の名前 @test(every_operation_is_recorded_and_replayed)
const fn fault_word(kind: MemFaultKind) -> &'static str {
    match kind {
        MemFaultKind::Unmapped => "Unmapped",
        MemFaultKind::Reserved => "Reserved",
        MemFaultKind::Denied => "Denied",
        MemFaultKind::Guarded => "Guarded",
        MemFaultKind::CopyOnWrite => "CopyOnWrite",
    }
}

/// # 契約
/// - 後: 見張りを外した権限が読み、書き、実行の順に、許せば `r` `w` `x`、許さなければ `-` の 3 文字。書き込み時の複製なら `c`、見張りがあれば `g` をこの順に続ける @test(every_operation_is_recorded_and_replayed)
fn prot_word(prot: Prot) -> String {
    let open = prot.unguarded();
    let flag = |access, letter| if open.allows(access) { letter } else { '-' };
    let mut word: String = [flag(kome::Access::Read, 'r'), flag(kome::Access::Write, 'w'), flag(kome::Access::Execute, 'x')].iter().collect();
    if prot.is_copy_on_write() {
        word.push('c');
    }
    if prot.is_guarded() {
        word.push('g');
    }
    word
}

/// # 契約
/// - 後: 範囲の先頭と最後の番地の二語 @test(every_operation_is_recorded_and_replayed)
fn range_words(range: GuestRange) -> String {
    format!("{} {}", range.start().get(), range.last().get())
}

/// # 契約
/// - 後: 止まった理由と、その値の語 @test(every_operation_is_recorded_and_replayed)
fn stop_words(stop: Stop) -> String {
    match stop {
        Stop::BudgetExhausted => "BudgetExhausted".to_owned(),
        Stop::Yielded => "Yielded".to_owned(),
        Stop::Interrupted => "Interrupted".to_owned(),
        Stop::Trap => "Trap".to_owned(),
        Stop::Fault(fault) => format!("Fault {} {}", fault.addr().get(), fault_word(fault.kind())),
        Stop::Exited(code) => format!("Exited {}", code.get()),
    }
}

/// # 契約
/// - 後: I/O の結果と、その値の語 @test(every_operation_is_recorded_and_replayed)
fn outcome_words(outcome: IoOutcome) -> String {
    match outcome {
        IoOutcome::Done { transferred } => format!("Done {transferred}"),
        IoOutcome::Failed { error, transferred } => format!("Failed {} {transferred}", error.get()),
        IoOutcome::Cancelled { transferred } => format!("Cancelled {transferred}"),
    }
}

/// # 契約
/// - 拒む: 運ぶ資源に番号が無ければ `None`
/// - 後: 運ぶ資源の種類と番号の語。無ければ `-` @test(every_operation_is_recorded_and_replayed)
fn parcel_words(tables: &Tables, parcel: Option<Parcel>) -> Option<String> {
    Some(match parcel {
        None => "-".to_owned(),
        Some(Parcel::Object(held)) => format!("Object {}", object(tables, held)?),
        Some(Parcel::Backing(held)) => format!("Backing {}", named('b', &tables.backings, held)?),
    })
}

/// # 契約
/// - 拒む: 物に番号が無ければ `None`
/// - 後: 物の番号の語。無ければ `-` @test(every_operation_is_recorded_and_replayed)
fn optional(tables: &Tables, held: Option<ObjectId>) -> Option<String> {
    held.map_or_else(|| Some("-".to_owned()), |held| object(tables, held))
}

/// 書き込み時の複製の差し替え (`Privatize` と `PreparePrivatize`) の行: 操作の語、プロセス、範囲、実体、位置。
///
/// # 契約
/// - 拒む: プロセスか実体に番号が無ければ `None`
/// - 後: `privatize_args` が同じ値に読み戻す行 @test(every_operation_is_recorded_and_replayed)
fn privatize_words(tables: &Tables, word: &str, owner: kome::ProcessId, range: GuestRange, to: kome::BackingId, offset: BackingOffset) -> Option<String> {
    Some(format!("{word} {} {} {} {}", named('p', &tables.processes, owner)?, range_words(range), named('b', &tables.backings, to)?, offset.get()))
}

/// 入力の行の内容 (先頭の印を除く)。この実行インスタンスが返していない ID か実行権を含めば `None`。
///
/// # 契約
/// - 拒む: この実行インスタンスが返していない ID か実行権を含めば `None` @test(an_input_the_kernel_never_issued_is_recorded_but_not_replayed)
/// - 後: `apply_input` が同じ入力に読み戻す行 @test(every_operation_is_recorded_and_replayed)
pub(crate) fn write_input(tables: &Tables, input: &Input<'_>) -> Option<String> {
    let process = |id| named('p', &tables.processes, id);
    let thread = |id| named('t', &tables.threads, id);
    let backing = |id| named('b', &tables.backings, id);
    let timer = |id| named('m', &tables.timers, id);
    let io = |id| named('i', &tables.ios, id);
    let channel = |id| named('c', &tables.channels, id);
    let object = |id| object(tables, id);
    Some(match input {
        Input::CreateProcess(width, page) => format!("CreateProcess {} {}", width_word(*width), page.bytes()),
        Input::ExitProcess(target, code) => format!("ExitProcess {} {}", process(*target)?, code.get()),
        Input::SetQuota(target, quota) => {
            let mut line = format!("SetQuota {}", process(*target)?);
            quota.each(|name, value| {
                let _ = write!(line, " {name}={value}");
            });
            line
        }
        Input::CreateThread(owner, start) => format!("CreateThread {} {}", process(*owner)?, start_word(*start)),
        Input::ContinueThread(target) => format!("ContinueThread {}", thread(*target)?),
        Input::SuspendThread(target) => format!("SuspendThread {}", thread(*target)?),
        Input::UnsuspendThread(target) => format!("UnsuspendThread {}", thread(*target)?),
        Input::TerminateThread(target, code) => format!("TerminateThread {} {}", thread(*target)?, code.get()),
        Input::Grant(worker) => format!("Grant {}", worker.get()),
        Input::GrantThread(worker, target) => format!("GrantThread {} {}", worker.get(), thread(*target)?),
        Input::PreemptThread(target) => format!("PreemptThread {}", thread(*target)?),
        Input::SetPriority(target, priority) => format!("SetPriority {} {}", thread(*target)?, priority.get()),
        Input::Relinquish(permit, stop, consumed) => {
            let lent = named('g', &tables.permits, permit_key(permit))?;
            format!("Relinquish {lent} {} {}", consumed.get(), stop_words(*stop))
        }
        Input::AbandonRun(worker, run) => {
            // 実行の番号は Kernel の中で一意なので、それを貸した実行権の番号で書く。
            let lent = tables.permits.find(|(_, _, lent)| lent == run)?;
            format!("AbandonRun {} g{lent}", worker.get())
        }
        Input::CreateObject(owner, spec) => {
            format!("CreateObject {} {} {} {}", process(*owner)?, mode_word(spec.mode()), spec.initial(), spec.max())
        }
        Input::RetainObject(holder, held) => format!("RetainObject {} {}", process(*holder)?, object(*held)?),
        Input::ReleaseObject(holder, held) => format!("ReleaseObject {} {}", process(*holder)?, object(*held)?),
        Input::Signal(holder, target, op) => match op {
            SignalOp::Add(count) => format!("Signal {} {} Add {count}", process(*holder)?, object(*target)?),
            SignalOp::Set(count) => format!("Signal {} {} Set {count}", process(*holder)?, object(*target)?),
        },
        Input::Wait(waiter, targets, mode, deadline, interruptible) => {
            let mut line = format!("Wait {} {} {}", thread(*waiter)?, wait_word(*mode), interruptible_word(*interruptible));
            match deadline {
                Deadline::At(at) => {
                    let _ = write!(line, " At {}", at.nanos());
                }
                Deadline::Never => line.push_str(" Never"),
            }
            let _ = write!(line, " {}", targets.len());
            for target in *targets {
                let _ = write!(line, " {}", object(*target)?);
            }
            line
        }
        Input::InterruptWait(target) => format!("InterruptWait {}", thread(*target)?),
        Input::CreateTimer(owner, notify) => format!("CreateTimer {} {}", process(*owner)?, object(*notify)?),
        Input::ArmTimer(target, at, period) => {
            let period = period.map_or_else(|| "-".to_owned(), |period| period.get().nanos().to_string());
            format!("ArmTimer {} {} {period}", timer(*target)?, at.nanos())
        }
        Input::DisarmTimer(target) => format!("DisarmTimer {}", timer(*target)?),
        Input::DropTimer(target) => format!("DropTimer {}", timer(*target)?),
        Input::Advance(_, to) => format!("Advance {}", to.nanos()),
        Input::PrepareIo(owner, links) => {
            format!("PrepareIo {} {} {}", process(*owner)?, optional(tables, links.target())?, optional(tables, links.notify())?)
        }
        Input::IssueIo(target) => format!("IssueIo {}", io(*target)?),
        Input::CancelIo(target) => format!("CancelIo {}", io(*target)?),
        Input::Complete(completion) => match completion.kind() {
            CompletionKind::Io { io: target, outcome } => {
                format!("Complete {} Io {} {}", completion.instance().get(), io(target)?, outcome_words(outcome))
            }
        },
        Input::PublishIo(target) => format!("PublishIo {}", io(*target)?),
        Input::ReleaseIo(target) => format!("ReleaseIo {}", io(*target)?),
        Input::CreateBacking(owner, len) => format!("CreateBacking {} {len}", process(*owner)?),
        Input::RetainBacking(holder, held) => format!("RetainBacking {} {}", process(*holder)?, backing(*held)?),
        Input::ReleaseBacking(holder, held) => format!("ReleaseBacking {} {}", process(*holder)?, backing(*held)?),
        Input::Map(owner, range, source, prot) => {
            let source = match source {
                MapSource::Reserved => "Reserved".to_owned(),
                MapSource::Backing { backing: from, offset } => format!("Backing {} {}", backing(*from)?, offset.get()),
            };
            format!("Map {} {} {} {source}", process(*owner)?, range_words(*range), prot_word(*prot))
        }
        Input::Unmap(owner, range) => format!("Unmap {} {}", process(*owner)?, range_words(*range)),
        Input::Protect(owner, range, prot) => {
            format!("Protect {} {} {}", process(*owner)?, range_words(*range), prot_word(*prot))
        }
        Input::Privatize(owner, range, to, offset) => privatize_words(tables, "Privatize", *owner, *range, *to, *offset)?,
        Input::PreparePrivatize(owner, range, to, offset) => privatize_words(tables, "PreparePrivatize", *owner, *range, *to, *offset)?,
        Input::CreateChannel(owner, spec) => match spec.framing() {
            Framing::Messages { count, max_len } => {
                format!("CreateChannel {} Messages {count} {max_len}", process(*owner)?)
            }
            Framing::Stream { bytes } => format!("CreateChannel {} Stream {bytes}", process(*owner)?),
        },
        Input::RetainChannel(holder, held, end) => {
            format!("RetainChannel {} {} {}", process(*holder)?, channel(*held)?, end_word(*end))
        }
        Input::ReleaseChannel(holder, held, end) => {
            format!("ReleaseChannel {} {} {}", process(*holder)?, channel(*held)?, end_word(*end))
        }
        Input::Send(sender, through, bytes, parcel) => {
            format!("Send {} {} {} {}", process(*sender)?, channel(*through)?, hex(bytes), parcel_words(tables, *parcel)?)
        }
        Input::Receive(receiver, through, buffer) => {
            format!("Receive {} {} {}", process(*receiver)?, channel(*through)?, buffer.len())
        }
        Input::CodePages(granule) => format!("CodePages {}", granule.bytes()),
        Input::PollEffect => "PollEffect".to_owned(),
    })
}

// ---- 読む ----

/// 一行の語を順に読む。
struct Words<'a> {
    rest: std::str::SplitAsciiWhitespace<'a>,
}

impl<'a> Words<'a> {
    /// # 契約
    /// - 拒む: 語が残っていなければ失敗
    /// - 後: 次の語を返し、読み進める @test(every_operation_is_recorded_and_replayed)
    /// - 変える: self.rest
    /// - 失敗: 変えうる self.rest — 尽きた語の列を読もうとする。読めない行は再生を止めるので、続きは読まない
    fn word(&mut self) -> Result<&'a str, String> {
        self.rest.next().ok_or_else(|| "語が足りない".to_owned())
    }

    /// # 契約
    /// - 拒む: 語が無いか数でなければ失敗
    /// - 後: 次の語を数として読んだもの @test(every_operation_is_recorded_and_replayed)
    /// - 変える: self.rest
    /// - 失敗: 変えうる self.rest — 数でなかった語も読み進める。読めない行は再生を止めるので、続きは読まない
    fn number<T: FromStr>(&mut self) -> Result<T, String> {
        let word = self.word()?;
        word.parse().map_err(|_| format!("数ではない: {word}"))
    }

    /// # 契約
    /// - 拒む: 語が無いか、`prefix` と表にある番号でなければ失敗 @test(any_damage_to_the_text_stops_the_replay)
    /// - 後: 番号の付いた値 @test(every_operation_is_recorded_and_replayed)
    /// - 変える: self.rest
    /// - 失敗: 変えうる self.rest — 読めなかった語も読み進める。読めない行は再生を止めるので、続きは読まない
    fn named<T: Copy + Ord>(&mut self, prefix: char, names: &Names<T>) -> Result<T, String> {
        let word = self.word()?;
        let at = word.strip_prefix(prefix).and_then(|at| at.parse().ok());
        at.and_then(|at| names.get(at)).ok_or_else(|| format!("表に無い番号: {word}"))
    }

    /// # 契約
    /// - 拒む: 語が残っていれば、その語を添えた失敗 @test(an_extra_word_on_an_input_line_stops_the_replay)
    /// - 後: 行を読み終えている @test(every_operation_is_recorded_and_replayed)
    fn end(mut self) -> Result<(), String> {
        self.rest.next().map_or(Ok(()), |extra| Err(format!("余分な語: {extra}")))
    }

    /// # 契約
    /// - 拒む: `number` と同じ
    /// - 後: 終了の値 @test(every_operation_is_recorded_and_replayed)
    /// - 変える: self.rest
    /// - 失敗: 変えうる self.rest — `number` と同じ
    fn code(&mut self) -> Result<ExitCode, String> {
        Ok(ExitCode::new(self.number()?))
    }

    /// # 契約
    /// - 拒む: `number` と同じ
    /// - 後: worker の番号 @test(every_operation_is_recorded_and_replayed)
    /// - 変える: self.rest
    /// - 失敗: 変えうる self.rest — `number` と同じ
    fn worker(&mut self) -> Result<WorkerId, String> {
        Ok(WorkerId::new(self.number()?))
    }

    /// # 契約
    /// - 拒む: `number` と同じ
    /// - 後: 時刻 @test(every_operation_is_recorded_and_replayed)
    /// - 変える: self.rest
    /// - 失敗: 変えうる self.rest — `number` と同じ
    fn instant(&mut self) -> Result<Instant, String> {
        Ok(Instant::from_nanos(self.number()?))
    }

    /// # 契約
    /// - 拒む: 二つの数が無いか、両端が逆なら失敗
    /// - 後: 二語が先頭と最後の番地である範囲 @test(every_operation_is_recorded_and_replayed)
    /// - 変える: self.rest
    /// - 失敗: 変えうる self.rest — 読めなかった語も読み進める。読めない行は再生を止めるので、続きは読まない
    fn range(&mut self) -> Result<GuestRange, String> {
        let (start, last) = (GuestAddr::new(self.number()?), GuestAddr::new(self.number()?));
        GuestRange::spanning(start, last).ok_or_else(|| "範囲の両端が逆".to_owned())
    }

    /// # 契約
    /// - 拒む: 語が無いか、`prot_word` の形でなければ失敗
    /// - 後: `prot_word` が書いた権限 @test(every_operation_is_recorded_and_replayed)
    /// - 変える: self.rest
    /// - 失敗: 変えうる self.rest — 読めなかった語も読み進める。読めない行は再生を止めるので、続きは読まない
    fn prot(&mut self) -> Result<Prot, String> {
        let word = self.word()?;
        let flag = |at: usize, letter: u8| match word.as_bytes().get(at) {
            Some(found) if *found == letter => Ok(true),
            Some(b'-') => Ok(false),
            Some(_) | None => Err(format!("権限ではない: {word}")),
        };
        let base = Prot::NONE.with_if(Access::Read, flag(0, b'r')?).with_if(Access::Write, flag(1, b'w')?).with_if(Access::Execute, flag(2, b'x')?);
        // 修飾は `c`、`g` の順に、それぞれ高々一度。書き込みを許す権限は複製を持たない (prot_word が書かない)。
        let (copy, guard) = match word.as_bytes().get(3..) {
            Some(b"") => (false, false),
            Some(b"c") => (true, false),
            Some(b"g") => (false, true),
            Some(b"cg") => (true, true),
            Some(_) | None => return Err(format!("権限ではない: {word}")),
        };
        if copy && base.allows(Access::Write) {
            return Err(format!("権限ではない: {word}"));
        }
        let base = if copy { base.copy_on_write() } else { base };
        Ok(if guard { base.guarded() } else { base })
    }

    /// # 契約
    /// - 拒む: `-` でも表にある物の番号でもなければ失敗
    /// - 後: `-` なら `None`、そうでなければ番号の付いた物 @test(every_operation_is_recorded_and_replayed)
    /// - 変える: self.rest
    /// - 失敗: 変えうる self.rest — 読めなかった語も読み進める。読めない行は再生を止めるので、続きは読まない
    fn optional(&mut self, tables: &Tables) -> Result<Option<kome::ObjectId>, String> {
        let mut ahead = self.rest.clone();
        if ahead.next() == Some("-") {
            self.rest = ahead;
            return Ok(None);
        }
        self.named('o', &tables.objects).map(Some)
    }

    /// # 契約
    /// - 拒む: `stop_words` の形でなければ失敗
    /// - 後: `stop_words` が書いた止まった理由 @test(every_operation_is_recorded_and_replayed)
    /// - 変える: self.rest
    /// - 失敗: 変えうる self.rest — 読めなかった語も読み進める。読めない行は再生を止めるので、続きは読まない
    fn stop(&mut self) -> Result<Stop, String> {
        Ok(match self.word()? {
            "BudgetExhausted" => Stop::BudgetExhausted,
            "Yielded" => Stop::Yielded,
            "Interrupted" => Stop::Interrupted,
            "Trap" => Stop::Trap,
            "Fault" => {
                let addr = GuestAddr::new(self.number()?);
                let kind = match self.word()? {
                    "Unmapped" => MemFaultKind::Unmapped,
                    "Reserved" => MemFaultKind::Reserved,
                    "Denied" => MemFaultKind::Denied,
                    "Guarded" => MemFaultKind::Guarded,
                    "CopyOnWrite" => MemFaultKind::CopyOnWrite,
                    other => return Err(unknown("メモリの失敗", other)),
                };
                Stop::Fault(MemFault::new(addr, kind))
            }
            "Exited" => Stop::Exited(self.code()?),
            other => return Err(unknown("止まった理由", other)),
        })
    }

    /// # 契約
    /// - 拒む: `outcome_words` の形でなければ失敗
    /// - 後: `outcome_words` が書いた I/O の結果 @test(every_operation_is_recorded_and_replayed)
    /// - 変える: self.rest
    /// - 失敗: 変えうる self.rest — 読めなかった語も読み進める。読めない行は再生を止めるので、続きは読まない
    fn outcome(&mut self) -> Result<IoOutcome, String> {
        Ok(match self.word()? {
            "Done" => IoOutcome::Done { transferred: self.number()? },
            "Failed" => IoOutcome::Failed { error: HostError::new(self.number()?), transferred: self.number()? },
            "Cancelled" => IoOutcome::Cancelled { transferred: self.number()? },
            other => return Err(unknown("I/O の結果", other)),
        })
    }

    /// # 契約
    /// - 拒む: 通信路の端の名前でなければ失敗
    /// - 後: `end_word` が書いた端 @test(every_operation_is_recorded_and_replayed)
    /// - 変える: self.rest
    /// - 失敗: 変えうる self.rest — 読めなかった語も読み進める。読めない行は再生を止めるので、続きは読まない
    fn end_of_channel(&mut self) -> Result<End, String> {
        match self.word()? {
            "Send" => Ok(End::Send),
            "Receive" => Ok(End::Receive),
            other => Err(unknown("通信路の端", other)),
        }
    }
}

/// 番号 `at` の位置に持っている実行権を取り出す。
///
/// # 契約
/// - 拒む: `at` が無いか、その位置に実行権を持っていなければ `None` で、何も変えない @test(a_missing_permit_leaves_the_held_permits_as_they_were)
/// - 後: その位置の実行権を返し、位置を空ける @test(every_operation_is_recorded_and_replayed) @kani(a_held_permit_is_taken_once_from_its_place_only)
/// - 変える: held
pub(crate) fn take_permit<T>(held: &mut [Option<T>], at: Option<usize>) -> Option<T> {
    at.and_then(|at| held.get_mut(at)).and_then(Option::take)
}

/// # 契約
/// - 後: 何を読めなかったかと、その語を添えた失敗の文 @test(any_damage_to_the_text_stops_the_replay)
fn unknown(what: &str, word: &str) -> String {
    format!("知らない{what}: {word}")
}

/// 適用した結果と、受信したバイト列。
type Applied = (Result<Reply, Error>, Option<Vec<u8>>);

/// 書き込み時の複製の差し替えの行の残り (プロセス、範囲、実体、位置) を読み、行を読み終える。
///
/// # 契約
/// - 拒む: 語が読めないか、表に無い番号か、語が余れば、その理由 @test(any_damage_to_the_text_stops_the_replay)
/// - 後: `privatize_words` が書いた値 @test(every_operation_is_recorded_and_replayed)
fn privatize_args(mut w: Words<'_>, tables: &Tables) -> Result<(kome::ProcessId, GuestRange, kome::BackingId, BackingOffset), String> {
    let parsed = (w.named('p', &tables.processes)?, w.range()?, w.named('b', &tables.backings)?, BackingOffset::new(w.number()?));
    w.end()?;
    Ok(parsed)
}

/// 入力の行の内容を読んで適用する。実行権は、貸した返答の番号の位置から取り出して使う。
///
/// # 契約
/// - 前: `tables` と `held` は、この `kernel` の返答から作った @caller
/// - 拒む: 行が読めないか、表に無い番号か、手元に無い実行権を含めば、その理由 @test(any_damage_to_the_text_stops_the_replay) @test(replay_never_panics_on_arbitrary_lines)
/// - 後: `write_input` がこの行に書いた入力を `Kernel::apply` した結果と、受信したバイト列 @test(every_operation_is_recorded_and_replayed) @test(a_recording_replays_to_the_same_replies_and_state)
/// - 変える: held, kernel, keeper
/// - 失敗: 何も変えない
pub(crate) fn apply_input(
    kernel: &mut Kernel,
    keeper: &mut Timekeeper,
    tables: &Tables,
    held: &mut [Option<RunPermit>],
    line: &str,
) -> Result<Applied, String> {
    let mut w = Words { rest: line.split_ascii_whitespace() };
    let mut received = None;
    let result = match w.word()? {
        "CreateProcess" => {
            let width = match w.word()? {
                "Bits32" => AddrWidth::Bits32,
                "Bits64" => AddrWidth::Bits64,
                other => return Err(unknown("アドレスの幅", other)),
            };
            let page = PageSize::new(w.number()?).ok_or("ページの大きさではない")?;
            w.end()?;
            kernel.apply(Input::CreateProcess(width, page))
        }
        "ExitProcess" => {
            let input = Input::ExitProcess(w.named('p', &tables.processes)?, w.code()?);
            w.end()?;
            kernel.apply(input)
        }
        "SetQuota" => {
            let process = w.named('p', &tables.processes)?;
            let (mut quota, mut seen) = (Quota::UNLIMITED, Vec::new());
            for word in w.rest {
                let (name, value) = word.split_once('=').ok_or_else(|| format!("割り当てではない: {word}"))?;
                let value = value.parse().map_err(|_| format!("数ではない: {word}"))?;
                quota = quota.with_named(name, value).ok_or_else(|| format!("割り当てではない: {word}"))?;
                if seen.contains(&name) {
                    return Err(format!("割り当てが二度ある: {word}"));
                }
                seen.push(name);
            }
            let mut all = 0usize;
            quota.each(|_, _| all = all.saturating_add(1));
            if seen.len() != all {
                return Err("割り当てが足りない".to_owned());
            }
            kernel.apply(Input::SetQuota(process, quota))
        }
        "CreateThread" => {
            let process = w.named('p', &tables.processes)?;
            let start = match w.word()? {
                "Ready" => Start::Ready,
                "Suspended" => Start::Suspended,
                other => return Err(unknown("始まり方", other)),
            };
            w.end()?;
            kernel.apply(Input::CreateThread(process, start))
        }
        "ContinueThread" => {
            let input = Input::ContinueThread(w.named('t', &tables.threads)?);
            w.end()?;
            kernel.apply(input)
        }
        "SuspendThread" => {
            let input = Input::SuspendThread(w.named('t', &tables.threads)?);
            w.end()?;
            kernel.apply(input)
        }
        "UnsuspendThread" => {
            let input = Input::UnsuspendThread(w.named('t', &tables.threads)?);
            w.end()?;
            kernel.apply(input)
        }
        "TerminateThread" => {
            let input = Input::TerminateThread(w.named('t', &tables.threads)?, w.code()?);
            w.end()?;
            kernel.apply(input)
        }
        "Grant" => {
            let input = Input::Grant(w.worker()?);
            w.end()?;
            kernel.apply(input)
        }
        "GrantThread" => {
            let input = Input::GrantThread(w.worker()?, w.named('t', &tables.threads)?);
            w.end()?;
            kernel.apply(input)
        }
        "PreemptThread" => {
            let input = Input::PreemptThread(w.named('t', &tables.threads)?);
            w.end()?;
            kernel.apply(input)
        }
        "SetPriority" => {
            let input = Input::SetPriority(w.named('t', &tables.threads)?, Priority::new(w.number()?));
            w.end()?;
            kernel.apply(input)
        }
        "Relinquish" => {
            let word = w.word()?;
            let at: Option<usize> = word.strip_prefix('g').and_then(|at| at.parse().ok());
            let consumed = Budget::new(w.number()?);
            let stop = w.stop()?;
            w.end()?;
            // 行を読み終えてから取り出す。読めない行で、手元の実行権を失わない。
            let permit = take_permit(held, at).ok_or_else(|| format!("手元に無い実行権: {word}"))?;
            kernel.apply(Input::Relinquish(permit, stop, consumed))
        }
        "AbandonRun" => {
            let worker = w.worker()?;
            let word = w.word()?;
            let at: Option<usize> = word.strip_prefix('g').and_then(|at| at.parse().ok());
            w.end()?;
            // 実行権そのものは使わない (手元に残る)。表から実行の番号だけを引く。
            let (_, _, run) = at.and_then(|at| tables.permits.get(at)).ok_or_else(|| format!("貸していない実行権: {word}"))?;
            kernel.apply(Input::AbandonRun(worker, run))
        }
        "CreateObject" => {
            let process = w.named('p', &tables.processes)?;
            let mode = match w.word()? {
                "Keep" => SignalMode::Keep,
                "Consume" => SignalMode::Consume,
                other => return Err(unknown("数の減らし方", other)),
            };
            let initial = w.number()?;
            let spec = SignalSpec::new(mode, w.number()?).starting_at(initial);
            w.end()?;
            kernel.apply(Input::CreateObject(process, spec))
        }
        "RetainObject" => {
            let input = Input::RetainObject(w.named('p', &tables.processes)?, w.named('o', &tables.objects)?);
            w.end()?;
            kernel.apply(input)
        }
        "ReleaseObject" => {
            let input = Input::ReleaseObject(w.named('p', &tables.processes)?, w.named('o', &tables.objects)?);
            w.end()?;
            kernel.apply(input)
        }
        "Signal" => {
            let holder = w.named('p', &tables.processes)?;
            let object = w.named('o', &tables.objects)?;
            let op = match w.word()? {
                "Add" => SignalOp::Add(w.number()?),
                "Set" => SignalOp::Set(w.number()?),
                other => return Err(unknown("数の変更", other)),
            };
            w.end()?;
            kernel.apply(Input::Signal(holder, object, op))
        }
        "Wait" => {
            let thread = w.named('t', &tables.threads)?;
            let mode = match w.word()? {
                "Any" => WaitMode::Any,
                "All" => WaitMode::All,
                other => return Err(unknown("待ち方", other)),
            };
            let interruptible = match w.word()? {
                "Yes" => Interruptible::Yes,
                "No" => Interruptible::No,
                other => return Err(unknown("割り込みの受け付け", other)),
            };
            let deadline = match w.word()? {
                "At" => Deadline::At(w.instant()?),
                "Never" => Deadline::Never,
                other => return Err(unknown("期限", other)),
            };
            let count: usize = w.number()?;
            let mut targets = Vec::new();
            for _ in 0..count {
                targets.push(w.named('o', &tables.objects)?);
            }
            w.end()?;
            kernel.apply(Input::Wait(thread, &targets, mode, deadline, interruptible))
        }
        "InterruptWait" => {
            let input = Input::InterruptWait(w.named('t', &tables.threads)?);
            w.end()?;
            kernel.apply(input)
        }
        "CreateTimer" => {
            let input = Input::CreateTimer(w.named('p', &tables.processes)?, w.named('o', &tables.objects)?);
            w.end()?;
            kernel.apply(input)
        }
        "ArmTimer" => {
            let (timer, at) = (w.named('m', &tables.timers)?, w.instant()?);
            let period = match w.word()? {
                "-" => None,
                nanos => {
                    let nanos = nanos.parse().map_err(|_| format!("数ではない: {nanos}"))?;
                    Some(Period::new(Duration::from_nanos(nanos)).ok_or("周期が 0")?)
                }
            };
            w.end()?;
            kernel.apply(Input::ArmTimer(timer, at, period))
        }
        "DisarmTimer" => {
            let input = Input::DisarmTimer(w.named('m', &tables.timers)?);
            w.end()?;
            kernel.apply(input)
        }
        "DropTimer" => {
            let input = Input::DropTimer(w.named('m', &tables.timers)?);
            w.end()?;
            kernel.apply(input)
        }
        "Advance" => {
            let to = w.instant()?;
            w.end()?;
            kernel.apply(Input::Advance(keeper, to))
        }
        "PrepareIo" => {
            let process = w.named('p', &tables.processes)?;
            let mut links = IoLinks::NONE;
            if let Some(target) = w.optional(tables)? {
                links = links.with_target(target);
            }
            if let Some(notify) = w.optional(tables)? {
                links = links.with_notify(notify);
            }
            w.end()?;
            kernel.apply(Input::PrepareIo(process, links))
        }
        "IssueIo" => {
            let input = Input::IssueIo(w.named('i', &tables.ios)?);
            w.end()?;
            kernel.apply(input)
        }
        "CancelIo" => {
            let input = Input::CancelIo(w.named('i', &tables.ios)?);
            w.end()?;
            kernel.apply(input)
        }
        "Complete" => {
            let instance = InstanceId::new(w.number()?);
            let kind = match w.word()? {
                "Io" => CompletionKind::Io { io: w.named('i', &tables.ios)?, outcome: w.outcome()? },
                other => return Err(unknown("応答の内容", other)),
            };
            w.end()?;
            kernel.apply(Input::Complete(Completion::new(instance, kind)))
        }
        "PublishIo" => {
            let input = Input::PublishIo(w.named('i', &tables.ios)?);
            w.end()?;
            kernel.apply(input)
        }
        "ReleaseIo" => {
            let input = Input::ReleaseIo(w.named('i', &tables.ios)?);
            w.end()?;
            kernel.apply(input)
        }
        "CreateBacking" => {
            let input = Input::CreateBacking(w.named('p', &tables.processes)?, w.number()?);
            w.end()?;
            kernel.apply(input)
        }
        "RetainBacking" => {
            let input = Input::RetainBacking(w.named('p', &tables.processes)?, w.named('b', &tables.backings)?);
            w.end()?;
            kernel.apply(input)
        }
        "ReleaseBacking" => {
            let input = Input::ReleaseBacking(w.named('p', &tables.processes)?, w.named('b', &tables.backings)?);
            w.end()?;
            kernel.apply(input)
        }
        "Map" => {
            let (process, range, prot) = (w.named('p', &tables.processes)?, w.range()?, w.prot()?);
            let source = match w.word()? {
                "Reserved" => MapSource::Reserved,
                "Backing" => MapSource::Backing {
                    backing: w.named('b', &tables.backings)?,
                    offset: BackingOffset::new(w.number()?),
                },
                other => return Err(unknown("マッピングの元", other)),
            };
            w.end()?;
            kernel.apply(Input::Map(process, range, source, prot))
        }
        "Unmap" => {
            let input = Input::Unmap(w.named('p', &tables.processes)?, w.range()?);
            w.end()?;
            kernel.apply(input)
        }
        "Protect" => {
            let input = Input::Protect(w.named('p', &tables.processes)?, w.range()?, w.prot()?);
            w.end()?;
            kernel.apply(input)
        }
        "Privatize" => {
            let (owner, range, to, offset) = privatize_args(w, tables)?;
            kernel.apply(Input::Privatize(owner, range, to, offset))
        }
        "PreparePrivatize" => {
            let (owner, range, to, offset) = privatize_args(w, tables)?;
            kernel.apply(Input::PreparePrivatize(owner, range, to, offset))
        }
        "CreateChannel" => {
            let process = w.named('p', &tables.processes)?;
            let spec = match w.word()? {
                "Messages" => {
                    let count = w.number()?;
                    ChannelSpec::messages(count).each_up_to(w.number()?)
                }
                "Stream" => ChannelSpec::stream(w.number()?),
                other => return Err(unknown("通信路の形", other)),
            };
            w.end()?;
            kernel.apply(Input::CreateChannel(process, spec))
        }
        "RetainChannel" => {
            let input =
                Input::RetainChannel(w.named('p', &tables.processes)?, w.named('c', &tables.channels)?, w.end_of_channel()?);
            w.end()?;
            kernel.apply(input)
        }
        "ReleaseChannel" => {
            let input =
                Input::ReleaseChannel(w.named('p', &tables.processes)?, w.named('c', &tables.channels)?, w.end_of_channel()?);
            w.end()?;
            kernel.apply(input)
        }
        "Send" => {
            let (process, channel) = (w.named('p', &tables.processes)?, w.named('c', &tables.channels)?);
            let bytes = unhex(w.word()?)?;
            let parcel = match w.word()? {
                "-" => None,
                "Object" => Some(Parcel::Object(w.named('o', &tables.objects)?)),
                "Backing" => Some(Parcel::Backing(w.named('b', &tables.backings)?)),
                other => return Err(unknown("運ぶ資源", other)),
            };
            w.end()?;
            kernel.apply(Input::Send(process, channel, &bytes, parcel))
        }
        "Receive" => {
            let (process, channel) = (w.named('p', &tables.processes)?, w.named('c', &tables.channels)?);
            let len: usize = w.number()?;
            w.end()?;
            let mut buffer = Vec::new();
            buffer.try_reserve_exact(len).map_err(|_| format!("受信のバッファを確保できない: {len}"))?;
            buffer.resize(len, 0u8);
            let result = kernel.apply(Input::Receive(process, channel, &mut buffer));
            received = crate::received(&result, &buffer).map(<[u8]>::to_vec);
            result
        }
        "CodePages" => {
            let granule = PageSize::new(w.number()?).ok_or("ページの大きさではない")?;
            w.end()?;
            kernel.apply(Input::CodePages(granule))
        }
        "PollEffect" => {
            w.end()?;
            kernel.apply(Input::PollEffect)
        }
        other => return Err(unknown("操作", other)),
    };
    Ok((result, received))
}

#[cfg(test)]
mod tests {
    use kome::{AddrWidth, Input, InstanceId, Kernel, Limits, PageSize, Reply, Start, WorkerId};

    use super::take_permit;
    use crate::permit_key;

    #[test]
    fn a_missing_permit_leaves_the_held_permits_as_they_were() {
        let (mut kernel, _) = Kernel::new(InstanceId::new(1), Limits::DEFAULT).unwrap();
        let page = PageSize::new(4096).unwrap();
        let Ok(Reply::Process(process, _)) = kernel.apply(Input::CreateProcess(AddrWidth::Bits64, page)) else { panic!("プロセスを作れない") };
        kernel.apply(Input::CreateThread(process, Start::Ready)).unwrap();
        let Ok(Reply::Permit(Some(permit))) = kernel.apply(Input::Grant(WorkerId::new(0))) else { panic!("実行権を借りられない") };
        let key = permit_key(&permit);
        let mut held = vec![None, Some(permit)];
        let keys = |held: &[Option<kome::RunPermit>]| held.iter().map(|slot| slot.as_ref().map(permit_key)).collect::<Vec<_>>();
        // 番号が無い、表の外、空いた位置のどれでも、手元の実行権はそのまま残る。
        for at in [None, Some(2), Some(usize::MAX), Some(0)] {
            assert!(take_permit(&mut held, at).is_none());
            assert_eq!(keys(&held), vec![None, Some(key)]);
        }
        assert_eq!(take_permit(&mut held, Some(1)).as_ref().map(permit_key), Some(key));
        assert_eq!(keys(&held), vec![None, None]);
    }
}
