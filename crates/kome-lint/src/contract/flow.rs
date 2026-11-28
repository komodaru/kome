//! 本体をたどる: 場所の根、書き込み、呼んだ関数とその「変える」の移し方。

use super::*;

impl<'a> Flow<'a> {
    pub(super) fn new(funcs: &'a Funcs, func: &'a Func, unique_methods: &'a BTreeSet<String>) -> Flow<'a> {
        Flow { funcs, func, unique_methods, writes: BTreeSet::new(), late_exits: Vec::new(), exits: false, aliases: BTreeMap::new(), closure: 0, inferred: None, lending_now: false, plain: false, alias_types: BTreeMap::new() }
    }

    /// 呼んだ関数の「変える」。契約が無ければ `None`。
    pub(super) fn frame_places_of(&self, callee: &Func) -> Option<Vec<Place>> {
        match self.inferred {
            Some(inferred) => inferred.get(&(callee.path.clone(), callee.line)).cloned(),
            None => frame_of(callee).and_then(|frame| frame_places(frame).ok()),
        }
    }

    pub(super) fn tracked(&self, name: &str) -> Option<Place> {
        if name == "self" {
            return matches!(self.func.receiver, Receiver::Unique | Receiver::Shared).then(|| Place::whole("self"));
        }
        if let Some(place) = self.aliases.get(name) {
            return Some(place.clone());
        }
        self.func.params.iter().any(|(param, _, _)| param == name).then(|| Place::whole(name))
    }

    pub(super) fn unique_base(&self, base: &str) -> bool {
        if base == "self" {
            return self.func.receiver == Receiver::Unique;
        }
        self.func.params.iter().any(|(param, _, unique)| param == base && *unique)
    }

    /// 場所の式の根 (`self.a.b[i]` なら `self.a`)。
    pub(super) fn root(&self, expr: &syn::Expr) -> Option<Place> {
        match expr {
            syn::Expr::Path(path) => self.tracked(&path.path.get_ident()?.to_string()),
            syn::Expr::Field(field) => {
                let mut place = self.root(&field.base)?;
                if place.field.is_none() && is_base(&field.base)
                    && let syn::Member::Named(name) = &field.member {
                        place.field = Some(name.to_string());
                    }
                Some(place)
            }
            syn::Expr::Index(index) => self.root(&index.expr),
            syn::Expr::Paren(inner) => self.root(&inner.expr),
            syn::Expr::Group(inner) => self.root(&inner.expr),
            syn::Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Deref(_)) => self.root(&unary.expr),
            syn::Expr::Try(inner) => self.root(&inner.expr),
            // 貸すメソッド (`get_mut`、`borrow_mut` など) の結果だけが受け手の中を指す。`iter()` などは新しい値を返す。
            syn::Expr::MethodCall(call) if self.lends(&call.method.to_string()) || self.passes_through(call) => self.root(&call.receiver),
            syn::Expr::MethodCall(_) => None,
            syn::Expr::Reference(reference) => self.root(&reference.expr),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
                | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::ForLoop(_) | syn::Expr::If(_) | syn::Expr::Infer(_)
                | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_) | syn::Expr::Macro(_) | syn::Expr::Match(_)
                | syn::Expr::Range(_) | syn::Expr::RawAddr(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_)
                | syn::Expr::Struct(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_)
                | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => None,
        }
    }

    /// 呼び出しの結果が受け手の中を指しうるか (受け手を書き換えられるメソッドか、内側の可変性で貸すメソッド)。
    pub(super) fn lends(&self, method: &str) -> bool {
        STD_UNIQUE.contains(&method) || INTERIOR.contains(&method) || self.unique_methods.contains(method)
    }

    /// 書き込みを記録する。値で受け取った引数 (`&mut` でない引数) への代入は局所の変更なので数えない。
    pub(super) fn write(&mut self, place: Place) {
        if place.base == "self" || self.unique_base(&place.base) {
            self.note_plain();
            self.writes.insert(place);
        }
    }

    /// 内側の可変性による書き込み (`&self` や値で受け取った共有の入れ物の中身) を記録する。
    pub(super) fn write_interior(&mut self, place: Place) {
        self.note_plain();
        self.writes.insert(place);
    }

    pub(super) fn note_plain(&mut self) {
        if !self.lending_now {
            self.plain = true;
        }
    }

    /// 呼び出しが書き換えられる参照を貸すだけか。貸した先への書き込みは、別名か場所の根として数える。
    pub(super) fn lending_call(&self, expr: &syn::Expr) -> bool {
        let syn::Expr::MethodCall(call) = expr else { return false };
        match self.callee_of(expr) {
            Some(callee) => callee.lends,
            None => STD_LENDS.contains(&call.method.to_string().as_str()),
        }
    }

    /// 型 `ty` の値の上で `method` を呼ぶと、受け手を変えるか。分からなければ名前で決める。
    pub(super) fn changes_receiver(&self, ty: Option<&str>, method: &str, shared_base: bool) -> bool {
        if shared_base {
            return INTERIOR.contains(&method);
        }
        if let Some(found) = ty.and_then(|ty| self.funcs.method(ty, method)) {
            return found.receiver == Receiver::Unique;
        }
        STD_UNIQUE.contains(&method) || self.unique_methods.contains(method)
    }

    /// 場所の型の名前 (分かる範囲で)。
    pub(super) fn type_of(&self, place: &Place) -> Option<String> {
        let base_ty = if place.base == "self" {
            self.func.type_name().map(str::to_owned)
        } else {
            self.func.params.iter().find(|(name, _, _)| *name == place.base).map(|(_, ty, _)| ty.clone())
        }?;
        match &place.field {
            None => Some(base_ty),
            Some(field) => self.funcs.fields.get(&base_ty)?.iter().find(|(name, _)| name == field).map(|(_, ty)| ty.clone()),
        }
    }

    /// 呼んだ関数の「変える」を、呼んだ側の場所に移す。`receiver` は受け手の式の根、`args` は
    /// (引数の名前, 渡した式の根)。
    pub(super) fn callee_writes(&mut self, callee: &Func, receiver: Option<Place>, args: &[(String, Option<Place>)]) {
        let Some(places) = self.frame_places_of(callee) else { return };
        for place in places {
            let target = if place.base == "self" { receiver.clone() } else { args.iter().find(|(name, _)| *name == place.base).and_then(|(_, root)| root.clone()) };
            if let Some(mut target) = target {
                if target.field.is_none() {
                    target.field = place.field.clone();
                }
                self.write(target);
            }
        }
    }

    pub(super) fn strong(callee: &Func) -> bool {
        claims_unchanged(callee)
    }

    /// 受け手の型から見つけたメソッド。
    pub(super) fn method_callee(&self, call: &syn::ExprMethodCall) -> Option<&'a Func> {
        let ty = match &*call.receiver {
            syn::Expr::Path(path) if path.path.is_ident("self") => self.func.type_name().map(str::to_owned),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_)
                | syn::Expr::Closure(_) | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::Field(_)
                | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::If(_) | syn::Expr::Index(_)
                | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_) | syn::Expr::Macro(_)
                | syn::Expr::Match(_) | syn::Expr::MethodCall(_) | syn::Expr::Paren(_) | syn::Expr::Path(_)
                | syn::Expr::Range(_) | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_)
                | syn::Expr::Return(_) | syn::Expr::Struct(_) | syn::Expr::Try(_) | syn::Expr::TryBlock(_)
                | syn::Expr::Tuple(_) | syn::Expr::Unary(_) | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_)
                | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => {
                    self.type_of_expr(&call.receiver).or_else(|| self.place_type(&call.receiver))
                }
        }?;
        self.funcs.method(&ty, &call.method.to_string())
    }

    /// 場所の式 (`a.b[i]`、`*a`) の型。呼び出しの結果は、貸す関数の貸す先の型だけが分かる。
    pub(super) fn place_type(&self, expr: &syn::Expr) -> Option<String> {
        match expr {
            syn::Expr::Path(_) | syn::Expr::Field(_) | syn::Expr::Index(_) | syn::Expr::Paren(_) | syn::Expr::Group(_) | syn::Expr::Unary(_)
            | syn::Expr::Reference(_) => self.root(expr).and_then(|place| self.type_of(&place)),
            syn::Expr::Try(inner) => self.place_type(&inner.expr),
            syn::Expr::MethodCall(call) if self.passes_through(call) => self.place_type(&call.receiver),
            syn::Expr::MethodCall(_) | syn::Expr::Call(_) => self.callee_of(expr).and_then(|callee| callee.lent_ty.clone()),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_) | syn::Expr::Const(_)
                | syn::Expr::Continue(_) | syn::Expr::ForLoop(_) | syn::Expr::If(_) | syn::Expr::Infer(_) | syn::Expr::Let(_)
                | syn::Expr::Lit(_) | syn::Expr::Loop(_) | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::Range(_)
                | syn::Expr::RawAddr(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_) | syn::Expr::Struct(_)
                | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_)
                | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => None,
        }
    }

    /// 失敗を変えずに渡すだけのメソッドか。同じ名前の kome のメソッド (`Kernel::map` など) は除く。
    pub(super) fn passes_through(&self, call: &syn::ExprMethodCall) -> bool {
        PASS_THROUGH.contains(&call.method.to_string().as_str()) && self.method_callee(call).is_none()
    }

    /// 式が呼ぶ関数 (渡すだけのメソッドを外して)。
    pub(super) fn callee_of(&self, expr: &syn::Expr) -> Option<&'a Func> {
        match expr {
            syn::Expr::MethodCall(call) if self.passes_through(call) => self.callee_of(&call.receiver),
            syn::Expr::MethodCall(call) => self.method_callee(call),
            syn::Expr::Call(call) => {
                let syn::Expr::Path(path) = &*call.func else { return None };
                let segments: Vec<String> = path.path.segments.iter().map(|segment| segment.ident.to_string()).collect();
                match segments.as_slice() {
                    [name] => self.funcs.free(&self.func.path, name),
                    [.., ty, name] if ty == "Self" => self.func.type_name().and_then(|owner| self.funcs.method(owner, name)),
                    [.., ty, name] => self.funcs.method(ty, name).or_else(|| self.funcs.free(&self.func.path, name)),
                    [] => None,
                }
            }
            syn::Expr::Paren(inner) => self.callee_of(&inner.expr),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_) | syn::Expr::Const(_)
                | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::If(_)
                | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_)
                | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::Path(_) | syn::Expr::Range(_) | syn::Expr::RawAddr(_)
                | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_) | syn::Expr::Struct(_)
                | syn::Expr::Try(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_) | syn::Expr::Unsafe(_)
                | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => None,
        }
    }

    /// 式の失敗が、失敗しても何も変えない呼び出しの失敗か。
    pub(super) fn strong_call(&self, expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::MethodCall(call) if self.passes_through(call) => self.strong_call(&call.receiver),
            syn::Expr::MethodCall(call) if STD_STRONG.contains(&call.method.to_string().as_str()) => true,
            syn::Expr::Paren(inner) => self.strong_call(&inner.expr),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
                | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_)
                | syn::Expr::Group(_) | syn::Expr::If(_) | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_)
                | syn::Expr::Lit(_) | syn::Expr::Loop(_) | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::MethodCall(_)
                | syn::Expr::Path(_) | syn::Expr::Range(_) | syn::Expr::RawAddr(_) | syn::Expr::Reference(_)
                | syn::Expr::Repeat(_) | syn::Expr::Return(_) | syn::Expr::Struct(_) | syn::Expr::Try(_) | syn::Expr::TryBlock(_)
                | syn::Expr::Tuple(_) | syn::Expr::Unary(_) | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_)
                | syn::Expr::Yield(_) | _ => self.callee_of(expr).is_some_and(Flow::strong),
        }
    }

    /// 失敗で抜ける位置 `expr` を数える。書き込みの後でも、内部の不変条件の違反 (`Broken`) だけで
    /// 抜けるなら咎めない (「何も変えない」は `Broken` の他の失敗についての約束である)。
    pub(super) fn exit(&mut self, expr: &syn::Expr, wrote: bool) {
        if self.closure > 0 {
            return;
        }
        self.exits = true;
        if wrote && !self.broken_only(expr) {
            self.late_exits.push(expr.span().start().line);
        }
    }

    /// 式の失敗が、内部の不変条件の違反 (`Broken`) だけか。
    pub(super) fn broken_only(&self, expr: &syn::Expr) -> bool {
        let text = quote::ToTokens::to_token_stream(expr).to_string();
        let others = OTHER_FAILURES.iter().any(|word| text.contains(word));
        if (text.contains("Broken") || text.contains("BROKEN")) && !others {
            return true;
        }
        let mut inner = expr;
        loop {
            inner = match inner {
                syn::Expr::Try(node) => &node.expr,
                syn::Expr::Paren(node) => &node.expr,
                syn::Expr::Return(syn::ExprReturn { expr: Some(node), .. }) => node,
                syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                    | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
                    | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_)
                    | syn::Expr::Group(_) | syn::Expr::If(_) | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_)
                    | syn::Expr::Lit(_) | syn::Expr::Loop(_) | syn::Expr::Macro(_) | syn::Expr::Match(_)
                    | syn::Expr::MethodCall(_) | syn::Expr::Path(_) | syn::Expr::Range(_) | syn::Expr::RawAddr(_)
                    | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_) | syn::Expr::Struct(_)
                    | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_) | syn::Expr::Unsafe(_)
                    | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => break,
            };
        }
        self.callee_of(inner).is_some_and(|callee| {
            callee.contract.as_ref().and_then(|contract| contract.get(Key::Refuse)).is_some_and(|clause| {
                let plain = clause.plain();
                plain.contains("Broken") && !OTHER_FAILURES.iter().any(|word| plain.contains(word))
            })
        }) && !others
    }

}
