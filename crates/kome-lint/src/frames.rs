//! 操作ごとの変える範囲の照合 (規則 frames-agree)。
//!
//! シミュレーション (kome-testkit) は、操作の前後で変わった `Kernel` の欄が、操作の契約の
//! 「変える」の中にあることを確かめる。その表 `FRAMES` (crates/kome-testkit/src/frame.rs) が
//! 契約と食い違うと、検査は契約ではなく古い写しを確かめてしまう。ここでは次を確かめる。
//!
//! - `FRAMES` の各操作の欄が、kome の `Kernel` のその操作の契約の「変える」の `self.` の欄と
//!   集合として等しい。
//! - 欄の名前が `Kernel::changed_fields` の挙げる欄である。
//! - `FRAMES` の各操作を、シミュレーションが `quiet("op", |k| k.op(` か `loud("op", |k| k.op(` で
//!   呼ぶ (時刻を進める権利を通す操作は `|k| keeper.op(k, `)。名前と呼ぶ操作が食い違う呼び方は無い。
//!
//! 照合した操作の名前 ([`framed_ops`]) が、契約の証拠 @frame を付けてよい操作になる。

use std::collections::BTreeSet;

use crate::{Repo, Report};

pub(crate) const FRAME_RS: &str = "crates/kome-testkit/src/frame.rs";
pub(crate) const SIM_RS: &str = "crates/kome-testkit/src/sim.rs";
const KERNEL_RS: &str = "crates/kome/src/kernel.rs";
const KOME_SRC: &str = "crates/kome/src/";

/// `FRAMES` の一行: 操作の名前と欄。
struct Entry {
    line: usize,
    op: String,
    changes: BTreeSet<String>,
}

/// `Frame { op: "x", changes: &["a", "b"] },` の並び。
fn entries(text: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    for (at, line) in text.lines().enumerate() {
        let Some(rest) = line.trim().strip_prefix("Frame { op: \"") else { continue };
        let Some((op, rest)) = rest.split_once('"') else { continue };
        let Some(list) = rest.strip_prefix(", changes: &[").and_then(|rest| rest.strip_suffix("] },")) else { continue };
        let changes = list.split(',').map(|item| item.trim().trim_matches('"').to_owned()).filter(|item| !item.is_empty()).collect();
        out.push(Entry { line: at.saturating_add(1), op: op.to_owned(), changes });
    }
    out
}

/// `Kernel::changed_fields` が挙げる欄 (`("name", name != was_name)` の並び)。
fn kernel_fields(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("(\"").and_then(|rest| rest.split_once("\", ")).filter(|(name, rest)| rest.starts_with(&format!("{name} != was_{name})"))).map(|(name, _)| name.to_owned()))
        .collect()
}

/// kome の公開の操作 `op` (`    pub fn op(`) の契約の「変える」の `Kernel` の欄。`Kernel` の操作なら `self.` の、
/// 権利 (`Timekeeper` など) が `kernel: &mut Kernel` を受け取る操作なら `kernel.` の欄。見つからなければ `None`。
fn contract_changes(repo: &Repo, op: &str) -> Option<BTreeSet<String>> {
    let head = format!("    pub fn {op}(");
    for (_, text) in repo.under(KOME_SRC, ".rs") {
        let lines: Vec<&str> = text.lines().collect();
        let Some(at) = lines.iter().position(|line| line.starts_with(&head)) else { continue };
        let owner = if lines.get(at).is_some_and(|line| line.contains("kernel: &mut Kernel")) { "kernel." } else { "self." };
        let doc = lines.get(..at)?.iter().rev().take_while(|line| line.trim_start().starts_with("///") || line.trim_start().starts_with("#["));
        let changes = doc.filter_map(|line| line.trim_start().strip_prefix("/// - 変える:")).next()?;
        return Some(
            changes
                .split(',')
                .filter_map(|place| place.split_whitespace().find(|word| !word.starts_with('@')))
                .filter_map(|place| place.strip_prefix(owner))
                .map(|field| field.split(['[', '.']).next().unwrap_or(field).to_owned())
                .collect(),
        );
    }
    None
}

