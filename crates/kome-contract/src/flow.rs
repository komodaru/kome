//! 本体をたどる: 場所の根、書き込み、呼んだ関数とその「変える」の移し方。

use super::*;

impl<'a> Flow<'a> {
    pub(super) fn new(funcs: &'a Funcs, func: &'a Func, unique_methods: &'a BTreeSet<String>) -> Flow<'a> {
        Flow { funcs, func, unique_methods, writes: BTreeSet::new(), late_exits: Vec::new(), exits: false, aliases: BTreeMap::new(), closure: 0, inferred: None, lending_now: false, capacity_now: false, beyond_capacity: false, plain: false, alias_types: BTreeMap::new(), file_locals: BTreeMap::new() }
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
            // 範囲の中の、貸す関数 (`&self` で guard を返す `Host::lock` も) は、その「変える」が名指す場所を貸す。
            syn::Expr::MethodCall(_) if let Some(place) = self.lent_by(expr) => Some(place),
            syn::Expr::MethodCall(call) if self.lends(&call.method.to_string()) || self.passes_through(call) => self.root(&call.receiver),
            syn::Expr::MethodCall(_) => None,
            syn::Expr::Call(_) => self.lent_by_call(expr),
            syn::Expr::Reference(reference) => self.root(&reference.expr),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
                | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::ForLoop(_) | syn::Expr::If(_) | syn::Expr::Infer(_)
                | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_) | syn::Expr::Macro(_) | syn::Expr::Match(_)
                | syn::Expr::Range(_) | syn::Expr::RawAddr(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_)
                | syn::Expr::Struct(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_)
                | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => None,
        }
    }

    /// 呼び出しの結果が受け手の中を指しうるか (受け手を書き換えられるメソッドか、内側の可変性で貸すメソッド)。
    pub(super) fn lends(&self, method: &str) -> bool {
        STD_UNIQUE.contains(&method) || INTERIOR.contains(&method) || GUARD_LENDS.contains(&method) || self.unique_methods.contains(method)
    }

    /// 書き込みを記録する。値で受け取った引数 (`&mut` でない引数) への代入は局所の変更なので数えない。
    /// 書き込みを記録し、記録したか (関数の外から見える場所だったか) を返す。ローカル変数への書き込みは
    /// 失敗の経路で何も残さないので数えない。
    pub(super) fn write(&mut self, place: Place) -> bool {
        if place.base == "self" || self.unique_base(&place.base) {
            self.note_plain();
            self.note_capacity();
            self.writes.insert(place);
            return true;
        }
        false
    }

    /// 内側の可変性による書き込み (`&self` や値で受け取った共有の入れ物の中身) を記録する。
    pub(super) fn write_interior(&mut self, place: Place) {
        self.note_plain();
        self.note_capacity();
        self.writes.insert(place);
    }

    pub(super) fn note_capacity(&mut self) {
        if !self.capacity_now {
            self.beyond_capacity = true;
        }
    }

    /// 呼び出しが、確保済みの容量だけを増やすか: 範囲の外の型 (標準の入れ物) の `try_reserve` などか、
    /// 「変える」に `@capacity` を添えた範囲の中の関数。
    pub(super) fn capacity_call(&self, expr: &syn::Expr) -> bool {
        match self.callee_of(expr) {
            Some(callee) => capacity_only(callee),
            None => matches!(expr, syn::Expr::MethodCall(call) if STD_CAPACITY.contains(&call.method.to_string().as_str())),
        }
    }

    pub(super) fn note_plain(&mut self) {
        if !self.lending_now {
            self.plain = true;
        }
    }

    /// 呼び出しが書き換えられる参照を貸すだけか。貸した先への書き込みは、別名か場所の根として数える。
    pub(super) fn lending_call(&self, expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::MethodCall(call) => match self.callee_of(expr) {
                Some(callee) => callee.lends && !callee.takes_guard,
                None => STD_LENDS.contains(&call.method.to_string().as_str()),
            },
            syn::Expr::Call(_) => self.callee_of(expr).is_some_and(|callee| callee.lends && !callee.takes_guard),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_) | syn::Expr::Const(_)
                | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::If(_)
                | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_)
                | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::Paren(_) | syn::Expr::Path(_) | syn::Expr::Range(_)
                | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_)
                | syn::Expr::Struct(_) | syn::Expr::Try(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_)
                | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => false,
        }
    }

    /// 書き換えられる参照を返す関数の呼び出し (`surface_mut(win, ..)`) が貸す場所: `&mut` で受け取る
    /// 最初の引数 (`&mut self` で受け取るなら受け手) に渡したものの根。
    pub(super) fn lent_by_call(&self, expr: &syn::Expr) -> Option<Place> {
        let syn::Expr::Call(call) = expr else { return None };
        let callee = self.callee_of(expr).filter(|callee| callee.lends)?;
        let at = match callee.receiver {
            Receiver::Unique => 0,
            Receiver::None => callee.params.iter().position(|(_, _, unique)| *unique)?,
            Receiver::Shared | Receiver::Value => callee.params.iter().position(|(_, _, unique)| *unique)?.checked_add(1)?,
        };
        let mut place = self.root(call.args.iter().nth(at)?)?;
        // 貸す関数の「変える」がその引数の一つの欄だけなら、貸すのはその欄 (`win.ddraw`)。
        let name = match callee.receiver {
            Receiver::Unique => "self",
            Receiver::None | Receiver::Shared | Receiver::Value => callee.params.iter().find(|(_, _, unique)| *unique).map(|(name, _, _)| name.as_str())?,
        };
        let fields: Vec<Option<String>> = self.frame_places_of(callee).unwrap_or_default().into_iter().filter(|lent| lent.base == name).map(|lent| lent.field).collect();
        if place.field.is_none() && let [Some(field)] = fields.as_slice() {
            place.field = Some(field.clone());
        }
        Some(place)
    }

    /// 型 `ty` の値の上で `method` を呼ぶと、受け手を変えるか。分からなければ名前で決める。
    pub(super) fn changes_receiver(&self, ty: Option<&str>, method: &str, shared_base: bool) -> bool {
        if shared_base || ty.is_some_and(|ty| ty.starts_with('&')) {
            // 貸す関数の中の `lock()` は、錠の中身を呼んだ側へ貸す。
            return INTERIOR.contains(&method) || (self.func.lends && GUARD_LENDS.contains(&method));
        }
        if let Some(found) = ty.and_then(|ty| self.funcs.method(&self.func.path, ty, method)) {
            return found.receiver == Receiver::Unique;
        }
        // 標準ライブラリの型 (`Vec` など) のメソッドは、範囲の中に同じ名前の `&mut self` のメソッドがあっても
        // それではない (範囲の中の trait をその型に実装していればそれを見る)。
        let head = ty.map(|ty| ty.split(['<', ' ']).next().unwrap_or(ty));
        if let Some(head) = head.filter(|head| STD_TYPES.contains(head) || head.starts_with('[')) {
            let extended = self.funcs.named(method).find(|func| func.type_name() == Some(head));
            return extended.map_or(STD_UNIQUE.contains(&method), |func| func.receiver == Receiver::Unique);
        }
        if head.is_some_and(|head| self.funcs.shared_only.contains(head)) {
            return false;
        }
        STD_UNIQUE.contains(&method) || self.unique_methods.contains(method) || ty.is_some_and(|ty| self.external(ty))
    }

    /// 範囲の外の crate の型か (標準ライブラリでも、範囲の中の型でも、型の引数でもない)。そのメソッドが
    /// 受け手を変えるかは読めないので、書き換えられる場所の上で呼べば変えうると数える。
    pub(super) fn external(&self, ty: &str) -> bool {
        let head = ty.split(['<', ' ']).next().unwrap_or(ty);
        let generic = head.len() <= 1 || ty.starts_with("impl ") || ty.starts_with("dyn ") || ty.starts_with('[') || ty.starts_with('(');
        let imported = self.funcs.imported(&self.func.path, head);
        imported || !generic && !STD_TYPES.contains(&head) && self.funcs.fields_of(&self.func.path, head).is_none() && !self.funcs.owners.contains(head)
    }

    /// 欄をたどる式 (`self.a.b`、`x.a`) の型の名前 (分かる範囲で)。場所の根より深い欄の型を知るのに使う。
    pub(super) fn expr_type(&self, expr: &syn::Expr) -> Option<String> {
        self.type_of_expr(expr).map(|ty| ty.trim_start_matches('&').trim_start_matches("mut ").to_owned())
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
            Some(field) => self.funcs.fields_of(&self.func.path, &base_ty)?.iter().find(|(name, _)| name == field).map(|(_, ty)| ty.clone()),
        }
    }

    /// 呼んだ関数の「変える」を、呼んだ側の場所に移す。`receiver` は受け手の式の根、`args` は
    /// (引数の名前, 渡した式の根)。
    pub(super) fn callee_writes(&mut self, callee: &Func, receiver: Option<Place>, args: &[(String, Option<Place>)]) {
        let Some(places) = self.frame_places_of(callee) else { return };
        for place in places {
            if place.base == OUTSIDE_FILES {
                self.write_interior(place);
                continue;
            }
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
        self.funcs.method(&self.func.path, &ty, &call.method.to_string())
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

    /// 失敗を変えずに渡すだけのメソッドか。同じ名前の範囲の中のメソッドは除く。
    pub(super) fn passes_through(&self, call: &syn::ExprMethodCall) -> bool {
        PASS_THROUGH.contains(&call.method.to_string().as_str()) && self.method_callee(call).is_none()
    }

    /// 式が呼ぶ関数 (渡すだけのメソッドを外して)。
    pub(super) fn callee_of(&self, expr: &syn::Expr) -> Option<&'a Func> {
        match expr {
            syn::Expr::MethodCall(call) if self.passes_through(call) => self.callee_of(&call.receiver),
            syn::Expr::MethodCall(call) => self.method_callee(call),
            syn::Expr::Call(call) => {
                let segments = call_path(call)?;
                match segments.as_slice() {
                    [name] => self.funcs.free(&self.func.path, name),
                    [.., ty, name] if ty == "Self" => self.func.type_name().and_then(|owner| self.funcs.method(&self.func.path, owner, name)),
                    [.., ty, name] => self.funcs.method(&self.func.path, ty, name).or_else(|| self.funcs.free(&self.func.path, name)),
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
            // `a.or_else(|| b)`: `a` が何も変えずに失敗したときだけ `b` を試すので、両方が何も変えずに失敗するなら同じ。
            syn::Expr::MethodCall(call) if call.method == "or_else" && self.method_callee(call).is_none() => {
                self.strong_call(&call.receiver) && call.args.first().is_some_and(|arg| matches!(arg, syn::Expr::Closure(closure) if self.strong_call(&closure.body)))
            }
            syn::Expr::MethodCall(call) if STD_STRONG.contains(&call.method.to_string().as_str()) && self.method_callee(call).is_none() => true,
            // `a.and_then(Option::take)`: 取り出す席が空なら何も変えずに `None` を返す。`a` が `None` のときの
            // 変化は `a` を評価したときの書き込みとして別に数える。
            syn::Expr::MethodCall(call) if call.method == "and_then" && matches!(call.args.first(), Some(syn::Expr::Path(path))
                if path.path.segments.len() == 2 && path.path.segments.first().is_some_and(|ty| ty.ident == "Option") && path.path.segments.last().is_some_and(|name| name.ident == "take")) => true,
            // 標準の入れ物の `remove` と `take` は、無ければ何も変えずに `None` を返す (`VecDeque::remove` は範囲の外なら)。
            syn::Expr::MethodCall(call) if ["remove", "take"].contains(&call.method.to_string().as_str()) => {
                let ty = self.expr_type(&call.receiver);
                // 範囲の中の型の `remove` は、その契約で決める。
                ty.as_deref().is_some_and(|ty| ["BTreeMap", "BTreeSet", "HashMap", "HashSet", "Option", "VecDeque"].contains(&ty.split('<').next().unwrap_or(ty)))
                    || self.callee_of(expr).is_some_and(Flow::strong)
            }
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
        let text = own_failures(expr);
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

/// 失敗で抜ける位置 `expr` が作る失敗だけを表す字句。中の `?` (`a.get_mut(..).ok_or(Broken)?.b.push(..)?` の
/// 受け手の `?`) はそれ自身の抜ける位置として別に数えるので、外の位置の失敗に混ぜない。混ぜると、受け手の
/// `Broken` を見て、外の `push` の `Exhausted` を見落とす。閉包の中の `?` は閉包から抜けるだけで、閉包の値が
/// 外の失敗になるので、そのまま残す。
pub(super) fn own_failures(expr: &syn::Expr) -> String {
    struct Cut;
    impl syn::visit_mut::VisitMut for Cut {
        fn visit_expr_mut(&mut self, node: &mut syn::Expr) {
            match node {
                syn::Expr::Try(_) => *node = syn::Expr::Verbatim(quote::quote!(checked)),
                syn::Expr::Closure(_) => {}
                syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                    | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Const(_)
                    | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::If(_)
                    | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_)
                    | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::MethodCall(_) | syn::Expr::Paren(_) | syn::Expr::Path(_)
                    | syn::Expr::Range(_) | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_)
                    | syn::Expr::Struct(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_) | syn::Expr::Unsafe(_)
                    | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => syn::visit_mut::visit_expr_mut(self, node),
            }
        }
    }
    let mut own = expr.clone();
    let mut top = &mut own;
    loop {
        top = match top {
            syn::Expr::Try(node) => &mut *node.expr,
            syn::Expr::Paren(node) => &mut *node.expr,
            syn::Expr::Return(syn::ExprReturn { expr: Some(node), .. }) => &mut **node,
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
    syn::visit_mut::visit_expr_mut(&mut Cut, top);
    quote::ToTokens::to_token_stream(&own).to_string()
}

/// 「変える」に `@capacity` を添えた関数 (確保済みの容量だけを増やす)。
pub(super) fn capacity_only(func: &Func) -> bool {
    frame_of(func).is_some_and(|frame| frame.evidence().iter().any(|(kind, _)| kind == "capacity"))
}

/// 呼ぶ関数が道筋 (`a::b::f`) なら、その名前の並び。
pub(super) fn call_path(call: &syn::ExprCall) -> Option<Vec<String>> {
    let syn::Expr::Path(path) = &*call.func else { return None };
    Some(path.path.segments.iter().map(|segment| segment.ident.to_string()).collect())
}
