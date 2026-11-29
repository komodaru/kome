//! 試験の識別: cargo nextest が名乗る `crate::binary module::name` (lib の試験は `crate module::name`)。
//!
//! 同じ名前の試験 (縦断シナリオごとの `the_default_host_matches_windows` など) は、関数の名前だけでは
//! どれを指すか決まらない。契約の `@test(..)` は、名前が一つの試験しか指さないときだけ名前で書け、
//! そうでなければ識別で書く。識別はファイルの置き場と、ファイルの中の `mod` の入れ子から作る。

use proc_macro2::{TokenStream, TokenTree};

/// ファイル `path` の構文木 `file` の試験の、関数の名前と識別。
pub(super) fn ids(path: &str, file: &syn::File) -> Vec<(String, String)> {
    let Some((binary, modules)) = target(path) else { return Vec::new() };
    let mut found = Vec::new();
    let mut walk = Walk { binary: &binary, modules, found: &mut found };
    walk.items(&file.items);
    found
}

/// ファイルの置き場から、試験の binary と、ファイルが作る module の道筋。
/// `crates/C/src/a/b.rs` は (`C`, [a, b])、`crates/C/tests/t.rs` は (`C::t`, [])、
/// `crates/C/tests/t/x.rs` は (`C::t`, [x])。`lib.rs`・`main.rs`・`mod.rs` は module を足さない。
fn target(path: &str) -> Option<(String, Vec<String>)> {
    let parts: Vec<&str> = path.split('/').collect();
    let at = parts.iter().rposition(|part| *part == "src" || *part == "tests")?;
    let krate = parts.get(at.checked_sub(1)?)?;
    let rest = parts.get(at.saturating_add(1)..)?;
    let stem = |part: &str| part.strip_suffix(".rs").unwrap_or(part).to_owned();
    let mut modules: Vec<String> = rest.iter().map(|part| stem(part)).collect();
    let binary = if parts.get(at) == Some(&"tests") {
        let first = (!modules.is_empty()).then(|| modules.remove(0))?;
        format!("{krate}::{first}")
    } else {
        (*krate).to_owned()
    };
    if modules.last().is_some_and(|last| ["lib", "main", "mod"].contains(&last.as_str())) {
        modules.pop();
    }
    Some((binary, modules))
}

/// 項目をたどり、`mod` の入れ子を数える。
struct Walk<'a> {
    binary: &'a str,
    modules: Vec<String>,
    found: &'a mut Vec<(String, String)>,
}

impl Walk<'_> {
    fn items(&mut self, items: &[syn::Item]) {
        for item in items {
            match item {
                syn::Item::Fn(func) if func.attrs.iter().any(|attr| attr.path().segments.last().is_some_and(|last| last.ident == "test")) => self.add(func.sig.ident.to_string()),
                syn::Item::Mod(inner) => {
                    if let Some((_, content)) = &inner.content {
                        self.modules.push(inner.ident.to_string());
                        self.items(content);
                        self.modules.pop();
                    }
                }
                // `proptest! { #[test] fn name(..) { .. } }` の中の試験。
                syn::Item::Macro(call) => {
                    let mut names = Vec::new();
                    marked_in(call.mac.tokens.clone(), &mut names);
                    names.into_iter().for_each(|name| self.add(name));
                }
                syn::Item::Fn(_)
                | syn::Item::Const(_)
                | syn::Item::Enum(_)
                | syn::Item::ExternCrate(_)
                | syn::Item::ForeignMod(_)
                | syn::Item::Impl(_)
                | syn::Item::Static(_)
                | syn::Item::Struct(_)
                | syn::Item::Trait(_)
                | syn::Item::TraitAlias(_)
                | syn::Item::Type(_)
                | syn::Item::Union(_)
                | syn::Item::Use(_)
                | syn::Item::Verbatim(_) => {}
                _ => {}
            }
        }
    }

    fn add(&mut self, name: String) {
        let path: Vec<&str> = self.modules.iter().map(String::as_str).chain([name.as_str()]).collect();
        self.found.push((name.clone(), format!("{} {}", self.binary, path.join("::"))));
    }
}

/// マクロの中の `#[test] fn name` の名前。
fn marked_in(stream: TokenStream, out: &mut Vec<String>) {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    for (at, tree) in trees.iter().enumerate() {
        match tree {
            TokenTree::Group(group) if group.delimiter() == proc_macro2::Delimiter::Bracket => {
                let inner: Vec<TokenTree> = group.stream().into_iter().collect();
                let is_test = matches!(inner.as_slice(), [TokenTree::Ident(ident)] if ident == "test");
                let after_hash = at.checked_sub(1).and_then(|before| trees.get(before)).is_some_and(|before| matches!(before, TokenTree::Punct(punct) if punct.as_char() == '#'));
                if is_test && after_hash {
                    // 属性の後の、次の `fn` の名前。
                    let name = trees.iter().skip(at.saturating_add(1)).skip_while(|tree| !matches!(tree, TokenTree::Ident(ident) if ident == "fn")).nth(1);
                    if let Some(TokenTree::Ident(name)) = name {
                        out.push(name.to_string());
                    }
                }
            }
            TokenTree::Group(group) => marked_in(group.stream(), out),
            TokenTree::Punct(_) | TokenTree::Ident(_) | TokenTree::Literal(_) => {}
        }
    }
}