/// 照合つきの呼び出しの名前の後 (`, |k| k.op(` か、時刻を進める権利を通す `, |k| keeper.op(k, `) から、
/// 呼ぶ操作の名前を読む。どちらの形でもなければ `None`。
pub(crate) fn called_op(after: &str) -> Option<&str> {
    if let Some(rest) = after.strip_prefix(", |k| k.") {
        return rest.split_once('(').map(|(called, _)| called);
    }
    let rest = after.strip_prefix(", |k| keeper.")?;
    let (called, args) = rest.split_once('(')?;
    args.starts_with("k, ").then_some(called)
}

/// シミュレーションが照合つきで呼ぶ操作 (`quiet("op", |k| k.op(` か `loud(...)`)。名前と呼ぶ操作が
/// 食い違う呼び方は、食い違いとして `report` に残す。
fn calls(text: &str, report: &mut Report) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    for (at, line) in text.lines().enumerate() {
        for head in ["quiet(\"", "loud(\""] {
            let mut rest = line;
            while let Some(found) = rest.find(head) {
                rest = rest.get(found.saturating_add(head.len())..).unwrap_or("");
                let Some((name, after)) = rest.split_once('"') else { break };
                let Some(called) = called_op(after) else {
                    report.add(SIM_RS, at.saturating_add(1), format!("`{head}{name}\"` の後が `, |k| k.{name}(` か `, |k| keeper.{name}(k, ` でない"));
                    continue;
                };
                if called == name {
                    seen.insert(name.to_owned());
                } else {
                    report.add(SIM_RS, at.saturating_add(1), format!("`{name}` の範囲で `{called}` を呼んでいる"));
                }
            }
        }
    }
    seen
}

/// 規則 frames-agree。
pub(crate) fn frames_agree(repo: &Repo, report: &mut Report) {
    let fields = kernel_fields(repo.text(KERNEL_RS));
    if fields.is_empty() {
        report.add(KERNEL_RS, 1, "Kernel::changed_fields の欄の並びが読めない");
    }
    let called = calls(repo.text(SIM_RS), report);
    let entries = entries(repo.text(FRAME_RS));
    if entries.is_empty() {
        report.add(FRAME_RS, 1, "FRAMES の並びが読めない");
    }
    for entry in &entries {
        for field in entry.changes.difference(&fields) {
            report.add(FRAME_RS, entry.line, format!("{} の欄 `{field}` は Kernel の欄ではない", entry.op));
        }
        match contract_changes(repo, &entry.op) {
            None => report.add(FRAME_RS, entry.line, format!("kome に `pub fn {}` の契約の「変える」が無い", entry.op)),
            Some(contract) if contract != entry.changes => {
                report.add(FRAME_RS, entry.line, format!("{} の欄 {:?} が契約の「変える」{contract:?} と違う", entry.op, entry.changes));
            }
            Some(_) => {}
        }
        if !called.contains(&entry.op) {
            report.add(FRAME_RS, entry.line, format!("シミュレーションが {} を照合つき (quiet / loud) で呼ばない", entry.op));
        }
    }
    let listed: BTreeSet<&str> = entries.iter().map(|entry| entry.op.as_str()).collect();
    for name in &called {
        if !listed.contains(name.as_str()) {
            report.add(SIM_RS, 1, format!("照合つきで呼ぶ {name} が FRAMES に無い"));
        }
    }
}

/// 照合した操作の名前 (FRAMES にあり、シミュレーションが照合つきで呼ぶもの)。契約の @frame の相手。
pub(crate) fn framed_ops(repo: &Repo) -> BTreeSet<String> {
    let mut ignored = Report { rule: "frames-agree", findings: Vec::new() };
    let called = calls(repo.text(SIM_RS), &mut ignored);
    entries(repo.text(FRAME_RS)).into_iter().map(|entry| entry.op).filter(|op| called.contains(op)).collect()
}
