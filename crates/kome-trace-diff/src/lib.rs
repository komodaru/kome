//! 二つの記録 (kome-trace) を行の単位で揃えて比べる。人が不一致を調べるための表示である。
//!
//! 記録が正しく再生できるかは [`kome_trace::replay`] が決める (最初に違った行で止まり、読み飛ばさない)。
//! ここはそれを置き換えない。二つの実行の記録 (たとえば、違うホストや違う順序で動かしたもの) を並べ、
//! 最初に分かれた行と、その後でどの入力・返答が抜けたか・増えたかを、揃えた形で見せる。
//!
//! 照合値 (行末の `#…`) は先頭からの内容を繋げた値なので、一度分かれると後の全ての行で違う。比べる
//! のは照合値を外した内容で、照合値は読むときに形だけ確かめる ([`kome_trace::contents`])。ID は返答の
//! 順に付けた番号 (`p0`、`t3` …) で書かれているので、二つの実行の間で同じ名前が同じ役を指す。
//!
//! 行の揃え方は Myers の差分 (similar)。入力が一つ増えた記録でも、その後の同じ入力と返答は同じ行として
//! 揃い、増えた入力とそれに続く返答だけが `+` に出る。

use std::fmt::Write as _;

use similar::{Algorithm, DiffOp, capture_diff_slices};

/// 記録として読めない (照合値の無い行がある)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unreadable {
    /// 左の記録。
    Left,
    /// 右の記録。
    Right,
}

/// 揃えた一行。行の番号は 1 から数える。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row<'a> {
    /// 両方にある行。
    Same {
        /// 左の行の番号。
        left: usize,
        /// 右の行の番号。
        right: usize,
        /// 内容。
        text: &'a str,
    },
    /// 左だけにある行。
    Removed {
        /// 左の行の番号。
        left: usize,
        /// 内容。
        text: &'a str,
    },
    /// 右だけにある行。
    Added {
        /// 右の行の番号。
        right: usize,
        /// 内容。
        text: &'a str,
    },
}

/// 二つの記録を揃えた結果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comparison<'a> {
    rows: Vec<Row<'a>>,
}

/// 二つの記録を、照合値を外した内容で揃える。
///
/// # Errors
///
/// 照合値の無い行があれば、その記録を [`Unreadable`] で返す。
pub fn compare<'a>(left: &'a str, right: &'a str) -> Result<Comparison<'a>, Unreadable> {
    let old = kome_trace::contents(left).ok_or(Unreadable::Left)?;
    let new = kome_trace::contents(right).ok_or(Unreadable::Right)?;
    let mut rows = Vec::with_capacity(old.len().max(new.len()));
    for op in capture_diff_slices(Algorithm::Myers, &old, &new) {
        let (_, before, after) = op.as_tag_tuple();
        match op {
            DiffOp::Equal { .. } => {
                for (left, right) in before.zip(after) {
                    rows.push(Row::Same { left: left.saturating_add(1), right: right.saturating_add(1), text: pick(&old, left) });
                }
            }
            DiffOp::Delete { .. } | DiffOp::Insert { .. } | DiffOp::Replace { .. } => {
                rows.extend(before.map(|left| Row::Removed { left: left.saturating_add(1), text: pick(&old, left) }));
                rows.extend(after.map(|right| Row::Added { right: right.saturating_add(1), text: pick(&new, right) }));
            }
        }
    }
    Ok(Comparison { rows })
}

/// `lines` の `at` 番目 (差分が返した位置なので、列の中にある)。
fn pick<'a>(lines: &[&'a str], at: usize) -> &'a str {
    lines.get(at).copied().unwrap_or_default()
}

impl<'a> Comparison<'a> {
    /// 揃えた行の全て。
    #[must_use]
    pub fn rows(&self) -> &[Row<'a>] {
        &self.rows
    }

    /// 二つの記録の内容が同じか。
    #[must_use]
    pub fn same(&self) -> bool {
        self.rows.iter().all(|row| matches!(row, Row::Same { .. }))
    }

    /// 最初に分かれた所: 左と右の、まだ揃っていない最初の行の番号。片方が先に終わったなら、
    /// その側は最後の行の次の番号。同じなら `None`。
    #[must_use]
    pub fn first_difference(&self) -> Option<(usize, usize)> {
        let mut next = (1usize, 1usize);
        for row in &self.rows {
            match row {
                Row::Same { left, right, .. } => next = (left.saturating_add(1), right.saturating_add(1)),
                Row::Removed { .. } | Row::Added { .. } => return Some(next),
            }
        }
        None
    }

    /// 違う所と、その前後 `context` 行を、行の番号つきで文章にする。同じなら空。
    ///
    /// 一行は `  左 右 | 内容`、左だけの行は `- 左   | 内容`、右だけの行は `+   右 | 内容`。離れた
    /// 違いの間は `…` の行で区切る。
    #[must_use]
    pub fn render(&self, context: usize) -> String {
        let near: Vec<bool> = (0..self.rows.len())
            .map(|at| {
                let from = at.saturating_sub(context);
                let to = at.saturating_add(context).saturating_add(1).min(self.rows.len());
                self.rows.get(from..to).is_some_and(|around| around.iter().any(|row| !matches!(row, Row::Same { .. })))
            })
            .collect();
        let mut out = String::new();
        let mut gap = false;
        for (row, shown) in self.rows.iter().zip(near) {
            if !shown {
                gap = true;
                continue;
            }
            if gap && !out.is_empty() {
                out.push_str("…\n");
            }
            gap = false;
            // String への書き込みは失敗しない。
            let _ = match row {
                Row::Same { left, right, text } => writeln!(out, "  {left:>5} {right:>5} | {text}"),
                Row::Removed { left, text } => writeln!(out, "- {left:>5} {:>5} | {text}", ""),
                Row::Added { right, text } => writeln!(out, "+ {:>5} {right:>5} | {text}", ""),
            };
        }
        out
    }
}
