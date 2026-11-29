//! Rust のソースを構文として読み、規則が使う事実を集める。

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::visit::{self, Visit};
use syn::spanned::Spanned;

/// 一つのファイルから集めた事実。行番号は 1 始まり。
#[derive(Debug, Default)]
pub struct Scan {
    skip_tests: bool,
    /// 現れた識別子 (型・関数・変数・パスの要素。マクロの引数の中も含む)。
    pub idents: Vec<(String, usize)>,
    /// 呼び出したマクロの名前。
    pub macros: Vec<(String, usize)>,
    /// `static` 項目。
    pub statics: Vec<usize>,
    /// 無制限に公開されたフィールド (構造体の名前)。
    pub pub_fields: Vec<(String, usize)>,
    /// `_` だけのパターンを持つ `match` の腕。
    pub wild_arms: Vec<usize>,
    /// 終わりの無い範囲 (`a..`)。
    pub open_ranges: Vec<usize>,
    /// 狭い整数へ移した値に、後からマスク (`&`) か剰余 (`%`) をかける式。
    pub narrowed_masks: Vec<usize>,
    /// `impl Kernel` の、公開されていて `&mut self` をとるメソッド。
    pub kernel_ops: Vec<(String, usize)>,
    /// メソッド呼び出しの名前。
    pub calls: Vec<String>,
    /// 列挙型の名前と、その変種の名前。
    pub variants: Vec<(String, String)>,
    /// `allow` / `expect` / `warn` 属性 (`cfg_attr` の中も含む)。
    pub lint_attrs: Vec<(String, usize)>,
    /// 関数の名前と、付いている属性のパス。
    pub fns: Vec<(String, Vec<String>)>,
    /// 文字列リテラルの腕を持つ `match` の対応: (パターンの最後の識別子, 文字列)。
    pub string_arms: Vec<(String, String)>,
    /// 同じ素の型 (整数、真偽値) の引数を二つ以上とる、公開された関数: (関数の名前, 型, 行)。
    pub mixable: Vec<(String, String, usize)>,
}

/// `text` を読む。`skip_tests` なら `#[cfg(test)]` と `#[cfg(kani)]` の項目の中は見ない。
pub fn scan(text: &str, skip_tests: bool) -> Result<Scan, String> {
    let file = syn::parse_file(text).map_err(|error| error.to_string())?;
    let mut found = Scan { skip_tests, ..Scan::default() };
    found.visit_file(&file);
    Ok(found)
}

fn line_of(span: proc_macro2::Span) -> usize {
    span.start().line
}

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

/// 項目が、試験でも Kani でもないビルドには決して入らないか。
///
/// `#[cfg(..)]` の条件を真偽の式として評価する。`test` という名前を含むだけでは外さない:
/// `#[cfg(any(test, target_pointer_width = "64"))]` は本番のビルドにも入る。
fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr.parse_args::<syn::Meta>().is_ok_and(|condition| holds_outside_tests(&condition) == Holds::Never)
    })
}

