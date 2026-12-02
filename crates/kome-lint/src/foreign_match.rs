//! 外の crate の列挙 (syn の `Expr`・`Type`・`Pat` など) への `match` を、構文の形 (syn) で見る
//! (レビュー 40582d5 §8)。
//!
//! syn の列挙は `#[non_exhaustive]` で、`match` には必ず `_` の腕が要る。`clippy::wildcard_enum_match_arm` を
//! 通すために残りの形を全て並べても、`| _` が新しい形を黙って受けるので、網羅の保証は増えない。区別する形が
//! 少ないとき (三つ以下) は `if let` か `let .. else` で書く。区別する形が多い `match` だけが、残りを並べた腕を持てる。
//!
//! 見るもの: `_` を含む腕が外の列挙の形を `LISTED` 個以上並べ、他の腕が区別する形が `FEW` 個以下の `match`。
//! 見ないもの: 自前の列挙 (`_` の腕は clippy が止める)、`matches!` の中、並べた形が `LISTED` 個より少ない腕。

use syn::spanned::Spanned;
use syn::visit::Visit;

/// 見つけた誤り: ファイル、行、文。
pub(crate) type Found = (String, usize, String);

/// 残りを並べた腕とみなす、並べた形の数。
const LISTED: usize = 8;
/// これ以下の数の形しか区別しない `match` は `if let` で書く。
const FEW: usize = 3;

/// 型が外の crate の列挙か (`syn::Expr::Call` のように、`syn` で始まる三つの区切りの道)。
fn foreign_variant(path: &syn::Path) -> Option<String> {
    let names: Vec<String> = path.segments.iter().map(|segment| segment.ident.to_string()).collect();
    if let [krate, ty, variant] = names.as_slice()
        && krate == "syn"
    {
        return Some(format!("{ty}::{variant}"));
    }
    None
}

/// 形が並べる外の列挙の形と、`_` を含むか。
fn variants(pat: &syn::Pat, out: &mut Vec<String>) -> bool {
    if let syn::Pat::Or(or) = pat {
        let mut wild = false;
        for case in &or.cases {
            wild |= variants(case, out);
        }
        return wild;
    }
    if let syn::Pat::Wild(_) = pat {
        return true;
    }
    if let syn::Pat::TupleStruct(tuple) = pat
        && let Some(variant) = foreign_variant(&tuple.path)
    {
        out.push(variant);
    }
    if let syn::Pat::Path(path) = pat
        && let Some(variant) = foreign_variant(&path.path)
    {
        out.push(variant);
    }
    false
}

struct Matches {
    lines: Vec<(usize, usize)>,
}

impl<'a> Visit<'a> for Matches {
    fn visit_expr_match(&mut self, node: &'a syn::ExprMatch) {
        let mut listed = 0usize;
        let mut handled: Vec<String> = Vec::new();
        for arm in &node.arms {
            let mut seen = Vec::new();
            if variants(&arm.pat, &mut seen) && seen.len() >= LISTED {
                listed = seen.len();
            } else {
                handled.extend(seen);
            }
        }
        handled.sort();
        handled.dedup();
        if listed > 0 && handled.len() <= FEW {
            self.lines.push((node.match_token.span().start().line, handled.len()));
        }
        syn::visit::visit_expr_match(self, node);
    }
}

/// `files` を調べる。
pub(crate) fn check(files: &[(&str, &str)]) -> Vec<Found> {
    let mut found = Vec::new();
    for (path, text) in files {
        match syn::parse_file(text) {
            Ok(file) => {
                let mut matches = Matches { lines: Vec::new() };
                matches.visit_file(&file);
                found.extend(matches.lines.into_iter().map(|(line, handled)| {
                    (
                        (*path).to_owned(),
                        line,
                        format!("外の列挙への `match` が {handled} 個の形しか区別しないのに、残りの形を並べている (`| _` があるので網羅の保証は増えない)。`if let` で書く"),
                    )
                }));
            }
            Err(error) => found.push(((*path).to_owned(), 1, format!("構文を読めない: {error}"))),
        }
    }
    found
}
