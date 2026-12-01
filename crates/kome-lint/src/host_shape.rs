//! 参照ホスト (kome-host-std) の Personality の呼び口を、構文の形 (syn) で確かめる。
//!
//! 文字列の一致や出現数ではなく、呼び出しの式と、それがどの `impl` のどの関数の中にあるかを見る。
//! 同じ意味の書き換え (改行、別名、`Personality::effect(..)` のような関連関数の形) でも同じに判定する
//! (レビュー e1a4c2c §2.8)。

use syn::visit::Visit;

/// 見つけた誤り: ファイル、行、文。
pub(crate) type Found = (String, usize, String);

/// 呼び口の型。Personality のメソッドは、この型の `impl` の中で `self.personality` に対してだけ呼ぶ。
const GATE: &str = "Live";
/// 呼び口を作る型と関数。`Live { .. }` と `self.stage.live()` はここだけに書く。
const MAKER: (&str, &str) = ("State", "live");
/// worker の一周。中の `?` は、錠の中で得た失敗を確定する呼び出しにだけ付ける。
const LOOP_FN: &str = "work_until_closed";
/// worker の一周の中で `?` を付けてよい呼び出し (錠を取る、眠る、仕事を処理する、確定する)。
const LOOP_TRIES: [&str; 4] = ["lock", "sleep", "settle", "checked"];

/// `trait Personality` のメソッドの名前。
fn personality_methods(file: &syn::File) -> Vec<String> {
    file.items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Trait(item) if item.ident == "Personality" => Some(item),
            syn::Item::Const(_) | syn::Item::Enum(_) | syn::Item::ExternCrate(_) | syn::Item::Fn(_) | syn::Item::ForeignMod(_)
                | syn::Item::Impl(_) | syn::Item::Macro(_) | syn::Item::Mod(_) | syn::Item::Static(_) | syn::Item::Struct(_)
                | syn::Item::Trait(_) | syn::Item::TraitAlias(_) | syn::Item::Type(_) | syn::Item::Union(_) | syn::Item::Use(_)
                | syn::Item::Verbatim(_) | _ => None,
        })
        .flat_map(|item| item.items.iter())
        .filter_map(|item| match item {
            syn::TraitItem::Fn(method) => Some(method.sig.ident.to_string()),
            syn::TraitItem::Const(_) | syn::TraitItem::Macro(_) | syn::TraitItem::Type(_) | syn::TraitItem::Verbatim(_) | _ => None,
        })
        .collect()
}

/// 型の最後の名前 (`Live<'_, C, P>` なら `Live`)。
fn type_name(ty: &syn::Type) -> String {
    match ty {
        syn::Type::Path(path) => path.path.segments.last().map(|segment| segment.ident.to_string()).unwrap_or_default(),
        syn::Type::Array(_) | syn::Type::BareFn(_) | syn::Type::Group(_) | syn::Type::ImplTrait(_) | syn::Type::Infer(_)
            | syn::Type::Macro(_) | syn::Type::Never(_) | syn::Type::Paren(_) | syn::Type::Ptr(_) | syn::Type::Reference(_)
            | syn::Type::Slice(_) | syn::Type::TraitObject(_) | syn::Type::Tuple(_) | syn::Type::Verbatim(_) | _ => String::new(),
    }
}

/// 式が欄 `name` を読むか (`self.personality`、`(state.stage)`)。
fn is_field(expr: &syn::Expr, name: &str) -> bool {
    match expr {
        syn::Expr::Field(field) => matches!(&field.member, syn::Member::Named(member) if member == name),
        syn::Expr::Paren(inner) => is_field(&inner.expr, name),
        syn::Expr::Reference(inner) => is_field(&inner.expr, name),
        syn::Expr::Unary(inner) => is_field(&inner.expr, name),
        syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
            | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
            | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::If(_)
            | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_)
            | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::MethodCall(_) | syn::Expr::Path(_) | syn::Expr::Range(_)
            | syn::Expr::RawAddr(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_) | syn::Expr::Struct(_) | syn::Expr::Try(_)
            | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_)
            | _ => false,
    }
}

