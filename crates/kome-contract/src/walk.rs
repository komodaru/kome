//! 本体をたどる: ブロック、束縛と別名、マクロ、失敗で抜ける位置。

use super::*;

/// 開いたファイルを持つ入れ物や `Option`・`Result` から、それを指したまま取り出すメソッド。
const HANDLE_PASSES: [&str; 11] = ["get", "get_mut", "ok_or", "ok_or_else", "try_clone", "by_ref", "as_mut", "first_mut", "last_mut", "lock", "map_err"];

/// 入れ物の型の書き方 (`BTreeMap < ThreadId , Queue >`) の最後の型引数の名前 (`Queue`)。型引数が無ければ `None`。
fn last_argument(full: &str) -> Option<String> {
    let open = full.find('<')?;
    let close = full.rfind('>')?;
    let inner = full.get(open.saturating_add(1)..close)?;
    let mut depth = 0i32;
    let mut start = 0usize;
    for (at, c) in inner.char_indices() {
        match c {
            '<' | '(' | '[' => depth = depth.saturating_add(1),
            '>' | ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => start = at.saturating_add(1),
            _ => {}
        }
    }
    let last = inner.get(start..)?.trim();
    let head = last.split('<').next().unwrap_or(last).trim();
    let name = head.rsplit("::").next().unwrap_or(head).trim().trim_start_matches('&').trim_start_matches("mut ").trim();
    (!name.is_empty()).then(|| name.to_owned())
}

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
                        // `let maps = &mut owner.space.maps;` は別名を作るだけで、それ自身では書かない。書き込みは、
                        // 別名を通した呼び出しや代入で、その根へ数える。
                        now = match &*init.expr {
                            syn::Expr::Reference(reference) if reference.mutability.is_some() && self.root(&reference.expr).is_some() => {
                                self.expr(&reference.expr, now, false)
                            }
                            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
                                | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_)
                                | syn::Expr::If(_) | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_)
                                | syn::Expr::Loop(_) | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::MethodCall(_) | syn::Expr::Paren(_)
                                | syn::Expr::Path(_) | syn::Expr::Range(_) | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_)
                                | syn::Expr::Return(_) | syn::Expr::Struct(_) | syn::Expr::Try(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_)
                                | syn::Expr::Unary(_) | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_)
                                | _ => self.expr(&init.expr, now, false),
                        };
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
            self.file_locals.remove(name);
        }
        // 型を書いた束縛 (`let list: List<ObjectId> = ..`) は、その型でメソッドを引く。
        if let syn::Pat::Type(typed) = pat {
            if let syn::Pat::Ident(ident) = &*typed.pat {
                self.alias_types.insert(ident.ident.to_string(), crate::read::field_type(&typed.ty));
            }
            if let Some(source) = self.lent_source(init) {
                self.alias(&typed.pat, &source);
            }
            return;
        }
        if let (syn::Pat::Ident(ident), Some(kind)) = (pat, self.file_kind(init)) {
            self.file_locals.insert(ident.ident.to_string(), kind);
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
        if let (syn::Pat::Ident(ident), Some(ty)) = (pat, self.lent_type(init)) {
            self.alias_types.insert(ident.ident.to_string(), ty);
        }
        self.alias(pat, &source);
    }

    /// 束縛の初めの値がホストのファイルに触れるものか: `OpenOptions::new()` とその設定の連なりは開き方、
    /// `File::open(..)`・開き方の `open(..)`・型に `File` を含む欄 (`self.open.get_mut(..)`) は開いたファイル。
    pub(super) fn file_kind(&self, init: &syn::Expr) -> Option<FileLocal> {
        match init {
            syn::Expr::Try(inner) => self.file_kind(&inner.expr),
            syn::Expr::Paren(inner) => self.file_kind(&inner.expr),
            syn::Expr::Reference(inner) => self.file_kind(&inner.expr),
            syn::Expr::Call(call) => {
                let names = call_path(call)?;
                match names.as_slice() {
                    [.., ty, name] if ty == "OpenOptions" && name == "new" => Some(FileLocal::Opener),
                    [.., ty, name] if ty == "File" && matches!(name.as_str(), "open" | "create" | "create_new") => Some(FileLocal::Handle),
                    [.., ty, name] if ty == "File" && name == "options" => Some(FileLocal::Opener),
                    _ => None,
                }
            }
            syn::Expr::MethodCall(call) => {
                let inner = self.file_kind(&call.receiver).or_else(|| self.file_root(&call.receiver).then_some(FileLocal::Handle));
                match inner {
                    Some(FileLocal::Opener) if call.method == "open" => Some(FileLocal::Handle),
                    Some(FileLocal::Opener) => Some(FileLocal::Opener),
                    // 入れ物から取り出す・失敗を変えるだけのメソッドは、開いたファイルを指したまま。
                    Some(FileLocal::Handle) if HANDLE_PASSES.contains(&call.method.to_string().as_str()) => Some(FileLocal::Handle),
                    Some(FileLocal::Handle) => None,
                    None => None,
                }
            }
            syn::Expr::Path(path) => path.path.get_ident().and_then(|ident| self.file_locals.get(&ident.to_string()).copied()),
            syn::Expr::Field(_) => self.file_root(init).then_some(FileLocal::Handle),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_) | syn::Expr::Const(_)
                | syn::Expr::Continue(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::If(_) | syn::Expr::Index(_)
                | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_) | syn::Expr::Macro(_)
                | syn::Expr::Match(_) | syn::Expr::Range(_) | syn::Expr::RawAddr(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_)
                | syn::Expr::Struct(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_) | syn::Expr::Unsafe(_)
                | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => None,
        }
    }

    /// 貸す式 (`self.objects.get_mut(..).ok_or(..)?`) が貸す先の型。
    pub(super) fn lent_type(&self, init: &syn::Expr) -> Option<String> {
        if let syn::Expr::Reference(reference) = init {
            return self.type_of_expr(&reference.expr);
        }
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
        // 範囲の中の入れ物 (`Arena<K, T>`) の貸す関数が型の引数 (`&mut T`) を貸すなら、受け手の欄の型の最後の引数が貸す先の型である。
        let lent = self.callee_of(peeled).and_then(|callee| callee.lent_ty.clone()).and_then(|ty| if type_parameter(&ty) { self.generic_element(peeled) } else { Some(ty) });
        lent.or_else(|| self.element_type(init))
    }

    /// 標準の入れ物の欄から貸す式 (`self.queues.get_mut(..)?`、`self.timers.iter_mut().find(..)`) が指す要素の型。
    /// `a.b.method(..)` の受け手の欄 `b` の型の、最後の型の引数 (`Arena<kind::Process, Process>` なら `Process`)。
    pub(super) fn generic_element(&self, call: &syn::Expr) -> Option<String> {
        let syn::Expr::MethodCall(call) = call else { return None };
        if self.passes_through(call) {
            return self.generic_element(&call.receiver);
        }
        last_argument(self.field_full_type(&call.receiver)?)
    }

    /// 欄の式 (`a.b`) の、宣言に書いた型の全体 (`Arena<kind::Process, Process>`)。欄でなければ `None`。
    fn field_full_type(&self, receiver: &syn::Expr) -> Option<&str> {
        let syn::Expr::Field(field) = receiver else { return None };
        let syn::Member::Named(name) = &field.member else { return None };
        let owner = self.type_of_expr(&field.base)?;
        let unref = owner.trim_start_matches('&').trim_start_matches("mut ");
        self.funcs.field_full(&self.func.path, unref.split(['<', ' ']).next().unwrap_or(unref), &name.to_string())
    }

    pub(super) fn element_type(&self, init: &syn::Expr) -> Option<String> {
        match init {
            syn::Expr::Try(inner) => self.element_type(&inner.expr),
            syn::Expr::Paren(inner) => self.element_type(&inner.expr),
            syn::Expr::MethodCall(call) => {
                let method = call.method.to_string();
                if STD_LENDS.contains(&method.as_str()) {
                    let full = self.field_full_type(&call.receiver)?;
                    // 標準の入れ物の欄だけ: 範囲の中の型の `get_mut` が返すものは、その契約が決める。
                    let container = full.split(['<', ' ']).next().unwrap_or(full);
                    return STD_TYPES.contains(&container).then(|| last_argument(full)).flatten();
                }
                if ADAPTERS.contains(&method.as_str()) || ELEMENT_TAKERS.contains(&method.as_str()) || PASS_THROUGH.contains(&method.as_str()) {
                    return self.element_type(&call.receiver);
                }
                None
            }
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
                | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_)
                | syn::Expr::If(_) | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_)
                | syn::Expr::Loop(_) | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::Path(_) | syn::Expr::Range(_)
                | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_) | syn::Expr::Struct(_)
                | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_) | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_)
                | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => None,
        }
    }

    /// 式 (欄か引数) の型が開いたファイル (`File`) を持つか。
    pub(super) fn file_root(&self, expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::Field(field) => {
                let syn::Member::Named(name) = &field.member else { return false };
                self.type_of_expr(&field.base).is_some_and(|ty| self.funcs.holds_file(&self.func.path, ty.trim_start_matches('&'), &name.to_string()))
            }
            syn::Expr::Path(path) => path.path.get_ident().is_some_and(|ident| {
                let name = ident.to_string();
                self.func.params.iter().any(|(param, ty, _)| *param == name && ty.split(|c: char| !c.is_alphanumeric() && c != '_').any(|word| word == "File"))
            }),
            syn::Expr::Paren(inner) => self.file_root(&inner.expr),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
                | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::If(_)
                | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_)
                | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::MethodCall(_) | syn::Expr::Range(_)
                | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_)
                | syn::Expr::Struct(_) | syn::Expr::Try(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_)
                | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => false,
        }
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
                let unref = base.trim_start_matches('&').trim_start_matches("mut ");
                let head = unref.split(['<', ' ']).next().unwrap_or(unref);
                self.funcs.fields_of(&self.func.path, head)?.iter().find(|(field, _)| name == field).map(|(_, ty)| ty.clone())
            }
            syn::Expr::Paren(inner) => self.type_of_expr(&inner.expr),
            // 貸す呼び出しの `?` (`self.objects.get_mut(..).ok_or(..)?.waiters`) は、貸す先の型。
            syn::Expr::Try(_) => self.lent_type(expr),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
                | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::If(_)
                | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_)
                | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::MethodCall(_) | syn::Expr::Range(_)
                | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_)
                | syn::Expr::Struct(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_)
                | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => None,
        }
    }

    /// 式の値が書き換えられる参照として指しうる場所。`match` や `if` は枝のどれか、組は要素のどれか。
    pub(super) fn lent_source(&self, init: &syn::Expr) -> Option<Place> {
        match init {
            syn::Expr::Path(path) => path.path.get_ident().and_then(|ident| self.tracked(&ident.to_string())),
            syn::Expr::Reference(reference) if reference.mutability.is_some() => self.root(&reference.expr),
            syn::Expr::MethodCall(_) => self.lent_by(init),
            syn::Expr::Call(_) => self.lent_by_call(init),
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
                | syn::Expr::Break(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_) | syn::Expr::Const(_)
                | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_)
                | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_)
                | syn::Expr::Macro(_) | syn::Expr::Range(_) | syn::Expr::RawAddr(_) | syn::Expr::Reference(_)
                | syn::Expr::Repeat(_) | syn::Expr::Return(_) | syn::Expr::Struct(_) | syn::Expr::TryBlock(_)
                | syn::Expr::Unary(_) | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_)
                | _ => None,
        }
    }

    /// 受け手か引数として渡した式の根。貸す呼び出しの結果なら貸す先 (`self.fpu().push(..)` も
    /// `load(self.fpu(), ..)` も `self.fpu`)。
    pub(super) fn passed_root(&self, expr: &syn::Expr) -> Option<Place> {
        self.lent_by(expr).or_else(|| self.root(expr))
    }

    /// 書き換えられる参照を返しうる呼び出しが、どこを貸すか。呼んだ関数の「変える」が一か所なら
    /// そこ、そうでなければ受け手の根。
    pub(super) fn lent_by(&self, expr: &syn::Expr) -> Option<Place> {
        let syn::Expr::MethodCall(call) = expr else { return None };
        let method = call.method.to_string();
        if let Some(callee) = self.callee_of(expr) {
            if callee.shares && !callee.lends && !callee.takes_guard && matches!(callee.receiver, Receiver::Unique | Receiver::Shared) {
                return self.shared_by(callee, &call.receiver);
            }
            // `&self` で貸すのは、内側の可変性 (錠の guard など) を通したときだけである。
            if !callee.lends || callee.takes_guard || !matches!(callee.receiver, Receiver::Unique | Receiver::Shared) {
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
        } else if ADAPTERS.contains(&method.as_str()) || ELEMENT_TAKERS.contains(&method.as_str()) || PASS_THROUGH.contains(&method.as_str()) || method == "and_then" {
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

    /// 共有の参照を返すメソッドの結果が指す場所。受け手の型の欄が一つだけなら、その欄の中を指す
    /// (参照は受け手の中のどこかを指し、欄が一つならそれしかない)。そうでなければ受け手の根。
    /// この場所への書き込みとして数えるのは、内側の可変性のメソッド (`store` など) だけである
    /// (共有の参照の上では、受け手を書き換える普通のメソッドは呼べない)。
    fn shared_by(&self, callee: &Func, receiver: &syn::Expr) -> Option<Place> {
        let mut place = self.root(receiver)?;
        if place.field.is_none() && let Some(ty) = callee.type_name()
            && let Some([(only, _)]) = self.funcs.fields_of(&callee.path, ty).map(Vec::as_slice) {
                place.field = Some(only.clone());
            }
        Some(place)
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
            syn::Pat::Type(typed) => self.alias(&typed.pat, source),
            syn::Pat::Or(or) => {
                for case in &or.cases {
                    self.alias(case, source);
                }
            }
            syn::Pat::Const(_) | syn::Pat::Lit(_) | syn::Pat::Macro(_) | syn::Pat::Paren(_) | syn::Pat::Path(_)
                | syn::Pat::Range(_) | syn::Pat::Rest(_) | syn::Pat::Slice(_) | syn::Pat::Verbatim(_)
                | syn::Pat::Wild(_) | _ => {}
        }
    }

    pub(super) fn mac(&mut self, mac: &syn::Macro, wrote: bool) -> bool {
        let name = mac.path.segments.last().map(|segment| segment.ident.to_string()).unwrap_or_default();
        let tokens: Vec<TokenTree> = mac.tokens.clone().into_iter().collect();
        let mut now = wrote;
        if matches!(name.as_str(), "write" | "writeln")
            && let Some(TokenTree::Ident(first)) = tokens.first()
                && let Some(place) = self.tracked(&first.to_string())
                    && self.write(place) {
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
            found |= self.write(place);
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

/// 型の引数の名前か (`T`、`C` のような大文字一字)。
pub(super) fn type_parameter(ty: &str) -> bool {
    let mut chars = ty.chars();
    chars.next().is_some_and(|first| first.is_ascii_uppercase()) && chars.next().is_none()
}
