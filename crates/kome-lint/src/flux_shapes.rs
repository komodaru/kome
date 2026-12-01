//! Flux (篩型) が推論できずに内部エラーで止まる書き方を、構文の形 (syn) で見つける。
//!
//! Flux が確かめる crate (kome、kome-host-std、kome-trace の src) で、`fold` に渡す閉包の引数が
//! 組の型の分解 (`|total, (_, item)| ..`) だと、Flux の射影の推論が「impossible case reached」で
//! 止まる (2026-12-01、kome 7ce917a と a9b01d6 の CI)。要素を先に `map` で一つの値にしてから
//! `fold(0, u64::saturating_add)` に渡すか、素直な繰り返しで足す。

use syn::visit::Visit;

/// 見つけた誤り: ファイル、行、文。
pub(crate) type Found = (String, usize, String);

struct Folds {
    lines: Vec<usize>,
}

impl<'a> Visit<'a> for Folds {
    fn visit_expr_method_call(&mut self, call: &'a syn::ExprMethodCall) {
        if call.method == "fold" {
            let destructured = call.args.iter().any(|arg| if let syn::Expr::Closure(closure) = arg { closure.inputs.iter().any(destructures) } else { false });
            if destructured {
                self.lines.push(call.method.span().start().line);
            }
        }
        syn::visit::visit_expr_method_call(self, call);
    }
}

/// 引数の形が組の分解か。型の注釈 (`(a, b): (u32, u32)`)、参照 (`&(a, b)`) と括弧は外して見る。
fn destructures(pat: &syn::Pat) -> bool {
    if let syn::Pat::Type(typed) = pat {
        return destructures(&typed.pat);
    }
    if let syn::Pat::Reference(reference) = pat {
        return destructures(&reference.pat);
    }
    if let syn::Pat::Paren(paren) = pat {
        return destructures(&paren.pat);
    }
    matches!(pat, syn::Pat::Tuple(_))
}

/// `files` (Flux が確かめる crate の src) を調べる。
pub(crate) fn check(files: &[(&str, &str)]) -> Vec<Found> {
    let mut found = Vec::new();
    for (path, text) in files {
        match syn::parse_file(text) {
            Ok(file) => {
                let mut folds = Folds { lines: Vec::new() };
                folds.visit_file(&file);
                found.extend(folds.lines.into_iter().map(|line| {
                    ((*path).to_owned(), line, "`fold` の閉包が組を分解している。Flux の推論が内部エラーで止まる。先に `map` で一つの値にしてから `fold(0, u64::saturating_add)` に渡すか、繰り返しで足す".to_owned())
                }));
            }
            Err(error) => found.push(((*path).to_owned(), 1, format!("構文を読めない: {error}"))),
        }
    }
    found
}