/// 試験だけのもの (`#[cfg(test)]`) か。
fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| attr.path().is_ident("cfg") && quote::ToTokens::to_token_stream(&attr.meta).to_string().contains("test"))
}

/// 一つのファイルを歩き、呼び口の外の Personality の呼び出しを集める。
struct Calls<'a> {
    path: &'a str,
    methods: &'a [String],
    /// 今いる `impl` の型の名前。
    owner: Option<String>,
    /// 今いる関数の名前。
    func: Option<String>,
    found: Vec<Found>,
}

impl Calls<'_> {
    fn add(&mut self, span: proc_macro2::Span, message: String) {
        self.found.push((self.path.to_owned(), span.start().line, message));
    }

    fn inside(&self, owner: &str, func: Option<&str>) -> bool {
        self.owner.as_deref() == Some(owner) && func.is_none_or(|func| self.func.as_deref() == Some(func))
    }
}

impl<'ast> Visit<'ast> for Calls<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if !test_only(&node.attrs) {
            syn::visit::visit_item_mod(self, node);
        }
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if test_only(&node.attrs) {
            return;
        }
        let outer = self.owner.replace(type_name(&node.self_ty));
        syn::visit::visit_item_impl(self, node);
        self.owner = outer;
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if test_only(&node.attrs) {
            return;
        }
        let outer = (self.owner.take(), self.func.replace(node.sig.ident.to_string()));
        syn::visit::visit_item_fn(self, node);
        (self.owner, self.func) = outer;
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        let outer = self.func.replace(node.sig.ident.to_string());
        syn::visit::visit_impl_item_fn(self, node);
        self.func = outer;
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        // `Personality::effect(..)`、`P::effect(..)`、`<P as Personality<C>>::effect(..)` は Live を通らない。
        if let syn::Expr::Path(path) = &*node.func
            && let Some(last) = path.path.segments.last()
            && self.methods.iter().any(|method| last.ident == method)
            && (path.qself.is_some() || path.path.segments.len() > 1)
            && !self.inside(GATE, None)
        {
            let shown = quote::ToTokens::to_token_stream(&path.path).to_string().replace(' ', "");
            self.add(last.ident.span(), format!("Personality の `{}` を関連関数の形 (`{shown}(..)`) で呼んでいる。呼び口は {GATE} だけ (Failed を確かめずに呼べる)", last.ident));
        }
        syn::visit::visit_expr_call(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        let method = node.method.to_string();
        if self.methods.contains(&method) {
            // Personality そのもの (`x.personality`、読むだけの `x.personality()`) の上で呼べるのは、呼び口の中の `self.personality` だけ。
            let on_field = is_field(&node.receiver, "personality");
            let on_reader = matches!(&*node.receiver, syn::Expr::MethodCall(inner) if inner.method == "personality");
            if (on_field && !self.inside(GATE, None)) || on_reader {
                self.add(node.method.span(), format!("Personality の `{method}` を {GATE} の外から呼んでいる (Failed の後に呼ばない約束を型で守れない)"));
            }
        }
        // 段階を確かめて Personality を貸す `stage.live()` は、呼び口を作る関数だけが呼ぶ。
        if method == "live" && is_field(&node.receiver, "stage") && !self.inside(MAKER.0, Some(MAKER.1)) {
            self.add(node.method.span(), format!("`stage.live()` を {}::{} の外で呼んでいる。Personality は {GATE} を通して呼ぶ", MAKER.0, MAKER.1));
        }
        syn::visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_struct(&mut self, node: &'ast syn::ExprStruct) {
        if node.path.segments.last().is_some_and(|last| last.ident == GATE) && !self.inside(MAKER.0, Some(MAKER.1)) {
            self.add(node.path.segments.last().map_or_else(proc_macro2::Span::call_site, |last| last.ident.span()), format!("{GATE} を {}::{} の外で作っている (段階を確かめずに呼び口ができる)", MAKER.0, MAKER.1));
        }
        syn::visit::visit_expr_struct(self, node);
    }
}