fn idents_in(tokens: TokenStream, out: &mut Vec<(String, usize)>) {
    for tree in tokens {
        match tree {
            TokenTree::Ident(ident) => out.push((ident.to_string(), line_of(ident.span()))),
            TokenTree::Group(group) => idents_in(group.stream(), out),
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
    }
}

/// トークン列の中の `#[allow(..)]` の類を探す (マクロの定義の中は構文木にならない)。
fn lint_attrs_in(tokens: TokenStream, out: &mut Vec<(String, usize)>) {
    let mut after_hash = false;
    for tree in tokens {
        match tree {
            TokenTree::Punct(punct) if punct.as_char() == '#' || (after_hash && punct.as_char() == '!') => {
                after_hash = true;
            }
            TokenTree::Group(group) => {
                if after_hash && group.delimiter() == Delimiter::Bracket {
                    let mut names = Vec::new();
                    idents_in(group.stream(), &mut names);
                    let head = names.first().map(|(name, _)| name.as_str());
                    let through_cfg = head == Some("cfg_attr");
                    for (name, line) in &names {
                        let is_level = matches!(name.as_str(), "allow" | "expect" | "warn");
                        if is_level && (through_cfg || head == Some(name.as_str())) {
                            out.push((name.clone(), *line));
                        }
                    }
                }
                lint_attrs_in(group.stream(), out);
                after_hash = false;
            }
            TokenTree::Punct(_) | TokenTree::Ident(_) | TokenTree::Literal(_) => after_hash = false,
        }
    }
}

/// 型の中に現れる識別子。
pub fn idents_of(ty: &syn::Type, out: &mut Vec<String>) {
    let mut found = Scan::default();
    found.visit_type(ty);
    out.extend(found.idents.into_iter().map(|(name, _)| name));
}

fn last_ident(tokens: TokenStream) -> Option<String> {
    let mut names = Vec::new();
    idents_in(tokens, &mut names);
    names.pop().map(|(name, _)| name)
}

macro_rules! skipping {
    ($($method:ident($node:ty) => $walk:path;)*) => {$(
        fn $method(&mut self, node: &'ast $node) {
            if self.skip_tests && test_only(&node.attrs) {
                return;
            }
            $walk(self, node);
        }
    )*};
}

impl<'ast> Visit<'ast> for Scan {
    skipping! {
        visit_item_mod(syn::ItemMod) => visit::visit_item_mod;
        visit_item_const(syn::ItemConst) => visit::visit_item_const;
        visit_item_use(syn::ItemUse) => visit::visit_item_use;
        visit_item_type(syn::ItemType) => visit::visit_item_type;
        visit_item_trait(syn::ItemTrait) => visit::visit_item_trait;
        visit_item_macro(syn::ItemMacro) => visit::visit_item_macro;
        visit_impl_item_const(syn::ImplItemConst) => visit::visit_impl_item_const;
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if self.skip_tests && test_only(&node.attrs) {
            return;
        }
        self.note_fn(&node.sig.ident, &node.attrs);
        self.note_params(&node.vis, &node.sig);
        visit::visit_item_fn(self, node);
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if self.skip_tests && test_only(&node.attrs) {
            return;
        }
        self.note_fn(&node.sig.ident, &node.attrs);
        self.note_params(&node.vis, &node.sig);
        visit::visit_impl_item_fn(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if self.skip_tests && test_only(&node.attrs) {
            return;
        }
        let is_kernel = matches!(&*node.self_ty, syn::Type::Path(path) if path.path.is_ident("Kernel"));
        if is_kernel && node.trait_.is_none() {
            for item in &node.items {
                let syn::ImplItem::Fn(method) = item else { continue };
                if self.skip_tests && test_only(&method.attrs) {
                    continue;
                }
                let public = matches!(method.vis, syn::Visibility::Public(_));
                let mutates = method.sig.receiver().is_some_and(|receiver| receiver.mutability.is_some());
                if public && mutates {
                    self.kernel_ops.push((method.sig.ident.to_string(), line_of(method.sig.ident.span())));
                }
            }
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_static(&mut self, node: &'ast syn::ItemStatic) {
        if self.skip_tests && test_only(&node.attrs) {
            return;
        }
        self.statics.push(line_of(node.ident.span()));
        visit::visit_item_static(self, node);
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        if self.skip_tests && test_only(&node.attrs) {
            return;
        }
        for field in &node.fields {
            if matches!(field.vis, syn::Visibility::Public(_)) {
                let line = field.ident.as_ref().map_or_else(|| line_of(node.ident.span()), |ident| line_of(ident.span()));
                self.pub_fields.push((node.ident.to_string(), line));
            }
        }
        visit::visit_item_struct(self, node);
    }

    fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
        if self.skip_tests && test_only(&node.attrs) {
            return;
        }
        for variant in &node.variants {
            self.variants.push((node.ident.to_string(), variant.ident.to_string()));
        }
        visit::visit_item_enum(self, node);
    }

    fn visit_ident(&mut self, node: &'ast proc_macro2::Ident) {
        self.idents.push((node.to_string(), line_of(node.span())));
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        if let Some(last) = node.path.segments.last() {
            self.macros.push((last.ident.to_string(), line_of(last.ident.span())));
        }
        idents_in(node.tokens.clone(), &mut self.idents);
        lint_attrs_in(node.tokens.clone(), &mut self.lint_attrs);
        visit::visit_macro(self, node);
    }

    fn visit_attribute(&mut self, node: &'ast syn::Attribute) {
        let line = node.path().segments.first().map_or(1, |segment| line_of(segment.ident.span()));
        for level in ["allow", "expect", "warn"] {
            if node.path().is_ident(level) {
                self.lint_attrs.push((level.to_owned(), line));
            }
        }
        if node.path().is_ident("cfg_attr")
            && let syn::Meta::List(list) = &node.meta
        {
            let mut names = Vec::new();
            idents_in(list.tokens.clone(), &mut names);
            for (name, line) in names {
                if matches!(name.as_str(), "allow" | "expect" | "warn") {
                    self.lint_attrs.push((name, line));
                }
            }
        }
        visit::visit_attribute(self, node);
    }

    fn visit_arm(&mut self, node: &'ast syn::Arm) {
        if let syn::Pat::Wild(wild) = &node.pat {
            self.wild_arms.push(line_of(wild.underscore_token.span));
        }
        if let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(text), .. }) = &*node.body
            && let Some(name) = last_ident(quote_pat(&node.pat))
        {
            self.string_arms.push((name, text.value()));
        }
        visit::visit_arm(self, node);
    }

    fn visit_expr_range(&mut self, node: &'ast syn::ExprRange) {
        if node.start.is_some() && node.end.is_none() {
            let span = match &node.limits {
                syn::RangeLimits::HalfOpen(dots) => dots.spans[0],
                syn::RangeLimits::Closed(dots) => dots.spans[0],
            };
            self.open_ranges.push(line_of(span));
        }
        visit::visit_expr_range(self, node);
    }

    fn visit_expr_binary(&mut self, node: &'ast syn::ExprBinary) {
        let masks = matches!(node.op, syn::BinOp::BitAnd(_) | syn::BinOp::Rem(_) | syn::BinOp::BitAndAssign(_) | syn::BinOp::RemAssign(_));
        if masks && (narrowed(&node.left) || narrowed(&node.right)) {
            self.narrowed_masks.push(line_of(node.op.span()));
        }
        visit::visit_expr_binary(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        self.calls.push(node.method.to_string());
        visit::visit_expr_method_call(self, node);
    }
}

/// 式が、狭い整数への `try_from` を (メソッドの連なりや括弧を通して) そのまま値にするか。
/// `usize::try_from(n).unwrap_or(usize::MAX)` は、32 ビットの対象で `n` の下位を失う。
fn narrowed(expr: &syn::Expr) -> bool {
    const NARROW: [&str; 8] = ["usize", "isize", "u32", "i32", "u16", "i16", "u8", "i8"];
    if let syn::Expr::Paren(inner) = expr {
        return narrowed(&inner.expr);
    }
    if let syn::Expr::Group(inner) = expr {
        return narrowed(&inner.expr);
    }
    if let syn::Expr::Try(inner) = expr {
        return narrowed(&inner.expr);
    }
    if let syn::Expr::MethodCall(call) = expr {
        return narrowed(&call.receiver);
    }
    let syn::Expr::Call(call) = expr else { return false };
    let syn::Expr::Path(path) = &*call.func else { return false };
    let segments: Vec<String> = path.path.segments.iter().map(|segment| segment.ident.to_string()).collect();
    matches!(segments.as_slice(), [ty, function] if function == "try_from" && NARROW.contains(&ty.as_str()))
}

/// パターンが単純なパス (`Invariant::RunQueue`) なら、そのトークン列。
fn quote_pat(pat: &syn::Pat) -> TokenStream {
    let mut out = TokenStream::new();
    if let syn::Pat::Path(path) = pat {
        for segment in &path.path.segments {
            out.extend([TokenTree::Ident(segment.ident.clone())]);
        }
    }
    out
}

impl Scan {
    fn note_fn(&mut self, name: &proc_macro2::Ident, attrs: &[syn::Attribute]) {
        let paths = attrs
            .iter()
            .map(|attr| attr.path().segments.iter().map(|s| s.ident.to_string()).collect::<Vec<_>>().join("::"))
            .collect();
        self.fns.push((name.to_string(), paths));
    }

    /// 公開された関数が、同じ素の型の引数を二つ以上とるなら記録する。
    fn note_params(&mut self, vis: &syn::Visibility, sig: &syn::Signature) {
        if !matches!(vis, syn::Visibility::Public(_)) {
            return;
        }
        let mut seen: Vec<String> = Vec::new();
        for input in &sig.inputs {
            let syn::FnArg::Typed(typed) = input else { continue };
            let syn::Type::Path(path) = &*typed.ty else { continue };
            let Some(name) = path.path.get_ident().map(ToString::to_string) else { continue };
            if !PLAIN.contains(&name.as_str()) {
                continue;
            }
            if seen.contains(&name) {
                self.mixable.push((sig.ident.to_string(), name, line_of(sig.ident.span())));
                return;
            }
            seen.push(name);
        }
    }
}

/// 意味を持たない素の型。同じものが二つ並ぶと、取り違えてもコンパイルが通る。
const PLAIN: [&str; 14] =
    ["bool", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "char"];
