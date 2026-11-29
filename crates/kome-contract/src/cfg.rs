//! cfg の条件の評価。

/// cfg の条件が成り立つか。試験でも Kani でもないビルドについて、分かる範囲で答える。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holds {
    /// 必ず成り立つ。
    Always,
    /// 決して成り立たない。
    Never,
    /// 他の設定 (対象の機種、機能フラグなど) による。
    Depends,
}

/// cfg の条件を、`test` と `kani` が偽のビルドについて評価する。それ以外の条件は「設定による」。
pub fn holds_outside_tests(condition: &syn::Meta) -> Holds {
    let parts = |list: &syn::MetaList| {
        list.parse_args_with(syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
            .map(|parts| parts.iter().map(holds_outside_tests).collect::<Vec<_>>())
    };
    match condition {
        syn::Meta::Path(path) if path.is_ident("test") || path.is_ident("kani") => Holds::Never,
        syn::Meta::Path(_) | syn::Meta::NameValue(_) => Holds::Depends,
        syn::Meta::List(list) => {
            let Ok(parts) = parts(list) else { return Holds::Depends };
            if list.path.is_ident("any") {
                if parts.contains(&Holds::Always) {
                    Holds::Always
                } else if parts.iter().all(|part| *part == Holds::Never) {
                    Holds::Never
                } else {
                    Holds::Depends
                }
            } else if list.path.is_ident("all") {
                if parts.contains(&Holds::Never) {
                    Holds::Never
                } else if parts.iter().all(|part| *part == Holds::Always) {
                    Holds::Always
                } else {
                    Holds::Depends
                }
            } else if list.path.is_ident("not") {
                match parts.as_slice() {
                    [Holds::Always] => Holds::Never,
                    [Holds::Never] => Holds::Always,
                    [Holds::Depends] | [] | [_, _, ..] => Holds::Depends,
                }
            } else {
                Holds::Depends
            }
        }
    }
}