/// `stage.rs` の形: 欄は外から見えず、Personality への書き換えられる参照を返すのは `live` だけで、`live` は
/// `Failed` で `None` を返す。
fn stage_shape(path: &str, file: &syn::File, found: &mut Vec<Found>) {
    let mut add = |line: usize, message: &str| found.push((path.to_owned(), line, message.to_owned()));
    let mut seen_struct = false;
    let mut seen_live = false;
    for item in &file.items {
        match item {
            syn::Item::Struct(item) if item.ident == "Stage" => {
                seen_struct = true;
                for field in &item.fields {
                    if !matches!(field.vis, syn::Visibility::Inherited) {
                        add(field.ident.as_ref().map_or(1, |ident| ident.span().start().line), "Stage の欄が外から見える (Failed を確かめずに Personality に届く)");
                    }
                    if type_name(&field.ty) == "bool" {
                        add(field.ident.as_ref().map_or(1, |ident| ident.span().start().line), "Stage が終わりを真偽値で持っている。Phase (Open / Closing / Failed) で持つ");
                    }
                }
            }
            syn::Item::Impl(item) if type_name(&item.self_ty) == "Stage" => {
                for member in &item.items {
                    let syn::ImplItem::Fn(func) = member else { continue };
                    let output = quote::ToTokens::to_token_stream(&func.sig.output).to_string();
                    let lends = output.contains("& mut P") || output.contains("&mut P");
                    let line = func.sig.ident.span().start().line;
                    if lends && func.sig.ident != "live" {
                        add(line, "Personality への書き換えられる参照を live の他の関数が返している");
                    }
                    if func.sig.ident == "live" {
                        seen_live = true;
                        if !refuses_failed(&func.block) {
                            add(line, "Stage::live が段階 Failed で None を返していない");
                        }
                    }
                }
            }
            syn::Item::Const(_) | syn::Item::Enum(_) | syn::Item::ExternCrate(_) | syn::Item::Fn(_) | syn::Item::ForeignMod(_)
                | syn::Item::Impl(_) | syn::Item::Macro(_) | syn::Item::Mod(_) | syn::Item::Static(_) | syn::Item::Struct(_)
                | syn::Item::Trait(_) | syn::Item::TraitAlias(_) | syn::Item::Type(_) | syn::Item::Union(_) | syn::Item::Use(_)
                | syn::Item::Verbatim(_) | _ => {}
        }
    }
    if !seen_struct || !seen_live {
        add(1, "Stage とその live を読めない");
    }
}

/// 本体のどこかに `Phase::Failed(..) => None` の枝があり、`Failed` の枝が他に無いか。
fn refuses_failed(block: &syn::Block) -> bool {
    struct Arms {
        refused: bool,
        other: bool,
    }
    impl<'ast> Visit<'ast> for Arms {
        fn visit_arm(&mut self, arm: &'ast syn::Arm) {
            let failed = match &arm.pat {
                syn::Pat::TupleStruct(pat) => pat.path.segments.last().is_some_and(|last| last.ident == "Failed"),
                syn::Pat::Const(_) | syn::Pat::Ident(_) | syn::Pat::Lit(_) | syn::Pat::Macro(_) | syn::Pat::Or(_) | syn::Pat::Paren(_)
                    | syn::Pat::Path(_) | syn::Pat::Range(_) | syn::Pat::Reference(_) | syn::Pat::Rest(_) | syn::Pat::Slice(_)
                    | syn::Pat::Struct(_) | syn::Pat::Tuple(_) | syn::Pat::Type(_) | syn::Pat::Verbatim(_) | syn::Pat::Wild(_) | _ => false,
            };
            let mentions = quote::ToTokens::to_token_stream(&arm.pat).to_string().contains("Failed");
            let none = matches!(&*arm.body, syn::Expr::Path(path) if path.path.is_ident("None"));
            if failed && none {
                self.refused = true;
            } else if mentions || matches!(arm.pat, syn::Pat::Wild(_)) {
                self.other = true;
            }
            syn::visit::visit_arm(self, arm);
        }
    }
    let mut arms = Arms { refused: false, other: false };
    arms.visit_block(block);
    arms.refused && !arms.other
}

