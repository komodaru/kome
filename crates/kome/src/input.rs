//! [`Kernel`] に入る情報を一つの型で表したもの。
//!
//! 状態を変える操作は、すべて [`Input`] の一つの値として表せる。[`Kernel::apply`] は
//! それを対応するメソッドへ渡すだけである。記録・再生と決定的シミュレーションは、
//! 初期状態と `Input` の列から同じ状態と同じ返答の列を得る。
//!
//! [`crate::Effect`] の取り出し ([`Input::PollEffect`]) も入力である。取り出すと `Effect` の
//! 席が空き、後の操作が受理されるかどうかが変わるので、いつ取り出したかを入力の列が持つ。
//!
//! 参照だけの問い合わせ (`translate`、`next_deadline`、`peek_effect` など) は状態を
//! 変えないので、ここには無い。`&mut self` をとる公開の操作が全てここにあることは、lint
//! `operations-covered` が確かめる。

use crate::addr::{AddrWidth, BackingOffset, GuestRange, PageSize, Prot};
use crate::effect::{Completion, Effect};
use crate::error::Error;
use crate::fast::CodePages;
use crate::id::{BackingId, ChannelId, IoId, ObjectId, ProcessId, ThreadId, TimerId};
use crate::io::{CancelReply, IoLinks, IoOutcome, IoSettled};
use crate::ipc::{ChannelCreated, ChannelSpec, End, Parcel, Received, Sent};
use crate::kernel::Kernel;
use crate::mem::{MapGen, MapSource};
use crate::object::{SignalOp, SignalSpec};
use crate::process::{ExitCode, Quota};
use crate::sched::{Budget, NotRelinquished, Priority, RunGen, RunPermit, Stop, ThreadFate, WorkerId};
use crate::thread::Start;
use crate::time::{Deadline, Instant, Period};
use crate::timer::{Advanced, Timekeeper};
use crate::wait::{Interruptible, WaitMode, WaitStart};

