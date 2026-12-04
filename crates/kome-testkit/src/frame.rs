//! 操作ごとの変える範囲 (契約の「変える」) と、シミュレーションでの照合。
//!
//! [`FRAMES`] は kome の操作の契約の「変える」に挙げた `Kernel` の欄を写したもので、kome-lint の
//! frames-agree が契約と照合する。シミュレーションは操作を [`FRAMES`] の名前で呼び
//! ([`crate::sim`] の `quiet` と `loud`)、操作の前後で変わった欄 ([`kome::Kernel::changed_fields`]) が、
//! 受理なら「変える」の欄の中に、拒否なら一つも無い (契約の「失敗: 何も変えない」) ことを確かめる。

use kome::{Kernel, Snapshot};

/// 一つの操作の変える範囲。
#[derive(Clone, Copy, Debug)]
pub struct Frame {
    /// `Kernel` の操作の名前。
    pub op: &'static str,
    /// 受理したときに変えてよい `Kernel` の欄 (契約の「変える」の `self.` の欄)。
    pub changes: &'static [&'static str],
}

/// 照合する操作の全て (名前の順)。
pub const FRAMES: &[Frame] = &[
    Frame { op: "abandon_run", changes: &["threads", "running", "ready", "seq", "processes", "objects", "due", "effects", "ios", "channels", "channel_bytes", "backings", "backing_bytes", "timers"] },
    Frame { op: "advance", changes: &["now", "due", "seq", "timers", "threads", "objects", "effects"] },
    Frame { op: "arm_timer", changes: &["timers", "due", "threads", "seq"] },
    Frame { op: "cancel_io", changes: &["ios", "effects"] },
    Frame { op: "code_pages", changes: &["code_sets"] },
    Frame { op: "complete", changes: &["ios", "processes", "objects", "effects"] },
    Frame { op: "continue_thread", changes: &["threads", "ready", "seq"] },
    Frame { op: "create_backing", changes: &["backings", "backing_bytes", "processes", "effects"] },
    Frame { op: "create_channel", changes: &["channels", "channel_bytes", "objects", "processes", "effects"] },
    Frame { op: "create_object", changes: &["objects", "processes", "effects"] },
    Frame { op: "create_process", changes: &["processes", "objects", "effects"] },
    Frame { op: "create_thread", changes: &["processes", "threads", "objects", "ready", "seq", "effects"] },
    Frame { op: "create_timer", changes: &["timers", "objects", "processes"] },
    Frame { op: "disarm_timer", changes: &["timers", "due", "threads"] },
    Frame { op: "drop_timer", changes: &["timers", "due", "threads", "objects", "effects", "processes"] },
    Frame { op: "exit_process", changes: &["processes", "threads", "objects", "ready", "due", "effects", "ios", "channels", "channel_bytes", "backings", "backing_bytes", "timers"] },
    Frame { op: "grant", changes: &["ready", "threads", "running", "seq"] },
    Frame { op: "grant_thread", changes: &["ready", "threads", "running", "seq"] },
    Frame { op: "interrupt_wait", changes: &["threads", "objects", "due", "timers", "effects"] },
    Frame { op: "issue_io", changes: &["ios", "effects"] },
    Frame { op: "poll_effect", changes: &["effects"] },
    Frame { op: "preempt_thread", changes: &["threads", "effects"] },
    Frame { op: "prepare_io", changes: &["ios", "objects", "processes", "effects"] },
    Frame { op: "publish_io", changes: &["ios", "objects", "threads", "due", "timers", "effects"] },
    Frame { op: "receive", changes: &["channels", "processes", "objects", "threads", "due", "timers", "effects", "backings"] },
    Frame { op: "release_backing", changes: &["processes", "backings", "backing_bytes", "effects"] },
    Frame { op: "release_channel", changes: &["processes", "channels", "channel_bytes", "objects", "threads", "due", "timers", "effects", "backings", "backing_bytes"] },
    Frame { op: "release_io", changes: &["ios", "processes", "objects", "effects"] },
    Frame { op: "release_object", changes: &["objects", "processes", "effects"] },
    Frame { op: "relinquish", changes: &["threads", "running", "ready", "seq", "processes", "objects", "due", "effects", "ios", "channels", "channel_bytes", "backings", "backing_bytes", "timers"] },
    Frame { op: "retain_backing", changes: &["backings", "processes"] },
    Frame { op: "retain_channel", changes: &["channels", "processes"] },
    Frame { op: "retain_object", changes: &["objects", "processes"] },
    Frame { op: "send", changes: &["channels", "processes", "objects", "threads", "due", "timers", "effects", "backings", "backing_bytes"] },
    Frame { op: "set_priority", changes: &["threads", "ready"] },
    Frame { op: "set_quota", changes: &["processes"] },
    Frame { op: "signal", changes: &["objects", "threads", "due", "timers", "effects"] },
    Frame { op: "suspend_thread", changes: &["threads", "ready", "effects"] },
    Frame { op: "terminate_thread", changes: &["threads", "processes", "objects", "ready", "due", "effects", "ios", "channels", "channel_bytes", "backings", "backing_bytes", "timers"] },
    Frame { op: "unsuspend_thread", changes: &["threads", "ready", "seq"] },
    Frame { op: "wait", changes: &["threads", "objects", "due", "timers", "seq", "effects"] },
];

/// 操作の結果が拒否か。拒否なら、契約の「失敗」によって状態は変わらない。
pub trait Verdict {
    /// 拒否 (`Err`、`Option` の操作なら `None`) か。
    fn refused(&self) -> bool;
}

impl<T, E> Verdict for Result<T, E> {
    fn refused(&self) -> bool {
        self.is_err()
    }
}

impl<T> Verdict for Option<T> {
    fn refused(&self) -> bool {
        self.is_none()
    }
}

/// 操作 `op` が、写し `before` からの状態 `after` へ、契約の範囲の中で変えたか。範囲の外の欄を
/// 変えていたら、その欄を挙げた理由。
///
/// # Errors
///
/// `op` が [`FRAMES`] に無い、または範囲の外の欄が変わった。
pub fn check(op: &str, refused: bool, before: &Snapshot, after: &Kernel) -> Result<(), String> {
    let frame = FRAMES.iter().find(|frame| frame.op == op).ok_or_else(|| format!("FRAMES に無い操作 {op}"))?;
    let allowed: &[&str] = if refused { &[] } else { frame.changes };
    let outside: Vec<&str> = after.changed_fields(before).iter().filter(|(name, moved)| *moved && !allowed.contains(name)).map(|(name, _)| *name).collect();
    if outside.is_empty() {
        Ok(())
    } else if refused {
        Err(format!("拒否した {op} が欄 {outside:?} を変えた (契約の「失敗: 何も変えない」に反する)"))
    } else {
        Err(format!("{op} が契約の「変える」に無い欄 {outside:?} を変えた"))
    }
}