/// worker の一周 (`work_until_closed`) の中の `?` が、決まった呼び出しにだけ付いているか。
fn loop_tries(path: &str, file: &syn::File, found: &mut Vec<Found>) {
    struct Tries<'a> {
        path: &'a str,
        within: bool,
        seen: bool,
        found: &'a mut Vec<Found>,
    }
    impl<'ast> Visit<'ast> for Tries<'_> {
        fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
            let outer = self.within;
            self.within = node.sig.ident == LOOP_FN;
            self.seen |= self.within;
            syn::visit::visit_impl_item_fn(self, node);
            self.within = outer;
        }

        fn visit_expr_try(&mut self, node: &'ast syn::ExprTry) {
            if self.within {
                let allowed = matches!(&*node.expr, syn::Expr::MethodCall(call) if LOOP_TRIES.iter().any(|name| call.method == name));
                if !allowed {
                    let shown = quote::ToTokens::to_token_stream(node).to_string();
                    self.found.push((self.path.to_owned(), node.question_token.span.start().line, format!("worker が錠の中の失敗を確定せずに返している (`{shown}`)。state.checked(..) を通す")));
                }
            }
            syn::visit::visit_expr_try(self, node);
        }
    }
    let mut tries = Tries { path, within: false, seen: false, found };
    tries.visit_file(file);
    if !tries.seen {
        found.push((path.to_owned(), 1, format!("{LOOP_FN} を読めない")));
    }
}

/// 状態 (`State`) が終わりを真偽値で持っていないか。
fn state_shape(path: &str, file: &syn::File, found: &mut Vec<Found>) {
    for item in &file.items {
        if let syn::Item::Struct(item) = item
            && item.ident == "State"
        {
            for field in &item.fields {
                if type_name(&field.ty) == "bool" {
                    found.push((path.to_owned(), field.ident.as_ref().map_or(1, |ident| ident.span().start().line), "ホストの終わりを真偽値で持っている。Phase (Open / Closing / Failed) で持つ".to_owned()));
                }
            }
        }
    }
}

/// 参照ホストの Personality の呼び口を確かめる。`host` は Personality を宣言するファイル、`stage` は段階の
/// ファイル、`files` はホストの全ての源のファイル (試験のファイルを除く)。
pub(crate) fn check(host: (&str, &str), stage: (&str, &str), files: &[(&str, &str)]) -> Vec<Found> {
    let mut found = Vec::new();
    let parse = |(path, text): (&str, &str), found: &mut Vec<Found>| match syn::parse_file(text) {
        Ok(file) => Some(file),
        Err(error) => {
            found.push((path.to_owned(), 1, format!("構文を読めない: {error}")));
            None
        }
    };
    let Some(host_file) = parse(host, &mut found) else { return found };
    let methods = personality_methods(&host_file);
    if methods.is_empty() {
        found.push((host.0.to_owned(), 1, "trait Personality のメソッドを読めない".to_owned()));
    }
    for &(path, text) in files {
        let Some(file) = parse((path, text), &mut found) else { continue };
        let mut calls = Calls { path, methods: &methods, owner: None, func: None, found: Vec::new() };
        calls.visit_file(&file);
        found.extend(calls.found);
    }
    if let Some(stage_file) = parse(stage, &mut found) {
        stage_shape(stage.0, &stage_file, &mut found);
    }
    loop_tries(host.0, &host_file, &mut found);
    state_shape(host.0, &host_file, &mut found);
    found
}