/// 状態を変える一つの操作。各項目は同名の [`Kernel`] のメソッドに対応し、引数の順も同じである。
#[derive(Debug, PartialEq, Eq)]
pub enum Input<'a> {
    /// [`Kernel::create_process`]
    CreateProcess(AddrWidth, PageSize),
    /// [`Kernel::exit_process`]
    ExitProcess(ProcessId, ExitCode),
    /// [`Kernel::set_quota`]
    SetQuota(ProcessId, Quota),
    /// [`Kernel::create_thread`]
    CreateThread(ProcessId, Start),
    /// [`Kernel::continue_thread`]
    ContinueThread(ThreadId),
    /// [`Kernel::suspend_thread`]
    SuspendThread(ThreadId),
    /// [`Kernel::unsuspend_thread`]
    UnsuspendThread(ThreadId),
    /// [`Kernel::terminate_thread`]
    TerminateThread(ThreadId, ExitCode),
    /// [`Kernel::grant`]
    Grant(WorkerId),
    /// [`Kernel::grant_thread`]
    GrantThread(WorkerId, ThreadId),
    /// [`Kernel::preempt_thread`]
    PreemptThread(ThreadId),
    /// [`Kernel::set_priority`]
    SetPriority(ThreadId, Priority),
    /// [`Kernel::relinquish`]
    Relinquish(RunPermit, Stop, Budget),
    /// [`Kernel::abandon_run`]
    AbandonRun(WorkerId, RunGen),
    /// [`Kernel::create_object`]
    CreateObject(ProcessId, SignalSpec),
    /// [`Kernel::retain_object`]
    RetainObject(ProcessId, ObjectId),
    /// [`Kernel::release_object`]
    ReleaseObject(ProcessId, ObjectId),
    /// [`Kernel::signal`]
    Signal(ProcessId, ObjectId, SignalOp),
    /// [`Kernel::wait`]
    Wait(ThreadId, &'a [ObjectId], WaitMode, Deadline, Interruptible),
    /// [`Kernel::interrupt_wait`]
    InterruptWait(ThreadId),
    /// [`Kernel::create_timer`]
    CreateTimer(ProcessId, ObjectId),
    /// [`Kernel::arm_timer`]
    ArmTimer(TimerId, Instant, Option<Period>),
    /// [`Kernel::disarm_timer`]
    DisarmTimer(TimerId),
    /// [`Kernel::drop_timer`]
    DropTimer(TimerId),
    /// [`crate::Timekeeper::advance`] (時刻を進める権利を借りて渡す)
    Advance(&'a mut Timekeeper, Instant),
    /// [`Kernel::prepare_io`]
    PrepareIo(ProcessId, IoLinks),
    /// [`Kernel::issue_io`]
    IssueIo(IoId),
    /// [`Kernel::cancel_io`]
    CancelIo(IoId),
    /// [`Kernel::complete`]
    Complete(Completion),
    /// [`Kernel::publish_io`]
    PublishIo(IoId),
    /// [`Kernel::release_io`]
    ReleaseIo(IoId),
    /// [`Kernel::create_backing`]
    CreateBacking(ProcessId, u64),
    /// [`Kernel::retain_backing`]
    RetainBacking(ProcessId, BackingId),
    /// [`Kernel::release_backing`]
    ReleaseBacking(ProcessId, BackingId),
    /// [`Kernel::map`]
    Map(ProcessId, GuestRange, MapSource, Prot),
    /// [`Kernel::unmap`]
    Unmap(ProcessId, GuestRange),
    /// [`Kernel::protect`]
    Protect(ProcessId, GuestRange, Prot),
    /// [`Kernel::privatize`] (内容は写さない。ホストは [`crate::privatize_observed`] で写してから差し替える。
    /// 記録の再生は kome の状態だけを作り直すので、内容を写さない)
    Privatize(ProcessId, GuestRange, BackingId, BackingOffset),
    /// [`Kernel::prepare_privatize`]
    PreparePrivatize(ProcessId, GuestRange, BackingId, BackingOffset),
    /// [`Kernel::create_channel`]
    CreateChannel(ProcessId, ChannelSpec),
    /// [`Kernel::retain_channel`]
    RetainChannel(ProcessId, ChannelId, End),
    /// [`Kernel::release_channel`]
    ReleaseChannel(ProcessId, ChannelId, End),
    /// [`Kernel::send`]
    Send(ProcessId, ChannelId, &'a [u8], Option<Parcel>),
    /// [`Kernel::receive`]
    Receive(ProcessId, ChannelId, &'a mut [u8]),
    /// [`Kernel::code_pages`]
    CodePages(PageSize),
    /// [`Kernel::poll_effect`]
    PollEffect,
}

/// 操作への返答。
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// 返す値の無い操作が済んだ。
    Done,
    /// プロセスと、その終了通知の資源を作った。
    Process(ProcessId, ObjectId),
    /// スレッドと、その終了通知の資源を作った。
    Thread(ThreadId, ObjectId),
    /// 待機可能な資源を作った。
    Object(ObjectId),
    /// 実体を登録した。
    Backing(BackingId),
    /// タイマを作った。
    Timer(TimerId),
    /// I/O 要求を準備した。
    Io(IoId),
    /// 実行権を貸した。実行可能なスレッドが無ければ `None`。
    Permit(Option<RunPermit>),
    /// 変える前の割り当て。
    Quota(Quota),
    /// 変える前の優先度。
    Priority(Priority),
    /// 実行権を受け取った後のスレッド。
    Fate(ThreadFate),
    /// 実行権を受理する前に拒否した。状態は変わっていない。実行権と理由を返す。
    Returned(RunPermit, Error),
    /// 取り出した `Effect`。無ければ `None`。
    Effect(Option<Effect>),
    /// 変更前の数 (信号の数、停止要求の数)、外したバイト数。
    Count(u64),
    /// 時刻を進めた結果。
    Advanced(Advanced),
    /// タイマが設定されていたか。
    WasArmed(bool),
    /// 待機の始まり方。
    Wait(WaitStart),
    /// 取消の受け付け方。
    Cancel(CancelReply),
    /// 確定した終端結果。
    Settled(IoSettled),
    /// 公開した終端結果。
    Outcome(IoOutcome),
    /// 変更後のアドレス空間の世代。
    Generation(MapGen),
    /// 通信路を作った。
    Channel(ChannelCreated),
    /// 送信の結果。
    Sent(Sent),
    /// 受信の結果。
    Received(Received),
    /// 発行したコードの頁の集まり。
    CodePages(CodePages),
}

impl Kernel {
    /// 一つの操作を適用する。
    ///
    /// # 契約
    /// - 拒む: その操作のメソッドが拒むときと同じ値。実行権の返却の拒否は失敗ではなく `Returned` で返す @test(apply_is_the_same_as_calling_the_method)
    /// - 後: その操作のメソッドを呼んだのと同じ状態と返答 (`Receive` は渡したバッファへ書く) @test(apply_is_the_same_as_calling_the_method)
    /// - 変える: self
    /// - 失敗: 何も変えない @test(every_property_holds_for_any_operation_sequence)
    /// - 順序: 操作のメソッドと同じ @test(apply_is_the_same_as_calling_the_method)
    /// - 不変: 全ての不変条件を保つ @inv(RUN-1) @inv(RUN-2) @inv(ID-1) @inv(IO-1) @inv(IPC-1) @inv(WAIT-1) @inv(WAIT-2) @inv(MEM-1) @inv(MEM-2) @inv(MEM-3) @inv(FX-1) @inv(OBJ-1) @inv(TIME-1) @inv(PROC-1) @inv(ERR-1)
    pub fn apply(&mut self, input: Input<'_>) -> Result<Reply, Error> {
        Ok(match input {
            Input::CreateProcess(width, page) => {
                let (process, exit) = self.create_process(width, page)?;
                Reply::Process(process, exit)
            }
            Input::ExitProcess(process, code) => self.exit_process(process, code).map(|()| Reply::Done)?,
            Input::SetQuota(process, quota) => Reply::Quota(self.set_quota(process, quota)?),
            Input::CreateThread(process, start) => {
                let (thread, exit) = self.create_thread(process, start)?;
                Reply::Thread(thread, exit)
            }
            Input::ContinueThread(thread) => self.continue_thread(thread).map(|()| Reply::Done)?,
            Input::SuspendThread(thread) => Reply::Count(u64::from(self.suspend_thread(thread)?)),
            Input::UnsuspendThread(thread) => Reply::Count(u64::from(self.unsuspend_thread(thread)?)),
            Input::TerminateThread(thread, code) => self.terminate_thread(thread, code).map(|()| Reply::Done)?,
            Input::Grant(worker) => Reply::Permit(self.grant(worker)?),
            Input::GrantThread(worker, thread) => Reply::Permit(Some(self.grant_thread(worker, thread)?)),
            Input::PreemptThread(thread) => self.preempt_thread(thread).map(|()| Reply::Done)?,
            Input::SetPriority(thread, priority) => Reply::Priority(self.set_priority(thread, priority)?),
            Input::Relinquish(permit, stop, consumed) => match self.relinquish(permit, stop, consumed) {
                Ok(fate) => Reply::Fate(fate),
                Err(NotRelinquished::Rejected(permit, reason)) => Reply::Returned(permit, reason),
                Err(NotRelinquished::Failed(error)) => return Err(error),
            },
            Input::AbandonRun(worker, run) => Reply::Fate(self.abandon_run(worker, run)?),
            Input::CreateObject(process, spec) => Reply::Object(self.create_object(process, spec)?),
            Input::RetainObject(process, object) => self.retain_object(process, object).map(|()| Reply::Done)?,
            Input::ReleaseObject(process, object) => self.release_object(process, object).map(|()| Reply::Done)?,
            Input::Signal(process, object, op) => Reply::Count(self.signal(process, object, op)?),
            Input::Wait(thread, targets, mode, deadline, interruptible) => {
                Reply::Wait(self.wait(thread, targets, mode, deadline, interruptible)?)
            }
            Input::InterruptWait(thread) => self.interrupt_wait(thread).map(|()| Reply::Done)?,
            Input::CreateTimer(process, object) => Reply::Timer(self.create_timer(process, object)?),
            Input::ArmTimer(timer, at, period) => self.arm_timer(timer, at, period).map(|()| Reply::Done)?,
            Input::DisarmTimer(timer) => Reply::WasArmed(self.disarm_timer(timer)?),
            Input::DropTimer(timer) => self.drop_timer(timer).map(|()| Reply::Done)?,
            Input::Advance(keeper, to) => Reply::Advanced(Timekeeper::advance(keeper, self, to)?),
            Input::PrepareIo(process, links) => Reply::Io(self.prepare_io(process, links)?),
            Input::IssueIo(io) => self.issue_io(io).map(|()| Reply::Done)?,
            Input::CancelIo(io) => Reply::Cancel(self.cancel_io(io)?),
            Input::Complete(completion) => Reply::Settled(self.complete(completion)?),
            Input::PublishIo(io) => Reply::Outcome(self.publish_io(io)?),
            Input::ReleaseIo(io) => self.release_io(io).map(|()| Reply::Done)?,
            Input::CreateBacking(process, len) => Reply::Backing(self.create_backing(process, len)?),
            Input::RetainBacking(process, backing) => {
                self.retain_backing(process, backing).map(|()| Reply::Done)?
            }
            Input::ReleaseBacking(process, backing) => {
                self.release_backing(process, backing).map(|()| Reply::Done)?
            }
            Input::Map(process, range, source, prot) => Reply::Generation(self.map(process, range, source, prot)?),
            Input::Unmap(process, range) => Reply::Count(self.unmap(process, range)?),
            Input::Protect(process, range, prot) => Reply::Generation(self.protect(process, range, prot)?),
            Input::Privatize(process, range, backing, offset) => Reply::Generation(self.privatize(process, range, backing, offset)?),
            Input::PreparePrivatize(process, range, backing, offset) => self.prepare_privatize(process, range, backing, offset).map(|()| Reply::Done)?,
            Input::CreateChannel(process, spec) => Reply::Channel(self.create_channel(process, spec)?),
            Input::RetainChannel(process, channel, end) => {
                self.retain_channel(process, channel, end).map(|()| Reply::Done)?
            }
            Input::ReleaseChannel(process, channel, end) => {
                self.release_channel(process, channel, end).map(|()| Reply::Done)?
            }
            Input::Send(process, channel, bytes, parcel) => Reply::Sent(self.send(process, channel, bytes, parcel)?),
            Input::Receive(process, channel, buffer) => Reply::Received(self.receive(process, channel, buffer)?),
            Input::CodePages(granule) => Reply::CodePages(self.code_pages(granule)?),
            Input::PollEffect => Reply::Effect(self.poll_effect()),
        })
    }
}
