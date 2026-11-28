//! 本体をたどる: ブロック、束縛と別名、マクロ、失敗で抜ける位置。

use super::*;

impl<'a> Flow<'a> {
    pub(super) fn block(&mut self, block: &syn::Block, wrote: bool, tail: bool) -> bool {
        let mut wrote = wrote;
        let count = block.stmts.len();
        for (at, stmt) in block.stmts.iter().enumerate() {
            let last = at.saturating_add(1) == count;
            wrote = match stmt {
                syn::Stmt::Local(local) => {
                    let mut now = wrote;
                    if let Some(init) = &local.init {
                        now = self.expr(&init.expr, now, false);
                        self.bind(&local.pat, &init.expr);
                        if let Some((_, diverge)) = &init.diverge {
                            let _ = self.expr(diverge, now, tail);
                        }
                    }
                    now
                }
                syn::Stmt::Expr(expr, semi) => self.expr(expr, wrote, tail && last && semi.is_none()),
                syn::Stmt::Macro(mac) => self.mac(&mac.mac, wrote),
                syn::Stmt::Item(_) => wrote,
            };
        }
        wrote
    }

    /// パターンが `self` や引数の中身を指す別名を作るなら覚える。
    pub(super) fn bind(&mut self, pat: &syn::Pat, init: &syn::Expr) {
        // 同じ名前の前の別名は、新しい束縛で隠れる。
        let mut names = Names(Vec::new());
        names.visit_pat(pat);
        for name in &names.0 {
            self.aliases.remove(name);
            self.alias_types.remove(name);
        }
        // `a.zip(b)` の組は、一つ目が `a`、二つ目が `b` の要素を指す。`a.enumerate()` の二つ目は `a` の要素。
        if let (syn::Expr::MethodCall(call), syn::Pat::Tuple(tuple)) = (init, pat)
            && let [first, second] = tuple.elems.iter().collect::<Vec<_>>().as_slice() {
                let method = call.method.to_string();
                if method == "zip" && let Some(other) = call.args.first() {
                    self.bind(first, &call.receiver);
                    self.bind(second, other);
                    return;
                }
                if method == "enumerate" {
                    self.bind(second, &call.receiver);
                    return;
                }
            }
        let Some(source) = self.lent_source(init) else { return };
        let peeled = match init {
            syn::Expr::Try(inner) => &*inner.expr,
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
                | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_)
                | syn::Expr::Group(_) | syn::Expr::If(_) | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_)
                | syn::Expr::Lit(_) | syn::Expr::Loop(_) | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::MethodCall(_)
                | syn::Expr::Paren(_) | syn::Expr::Path(_) | syn::Expr::Range(_) | syn::Expr::RawAddr(_)
                | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_) | syn::Expr::Struct(_)
                | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_) | syn::Expr::Unsafe(_)
                | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => init,
        };
        if let (syn::Pat::Ident(ident), Some(ty)) = (pat, self.callee_of(peeled).and_then(|callee| callee.lent_ty.clone())) {
            self.alias_types.insert(ident.ident.to_string(), ty);
        }
        self.alias(pat, &source);
    }

    /// 式の型の名前 (`self`、引数、型の分かる別名と、その欄)。
    pub(super) fn type_of_expr(&self, expr: &syn::Expr) -> Option<String> {
        match expr {
            syn::Expr::Path(path) => {
                let name = path.path.get_ident()?.to_string();
                if name == "self" {
                    return self.func.type_name().map(str::to_owned);
                }
                if let Some(ty) = self.alias_types.get(&name) {
                    return Some(ty.clone());
                }
                self.func.params.iter().find(|(param, _, _)| *param == name).map(|(_, ty, _)| ty.clone())
            }
            syn::Expr::Field(field) => {
                let base = self.type_of_expr(&field.base)?;
                let syn::Member::Named(name) = &field.member else { return None };
                self.funcs.fields.get(&base)?.iter().find(|(field, _)| name == field).map(|(_, ty)| ty.clone())
            }
            syn::Expr::Paren(inner) => self.type_of_expr(&inner.expr),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
                | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::If(_)
                | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_)
                | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::MethodCall(_) | syn::Expr::Range(_)
                | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_)
                | syn::Expr::Struct(_) | syn::Expr::Try(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_)
                | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => None,
        }
    }

    /// 式の値が書き換えられる参照として指しうる場所。`match` や `if` は枝のどれか、組は要素のどれか。
    pub(super) fn lent_source(&self, init: &syn::Expr) -> Option<Place> {
        match init {
            syn::Expr::Path(path) => path.path.get_ident().and_then(|ident| self.tracked(&ident.to_string())),
            syn::Expr::Reference(reference) if reference.mutability.is_some() => self.root(&reference.expr),
            syn::Expr::MethodCall(_) => self.lent_by(init),
            syn::Expr::Try(inner) => self.lent_source(&inner.expr),
            syn::Expr::Paren(inner) => self.lent_source(&inner.expr),
            syn::Expr::Tuple(tuple) => tuple.elems.iter().find_map(|elem| self.lent_source(elem)),
            syn::Expr::Match(node) => node.arms.iter().find_map(|arm| self.lent_source(&arm.body)),
            syn::Expr::If(node) => {
                let then = node.then_branch.stmts.last().and_then(|stmt| match stmt {
                    syn::Stmt::Expr(expr, None) => self.lent_source(expr),
                    syn::Stmt::Expr(_, Some(_)) | syn::Stmt::Local(_) | syn::Stmt::Item(_) | syn::Stmt::Macro(_) => None,
                });
                then.or_else(|| node.else_branch.as_ref().and_then(|(_, other)| self.lent_source(other)))
            }
            syn::Expr::Block(block) => block.block.stmts.last().and_then(|stmt| match stmt {
                syn::Stmt::Expr(expr, None) => self.lent_source(expr),
                syn::Stmt::Expr(_, Some(_)) | syn::Stmt::Local(_) | syn::Stmt::Item(_) | syn::Stmt::Macro(_) => None,
            }),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_) | syn::Expr::Const(_)
                | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_)
                | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_)
                | syn::Expr::Macro(_) | syn::Expr::Range(_) | syn::Expr::RawAddr(_) | syn::Expr::Reference(_)
                | syn::Expr::Repeat(_) | syn::Expr::Return(_) | syn::Expr::Struct(_) | syn::Expr::TryBlock(_)
                | syn::Expr::Unary(_) | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_)
                | _ => None,
        }
    }

    /// 書き換えられる参照を返しうる呼び出しが、どこを貸すか。呼んだ関数の「変える」が一か所なら
    /// そこ、そうでなければ受け手の根。
    pub(super) fn lent_by(&self, expr: &syn::Expr) -> Option<Place> {
        let syn::Expr::MethodCall(call) = expr else { return None };
        let method = call.method.to_string();
        if let Some(callee) = self.callee_of(expr) {
            if callee.receiver != Receiver::Unique || !callee.lends {
                return None;
            }
            let on_self = matches!(&*call.receiver, syn::Expr::Path(path) if path.path.is_ident("self"));
            if let (true, Some(places)) = (on_self, self.frame_places_of(callee))
                && let [only] = places.as_slice() {
                    return Some(only.clone());
                }
            return self.root(&call.receiver);
        }
        if STD_LENDS.contains(&method.as_str()) {
            self.root(&call.receiver)
        } else if ADAPTERS.contains(&method.as_str()) || PASS_THROUGH.contains(&method.as_str()) || method == "and_then" {
            // `x.get_mut(..).ok_or(..)` は受け手が貸すものを、`span.and_then(|at| x.get_mut(at))` は
            // 閉包が返すものを渡す。
            self.lent_by(&call.receiver).or_else(|| call.args.iter().find_map(|arg| {
                let syn::Expr::Closure(closure) = arg else { return None };
                self.lent_source(&closure.body)
            }))
        } else {
            None
        }
    }

    pub(super) fn alias(&mut self, pat: &syn::Pat, source: &Place) {
        match pat {
            syn::Pat::Ident(ident) => {
                self.aliases.insert(ident.ident.to_string(), source.clone());
            }
            syn::Pat::Struct(fields) if source.field.is_none() => {
                for field in &fields.fields {
                    if let syn::Member::Named(name) = &field.member {
                        let place = Place { base: source.base.clone(), field: Some(name.to_string()) };
                        self.alias(&field.pat, &place);
                    }
                }
            }
            syn::Pat::Struct(fields) => {
                for field in &fields.fields {
                    self.alias(&field.pat, source);
                }
            }
            syn::Pat::TupleStruct(tuple) => {
                for elem in &tuple.elems {
                    self.alias(elem, source);
                }
            }
            syn::Pat::Tuple(tuple) => {
                for elem in &tuple.elems {
                    self.alias(elem, source);
                }
            }
            syn::Pat::Reference(reference) => self.alias(&reference.pat, source),
            syn::Pat::Or(or) => {
                for case in &or.cases {
                    self.alias(case, source);
                }
            }
            syn::Pat::Const(_) | syn::Pat::Lit(_) | syn::Pat::Macro(_) | syn::Pat::Paren(_) | syn::Pat::Path(_)
                | syn::Pat::Range(_) | syn::Pat::Rest(_) | syn::Pat::Slice(_) | syn::Pat::Type(_) | syn::Pat::Verbatim(_)
                | syn::Pat::Wild(_) | _ => {}
        }
    }

    pub(super) fn mac(&mut self, mac: &syn::Macro, wrote: bool) -> bool {
        let name = mac.path.segments.last().map(|segment| segment.ident.to_string()).unwrap_or_default();
        let tokens: Vec<TokenTree> = mac.tokens.clone().into_iter().collect();
        let mut now = wrote;
        if matches!(name.as_str(), "write" | "writeln")
            && let Some(TokenTree::Ident(first)) = tokens.first()
                && let Some(place) = self.tracked(&first.to_string()) {
                    self.write(place);
                    now = true;
                }
        if self.mut_borrows(mac.tokens.clone()) {
            now = true;
        }
        now
    }

    /// トークン列の中の `&mut 場所` を書き込みとして数える。
    pub(super) fn mut_borrows(&mut self, tokens: TokenStream) -> bool {
        let trees: Vec<TokenTree> = tokens.into_iter().collect();
        let mut found = false;
        for (at, tree) in trees.iter().enumerate() {
            if let TokenTree::Group(group) = tree {
                found |= self.mut_borrows(group.stream());
                continue;
            }
            let is_amp = matches!(tree, TokenTree::Punct(punct) if punct.as_char() == '&');
            let next_mut = matches!(trees.get(at.saturating_add(1)), Some(TokenTree::Ident(ident)) if ident == "mut");
            if !(is_amp && next_mut) {
                continue;
            }
            let Some(TokenTree::Ident(base)) = trees.get(at.saturating_add(2)) else { continue };
            let Some(mut place) = self.tracked(&base.to_string()) else { continue };
            let dot = matches!(trees.get(at.saturating_add(3)), Some(TokenTree::Punct(punct)) if punct.as_char() == '.');
            if let (true, Some(TokenTree::Ident(field)), None) = (dot, trees.get(at.saturating_add(4)), &place.field) {
                place.field = Some(field.to_string());
            }
            self.write(place);
            found = true;
        }
        found
    }

    pub(super) fn err_like(expr: &syn::Expr) -> Option<bool> {
        match expr {
            syn::Expr::Call(call) => {
                let syn::Expr::Path(path) = &*call.func else { return None };
                let last = path.path.segments.last()?.ident.to_string();
                match last.as_str() {
                    "Ok" | "Some" => Some(false),
                    "Err" => Some(true),
                    _ => None,
                }
            }
            syn::Expr::Path(path) if path.path.is_ident("None") => Some(true),
            syn::Expr::Lit(_) | syn::Expr::Tuple(_) | syn::Expr::Struct(_) | syn::Expr::Array(_) | syn::Expr::Range(_) => Some(false),
            syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_) | syn::Expr::Block(_)
                | syn::Expr::Break(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_) | syn::Expr::Const(_) | syn::Expr::Continue(_)
                | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::If(_) | syn::Expr::Index(_)
                | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Loop(_) | syn::Expr::Macro(_) | syn::Expr::Match(_)
                | syn::Expr::MethodCall(_) | syn::Expr::Paren(_) | syn::Expr::Path(_) | syn::Expr::RawAddr(_)
                | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_) | syn::Expr::Try(_)
                | syn::Expr::TryBlock(_) | syn::Expr::Unary(_) | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_)
                | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => None,
        }
    }

    pub(super) fn fails(&self) -> bool {
        self.func.result || (self.func.option && claims_unchanged(self.func))
    }

    /// 末尾 (関数の返す値) の式が失敗で抜けうるか。
    pub(super) fn tail_exit(&mut self, expr: &syn::Expr, before: bool, after: bool) {
        if !self.fails() {
            return;
        }
        match Flow::err_like(expr) {
            Some(true) => self.exit(expr, after),
            Some(false) => {}
            None => match expr {
                syn::Expr::Call(_) | syn::Expr::MethodCall(_) => match self.callee_of(expr) {
                    Some(callee) if !callee.result && !(callee.option && converts_none(expr)) => {}
                    Some(_) | None if self.strong_call(expr) => self.exit(expr, before),
                    Some(_) | None => self.exit(expr, after),
                },
                syn::Expr::Path(_) | syn::Expr::Field(_) | syn::Expr::Unary(_) | syn::Expr::Index(_) => self.exit(expr, after),
                syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                    | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
                    | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_)
                    | syn::Expr::If(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_)
                    | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::Paren(_) | syn::Expr::Range(_)
                    | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_)
                    | syn::Expr::Struct(_) | syn::Expr::Try(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_)
                    | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => {}
            },
        }
    }

}
