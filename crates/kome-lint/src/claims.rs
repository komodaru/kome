//! 文書とコメントが、実装の保証より強いことを書いていないかを、文ごとに確かめる (レビュー 3c0c986 §1)。
//!
//! 一つの主張 ([`Claim`]) は「この語を含む文は、あの語も含む」という形をとる。例えば、錠を持つ時間の上限を
//! 匂わせる文 (「抑え」「によらない」) は、上限を保証しないことも書く。文は「。」で区切り、コメントは
//! 続く行をつなげ、Markdown は段落の行をつなげてから区切るので、文が行をまたいでも見落とさない。

use crate::{Repo, Report};

/// 一つの主張。
pub(crate) struct Claim {
    /// 見るファイルの接尾辞 (`.rs` か `.md`) か、ファイルのパス。
    pub(crate) scope: &'static [&'static str],
    /// 文がこれを全て含めば、この主張の対象。
    pub(crate) when: &'static [&'static str],
    /// 空でなければ、文がこのどれかも含むときだけ対象。
    pub(crate) bound: &'static [&'static str],
    /// 対象の文が含まなければならない語 (どれか一つ)。
    pub(crate) needs: &'static [&'static str],
    /// 何を守るか。
    pub(crate) why: &'static str,
}

/// 文書とコメントが守る主張。
pub(crate) const CLAIMS: [Claim; 3] = [
    Claim {
        scope: &[".rs", ".md"],
        when: &["錠を持つ時間"],
        bound: &["抑え", "によらない", "比例しない", "目安の分", "上限"],
        needs: &["保証しない", "上限ではない"],
        why: "参照ホストは錠を持つ時間の上限を保証しない (同じ時刻の期限、周期のまとめ処理、頼まれた仕事が足す期限と仕事、callback の時間で目安を超えうる)。上限に触れる文は、同じ文に「保証しない」か「上限ではない」と書く",
    },
    Claim {
        scope: &[".rs", ".md"],
        when: &["まとめ"],
        bound: &["一回の仕事", "一回の手数"],
        needs: &["O(D + T log T)"],
        why: "周期タイマのまとめ処理一回の手数は O(D + T log T) (D は期限の列の長さ、T は進めるタイマの数)。列の長さだけに比例するとは書かない",
    },
    Claim {
        scope: &[".rs", ".md"],
        when: &["錠を放した後", "期限が残"],
        bound: &[],
        needs: &["more"],
        why: "錠を放した後に期限が残らないのは、処理を終えて戻る時点 (最後の settle の more が偽) だけで、続けるために錠を譲る途中 (more が真) では残りうる。どちらの時点かを同じ文に書く",
    },
];

/// 全ての主張を確かめる。
pub(crate) fn claims_match(repo: &Repo, report: &mut Report) {
    for (path, text) in repo.all() {
        if path.starts_with("crates/kome-lint/") {
            continue;
        }
        let blocks = if path.ends_with(".rs") { comment_blocks(text) } else if path.ends_with(".md") { paragraphs(text) } else { continue };
        for claim in &CLAIMS {
            if !claim.scope.iter().any(|scope| path.ends_with(scope)) {
                continue;
            }
            for (line, block) in &blocks {
                for sentence in block.split('。') {
                    if broken(claim, sentence) {
                        report.add(path, *line, format!("{} (文: {})", claim.why, sentence.trim()));
                    }
                }
            }
        }
    }
}

/// 文が主張を破っているか。
fn broken(claim: &Claim, sentence: &str) -> bool {
    claim.when.iter().all(|word| sentence.contains(word))
        && (claim.bound.is_empty() || claim.bound.iter().any(|word| sentence.contains(word)))
        && !claim.needs.iter().any(|word| sentence.contains(word))
}

/// Rust のコメント (`//`、`///`、`//!`) の続く行をつないだもの。行番号は最初の行 (1 始まり)。
fn comment_blocks(text: &str) -> Vec<(usize, String)> {
    let mut blocks: Vec<(usize, String)> = Vec::new();
    let mut open = false;
    for (at, line) in text.lines().enumerate() {
        let Some((_, comment)) = line.split_once("//") else {
            open = false;
            continue;
        };
        // 行の途中のコメントも、コードの後ろのコメントも数えるが、文字列の中の `//` は読み違えうるので、
        // 行がコメントで始まるものだけをつなぐ。
        if !line.trim_start().starts_with("//") {
            open = false;
            continue;
        }
        let comment = comment.trim_start_matches(['/', '!']).trim();
        match blocks.last_mut() {
            Some((_, block)) if open => block.push_str(comment),
            _ => blocks.push((at.saturating_add(1), comment.to_owned())),
        }
        open = true;
    }
    blocks
}

/// Markdown の段落 (空行で区切った行のまとまり) の行をつないだもの。行番号は最初の行 (1 始まり)。
fn paragraphs(text: &str) -> Vec<(usize, String)> {
    let mut blocks: Vec<(usize, String)> = Vec::new();
    let mut open = false;
    for (at, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            open = false;
            continue;
        }
        match blocks.last_mut() {
            Some((_, block)) if open => block.push_str(line),
            _ => blocks.push((at.saturating_add(1), line.to_owned())),
        }
        open = true;
    }
    blocks
}
