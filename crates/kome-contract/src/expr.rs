//! 本体をたどる: 式ごとの書き込みと失敗の経路、呼び出しの作用。

use super::*;

impl<'a> Flow<'a> {
    pub(super) fn expr(&mut self, expr: &syn::Expr, wrote: bool, tail: bool) -> bool {
        match expr {
            syn::Expr::Block(block) => self.block(&block.block, wrote, tail),
            syn::Expr::Unsafe(block) => self.block(&block.block, wrote, tail),
            syn::Expr::Const(block) => self.block(&block.block, wrote, tail),
            syn::Expr::If(node) => self.if_expr(node, wrote, tail),
            syn::Expr::Let(node) => {
                let now = self.expr(&node.expr, wrote, false);
                self.bind(&node.pat, &node.expr);
                now
            }
            syn::Expr::Match(node) => self.match_expr(node, wrote, tail),
            syn::Expr::Loop(node) => {
                let once = self.block(&node.body, wrote, false);
                self.block(&node.body, once, false)
            }
            syn::Expr::While(node) => self.while_expr(node, wrote),
            syn::Expr::ForLoop(node) => self.for_expr(node, wrote),
            syn::Expr::Closure(node) => {
                self.closure = self.closure.saturating_add(1);
                let inside = self.expr(&node.body, false, false);
                self.closure = self.closure.saturating_sub(1);
                wrote || inside
            }
            syn::Expr::Try(node) => self.try_expr(expr, node, wrote),
            syn::Expr::Return(node) => self.return_expr(expr, node, wrote),
            syn::Expr::Assign(node) => self.assign_expr(node, wrote),
            syn::Expr::Binary(node) => self.binary_expr(node, wrote),
            syn::Expr::Reference(node) => self.reference_expr(node, wrote),
            syn::Expr::MethodCall(_) | syn::Expr::Call(_) => {
                let before = self.args_of(expr, wrote);
                let changed = self.call_effects(expr);
                let after = before || changed;
                if tail {
                    // `a.or_else(|| b)` が何も変えずに失敗するなら、失敗の経路は `a` の書き込みより前から続く。
                    let chained = matches!(expr, syn::Expr::MethodCall(call) if call.method == "or_else") && self.strong_call(expr);
                    self.tail_exit(expr, if chained { wrote } else { before }, after);
                }
                after
            }
            syn::Expr::Macro(node) => self.mac(&node.mac, wrote),
            syn::Expr::Paren(node) => self.expr(&node.expr, wrote, tail),
            syn::Expr::Group(node) => self.expr(&node.expr, wrote, tail),
            syn::Expr::Field(node) => {
                let now = self.expr(&node.base, wrote, false);
                if tail {
                    self.tail_exit(expr, now, now);
                }
                now
            }
            syn::Expr::Index(node) => {
                let base = self.expr(&node.expr, wrote, false);
                self.expr(&node.index, base, false)
            }
            syn::Expr::Unary(node) => self.expr(&node.expr, wrote, false),
            syn::Expr::Cast(node) => self.expr(&node.expr, wrote, false),
            syn::Expr::Tuple(node) => node.elems.iter().fold(wrote, |now, elem| self.expr(elem, now, false)),
            syn::Expr::Array(node) => node.elems.iter().fold(wrote, |now, elem| self.expr(elem, now, false)),
            syn::Expr::Repeat(node) => self.expr(&node.expr, wrote, false),
            syn::Expr::Struct(node) => {
                let fields = node.fields.iter().fold(wrote, |now, field| self.expr(&field.expr, now, false));
                // 返す値の欄へ `&mut` で受け取った引数を入れる (`Memory { backings, .. }`) のは、呼んだ側へ
                // 貸すことである: 返した値を通して書きうるので「変える」に要る (それ自身は書かない)。
                if tail {
                    self.lending_now = true;
                    self.passed(node.fields.iter().map(|field| &field.expr));
                    self.lending_now = false;
                }
                node.rest.as_ref().map_or(fields, |rest| self.expr(rest, fields, false))
            }
            syn::Expr::Range(node) => {
                let start = node.start.as_ref().map_or(wrote, |start| self.expr(start, wrote, false));
                node.end.as_ref().map_or(start, |end| self.expr(end, start, false))
            }
            syn::Expr::Break(node) => node.expr.as_ref().map_or(wrote, |value| self.expr(value, wrote, false)),
            syn::Expr::Path(_) => {
                if tail {
                    self.tail_exit(expr, wrote, wrote);
                }
                wrote
            }
            syn::Expr::Await(node) => self.expr(&node.base, wrote, false),
            syn::Expr::Async(node) => self.block(&node.block, wrote, false),
            syn::Expr::TryBlock(node) => self.block(&node.block, wrote, false),
            syn::Expr::Yield(node) => node.expr.as_ref().map_or(wrote, |value| self.expr(value, wrote, false)),
            syn::Expr::Lit(_) | syn::Expr::Continue(_) | syn::Expr::Infer(_) | syn::Expr::Verbatim(_) | syn::Expr::RawAddr(_) => wrote,
            _ => wrote,
        }
    }

    /// `if` の条件と二つの枝。
    pub(super) fn if_expr(&mut self, node: &syn::ExprIf, wrote: bool, tail: bool) -> bool {
        let after_cond = self.expr(&node.cond, wrote, false);
        let then = self.block(&node.then_branch, after_cond, tail);
        let other = match &node.else_branch {
            Some((_, branch)) => self.expr(branch, after_cond, tail),
            None => after_cond,
        };
        // 必ず `return` で抜ける枝の書き込みは、`if` の後へ続かない (その枝の中の抜け方は枝の中で数えた)。
        match (returns(&node.then_branch), node.else_branch.as_ref().is_some_and(|(_, branch)| returns_expr(branch))) {
            (true, true) => after_cond,
            (true, false) => other,
            (false, true) => then,
            (false, false) => then || other,
        }
    }

    /// `match` の値と、腕ごとの束縛と本体。
    pub(super) fn match_expr(&mut self, node: &syn::ExprMatch, wrote: bool, tail: bool) -> bool {
        let now = self.expr(&node.expr, wrote, false);
        let scrutinee = &node.expr;
        let mut out = now;
        for arm in &node.arms {
            self.bind(&arm.pat, scrutinee);
            let mut arm_state = now;
            if let Some((_, guard)) = &arm.guard {
                arm_state = self.expr(guard, arm_state, false);
            }
            let body = self.expr(&arm.body, arm_state, tail);
            if !returns_expr(&arm.body) {
                out |= body;
            }
        }
        out
    }

    /// `while` の条件と本体を二周ぶん。
    pub(super) fn while_expr(&mut self, node: &syn::ExprWhile, wrote: bool) -> bool {
        let cond = self.expr(&node.cond, wrote, false);
        let once = self.block(&node.body, cond, false);
        let again = self.expr(&node.cond, once, false);
        let twice = self.block(&node.body, again, false);
        cond || twice
    }

    /// `for` の値と本体を二周ぶん。
    pub(super) fn for_expr(&mut self, node: &syn::ExprForLoop, wrote: bool) -> bool {
        let start = self.expr(&node.expr, wrote, false);
        self.bind(&node.pat, &node.expr);
        let once = self.block(&node.body, start, false);
        let twice = self.block(&node.body, once, false);
        start || twice
    }

    /// `?`: 失敗で抜ける位置。
    pub(super) fn try_expr(&mut self, expr: &syn::Expr, node: &syn::ExprTry, wrote: bool) -> bool {
        let inner = &*node.expr;
        if self.strong_call(inner) {
            let before = self.args_of(inner, wrote);
            self.exit(expr, before);
            let changed = self.call_effects(inner);
            before || changed
        } else {
            let after = self.expr(inner, wrote, false);
            self.exit(expr, after);
            after
        }
    }

    /// `return`: 失敗を返すなら抜ける位置。
    pub(super) fn return_expr(&mut self, expr: &syn::Expr, node: &syn::ExprReturn, wrote: bool) -> bool {
        let after = node.expr.as_ref().map_or(wrote, |value| self.expr(value, wrote, false));
        if self.fails() {
            match node.expr.as_deref().map(Flow::err_like) {
                Some(Some(false)) | None => {}
                Some(Some(true)) => self.exit(expr, after),
                Some(None) => {
                    let before = node.expr.as_deref().map_or(wrote, |value| match self.callee_of(value) {
                        Some(callee) if Flow::strong(callee) => wrote,
                        // 標準の、失敗しても何も変えないメソッド (`pop`、入れ物の `remove`) の結果をそのまま返す。
                        Some(_) | None if self.strong_call(value) => wrote,
                        Some(_) | None => after,
                    });
                    self.exit(expr, before);
                }
            }
        }
        after
    }

    /// 代入: 左辺の根への書き込み。
    pub(super) fn assign_expr(&mut self, node: &syn::ExprAssign, wrote: bool) -> bool {
        let value = self.expr(&node.right, wrote, false);
        let place = self.expr(&node.left, value, false);
        // `(self.a, self.b) = (..)` は組の各々の根への書き込み。
        if let syn::Expr::Tuple(tuple) = &*node.left {
            let roots: Vec<Place> = tuple.elems.iter().filter_map(|elem| self.root(elem)).collect();
            let mut any = false;
            for root in roots {
                any |= self.write(root);
            }
            return any || place;
        }
        if let Some(root) = self.root(&node.left) {
            return self.write(root) || place;
        }
        place
    }

    /// 二項演算: 複合代入なら左辺の根への書き込み。
    pub(super) fn binary_expr(&mut self, node: &syn::ExprBinary, wrote: bool) -> bool {
        let left = self.expr(&node.left, wrote, false);
        let right = self.expr(&node.right, left, false);
        let compound = matches!(
            node.op,
            syn::BinOp::AddAssign(_)
                | syn::BinOp::SubAssign(_)
                | syn::BinOp::MulAssign(_)
                | syn::BinOp::DivAssign(_)
                | syn::BinOp::RemAssign(_)
                | syn::BinOp::BitXorAssign(_)
                | syn::BinOp::BitAndAssign(_)
                | syn::BinOp::BitOrAssign(_)
                | syn::BinOp::ShlAssign(_)
                | syn::BinOp::ShrAssign(_)
        );
        if compound
            && let Some(root) = self.root(&node.left) {
                return self.write(root) || right;
            }
        right
    }

    /// `&mut` の借用: 根への書き込み。
    pub(super) fn reference_expr(&mut self, node: &syn::ExprReference, wrote: bool) -> bool {
        let inner = self.expr(&node.expr, wrote, false);
        if node.mutability.is_some()
            && let Some(root) = self.root(&node.expr) {
                // 貸す関数の中の `&mut` は、呼んだ側へ貸すための借用である。
                self.lending_now = self.func.lends;
                let recorded = self.write(root);
                self.lending_now = false;
                // 貸すための借用は、それ自身では何も書かない (失敗の経路では書き込みとしない)。
                return (recorded && !self.func.lends) || inner;
            }
        inner
    }

    /// 引数を一つ評価する。契約のある関数へ渡す `&mut place` は、借用そのものでは何も書かない: 書くのは
    /// 呼んだ関数で、それは呼び出しの書き込み (`call_effects`) が「変える」から数える。ここで数えると、
    /// 失敗しても何も変えない関数 (`insert_sorted(&mut self.pages, ..)`) の失敗が書き込みの後の失敗に見える。
    fn argument(&mut self, arg: &syn::Expr, wrote: bool, contracted: bool) -> bool {
        match arg {
            syn::Expr::Reference(reference) if contracted && reference.mutability.is_some() => self.expr(&reference.expr, wrote, false),
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
                | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_)
                | syn::Expr::If(_) | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_)
                | syn::Expr::Loop(_) | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::MethodCall(_) | syn::Expr::Paren(_)
                | syn::Expr::Path(_) | syn::Expr::Range(_) | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_)
                | syn::Expr::Return(_) | syn::Expr::Struct(_) | syn::Expr::Try(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_)
                | syn::Expr::Unary(_) | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_)
                | _ => self.expr(arg, wrote, false),
        }
    }

    /// 呼び出しの受け手と引数を評価する (呼び出しそのものの書き込みは数えない)。
    pub(super) fn args_of(&mut self, expr: &syn::Expr, wrote: bool) -> bool {
        match expr {
            syn::Expr::MethodCall(call) => {
                let receiver = if self.passes_through(call) {
                    self.args_of(&call.receiver, wrote)
                } else {
                    self.expr(&call.receiver, wrote, false)
                };
                // 受け手が貸すもの (`self.bytes.get_mut(at)`) を閉包が受け取るなら、閉包の引数はその別名
                // (`.is_some_and(|bytes| bytes.fill(0))` は `self.bytes` を変える)。
                let lent = self.lent_source(&call.receiver);
                let contracted = self.callee_of(expr).is_some_and(|callee| callee.contract.is_some());
                call.args.iter().fold(receiver, |now, arg| {
                    if let (Some(source), syn::Expr::Closure(closure)) = (&lent, arg)
                        && let Some(first) = closure.inputs.first()
                    {
                        self.alias(first, source);
                    }
                    self.argument(arg, now, contracted)
                })
            }
            syn::Expr::Call(call) => {
                let func = self.expr(&call.func, wrote, false);
                let contracted = self.callee_of(expr).is_some_and(|callee| callee.contract.is_some());
                call.args.iter().fold(func, |now, arg| self.argument(arg, now, contracted))
            }
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_) | syn::Expr::Const(_)
                | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::If(_)
                | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_)
                | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::Paren(_) | syn::Expr::Path(_) | syn::Expr::Range(_)
                | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_)
                | syn::Expr::Struct(_) | syn::Expr::Try(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_)
                | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => self.expr(expr, wrote, false),
        }
    }

    /// 呼び出しそのものが書き込む場所を数え、書き込んだかを返す。
    pub(super) fn call_effects(&mut self, expr: &syn::Expr) -> bool {
        let capacity = self.capacity_call(expr);
        let inside = capacity || self.capacity_now;
        let outer = core::mem::replace(&mut self.capacity_now, inside);
        let wrote = self.call_effects_inner(expr);
        self.capacity_now = outer;
        // 容量だけを増やす呼び出しは、失敗の経路に観測できる変化を残さないので、書き込みの前に数える。
        wrote && !capacity
    }

    /// [`Flow::call_effects`] の中身: 呼び出しそのものが書き込む場所を数え、書き込んだかを返す。
    fn call_effects_inner(&mut self, expr: &syn::Expr) -> bool {
        let before = self.writes.len();
        match expr {
            syn::Expr::MethodCall(call) if self.passes_through(call) => {
                let inner = self.call_effects(&call.receiver);
                return inner || self.passed(call.args.iter());
            }
            // 貸すだけの呼び出しは、貸す関数の中でだけ書き込みとして数える (呼んだ側へ貸し続ける)。
            syn::Expr::MethodCall(call) if self.lending_call(expr) && !self.func.lends && !STD_FILLS.contains(&call.method.to_string().as_str()) => {
                return self.passed(call.args.iter());
            }
            syn::Expr::MethodCall(call) => {
                let method = call.method.to_string();
                // 空きなら入れる (`get_or_insert`) のは、貸す関数の外では書き込みである。
                self.lending_now = self.lending_call(expr) && (self.func.lends || !STD_FILLS.contains(&method.as_str()));
                // 開いたファイルへの書き込みと、開き方の `open` (作る・切り詰める) は、ホストのファイルを変える。
                let kind = self.file_kind(&call.receiver);
                if (kind == Some(FileLocal::Handle) && FILE_WRITES.contains(&method.as_str())) || (kind == Some(FileLocal::Opener) && method == "open") {
                    self.write_interior(Place::whole(OUTSIDE_FILES));
                }
                let on_self = matches!(&*call.receiver, syn::Expr::Path(path) if path.path.is_ident("self"));
                let receiver = if on_self { self.tracked("self") } else { self.passed_root(&call.receiver) };
                match self.callee_of(expr) {
                    Some(callee) if self.frame_places_of(callee).is_some() => {
                        let args: Vec<(String, Option<Place>)> =
                            callee.params.iter().zip(call.args.iter()).map(|((name, _, _), arg)| (name.clone(), self.passed_root(arg))).collect();
                        self.callee_writes(callee, receiver, &args);
                    }
                    Some(callee) => {
                        if let (Receiver::Unique, Some(place)) = (callee.receiver, receiver) {
                            self.write(place);
                        }
                        self.passed_to(callee, call.args.iter());
                    }
                    None => {
                        if let Some(place) = receiver {
                            let shared = !self.unique_base(&place.base);
                            // 別名 (`let due = self.timers.iter_mut().min_by_key(..)?`) は場所の中の要素を指しうるので、
                            // 場所の型ではなく、分かっていれば別名の型で読む。
                            let alias = if let syn::Expr::Path(path) = &*call.receiver {
                                path.path.get_ident().map(ToString::to_string).filter(|name| self.aliases.contains_key(name))
                            } else {
                                None
                            };
                            let ty = match &alias {
                                Some(name) => self.alias_types.get(name).cloned(),
                                None => self.expr_type(&call.receiver).or_else(|| self.type_of(&place)),
                            };
                            // 共有の参照の欄 (`kernel: &'a Kernel`) の上のメソッドは、内側の可変性でしか変えない。
                            let shared = shared || (alias.is_none() && self.type_of_expr(&call.receiver).is_some_and(|ty| shared_reference(&ty)));
                            if self.changes_receiver(ty.as_deref(), &method, shared) {
                                if shared { self.write_interior(place) } else { self.write(place); }
                            }
                        }
                        // `.and_then(Option::take)` のように、受け手を変えるメソッドを関数として渡す。
                        let changes = call.args.iter().any(|arg| {
                            matches!(arg, syn::Expr::Path(path) if path.path.segments.len() > 1 && path.path.segments.last().is_some_and(|last| {
                                let name = last.ident.to_string();
                                STD_UNIQUE.contains(&name.as_str()) && !STD_LENDS.contains(&name.as_str())
                            }))
                        });
                        if changes && let Some(place) = self.lent_source(&call.receiver).or_else(|| self.root(&call.receiver)) {
                            self.write(place);
                        }
                        self.passed(call.args.iter());
                    }
                }
            }
            // 貸すだけの関数の呼び出しは、それ自身では書かない (貸す関数は自ら書かないと確かめてある)。
            // 書き込みは、貸した参照を通した代入などで根へ数える。
            syn::Expr::Call(_) if self.lending_call(expr) && !self.func.lends => return false,
            syn::Expr::Call(call) => match self.callee_of(expr) {
                Some(callee) if self.frame_places_of(callee).is_some() => {
                    self.lending_now = callee.lends;
                    let roots: Vec<Option<Place>> = call.args.iter().map(|arg| self.passed_root(arg)).collect();
                    let (receiver, rest) = match callee.receiver {
                        Receiver::None => (None, roots.as_slice()),
                        Receiver::Shared | Receiver::Unique | Receiver::Value => (roots.first().cloned().flatten(), roots.get(1..).unwrap_or(&[])),
                    };
                    let args: Vec<(String, Option<Place>)> = callee.params.iter().zip(rest.iter()).map(|((name, _, _), root)| (name.clone(), root.clone())).collect();
                    self.callee_writes(callee, receiver, &args);
                }
                // 契約はあるが「変える」の無い関数: `&mut` で受け取る引数に渡したものだけが変わりうる。
                Some(callee) if callee.receiver == Receiver::None => {
                    self.passed_to(callee, call.args.iter());
                }
                Some(_) | None => {
                    // 貸す関数の中で `Some(r)` などに包むのは、呼んだ側へ貸すためである。
                    self.lending_now = self.func.lends && constructor(&call.func);
                    self.passed(call.args.iter());
                    if writes_files(&call.func) {
                        self.write_interior(Place::whole(OUTSIDE_FILES));
                    }
                }
            },
            syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
                | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_) | syn::Expr::Const(_)
                | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::If(_)
                | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_)
                | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::Paren(_) | syn::Expr::Path(_) | syn::Expr::Range(_)
                | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_)
                | syn::Expr::Struct(_) | syn::Expr::Try(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_)
                | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => {}
        }
        // 貸すだけの呼び出しは、失敗の経路では書き込みとしない。
        let lent = core::mem::replace(&mut self.lending_now, false);
        !lent && self.writes.len() > before
    }

    /// 呼んだ関数 `callee` の、共有の参照 (`&T`) で受け取る引数に渡したものを除いて、[`Flow::passed`] と
    /// 同じく数える (共有の参照に渡したものは、呼んだ関数の中で変わらない)。
    pub(super) fn passed_to<'e>(&mut self, callee: &Func, args: impl Iterator<Item = &'e syn::Expr>) -> bool {
        let pairs: Vec<(bool, &syn::Expr)> = callee.params.iter().zip(args).filter(|((name, _, _), _)| !callee.shared_params.contains(name)).map(|((_, _, unique), arg)| (*unique, arg)).collect();
        // `&mut` で受け取る引数へ渡した欄 (`env.backings`、`&mut self.a`) は、呼んだ関数が書きうる。
        let mut found = false;
        for (unique, arg) in &pairs {
            if *unique && !matches!(arg, syn::Expr::Path(_))
                && let Some(place) = self.passed_root(arg)
                && self.unique_base(&place.base) {
                    found |= self.write(place);
                }
        }
        self.passed(pairs.into_iter().map(|(_, arg)| arg)) || found
    }

    /// 引数として渡した `&mut` の引数や `self` を書き込みとして数える。
    pub(super) fn passed<'e>(&mut self, args: impl Iterator<Item = &'e syn::Expr>) -> bool {
        let mut found = false;
        for arg in args {
            if let syn::Expr::Path(path) = arg
                && let Some(ident) = path.path.get_ident() {
                    let name = ident.to_string();
                    if (self.unique_base(&name) || (self.aliases.contains_key(&name) && self.aliases.get(&name).is_some_and(|place| self.unique_base(&place.base))))
                        && let Some(place) = self.tracked(&name) {
                            found |= self.write(place);
                        }
                }
        }
        found
    }
}

/// ブロックが必ず `return` (か `panic!`・`unreachable!`) で関数から抜けるか。`break`・`continue` は
/// 繰り返しの中で書き込みを持ち越すので、抜けるとは見なさない。
pub(super) fn returns(block: &syn::Block) -> bool {
    match block.stmts.last() {
        Some(syn::Stmt::Expr(expr, _)) => returns_expr(expr),
        Some(syn::Stmt::Macro(mac)) => mac.mac.path.segments.last().is_some_and(|last| matches!(last.ident.to_string().as_str(), "panic" | "unreachable")),
        Some(syn::Stmt::Local(_) | syn::Stmt::Item(_)) | None => false,
    }
}

/// 式が必ず `return` で関数から抜けるか ([`returns`] と同じ見方)。
pub(super) fn returns_expr(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Return(_) => true,
        syn::Expr::Block(block) => returns(&block.block),
        syn::Expr::Paren(inner) => returns_expr(&inner.expr),
        syn::Expr::Macro(mac) => mac.mac.path.segments.last().is_some_and(|last| matches!(last.ident.to_string().as_str(), "panic" | "unreachable")),
        syn::Expr::If(node) => returns(&node.then_branch) && node.else_branch.as_ref().is_some_and(|(_, other)| returns_expr(other)),
        syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
            | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_) | syn::Expr::Const(_)
            | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_) | syn::Expr::Index(_)
            | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_) | syn::Expr::Loop(_) | syn::Expr::Match(_)
            | syn::Expr::MethodCall(_) | syn::Expr::Path(_) | syn::Expr::Range(_) | syn::Expr::RawAddr(_) | syn::Expr::Reference(_)
            | syn::Expr::Repeat(_) | syn::Expr::Struct(_) | syn::Expr::Try(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_)
            | syn::Expr::Unary(_) | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => false,
    }
}

/// 外のファイルを書き換える標準ライブラリの関数 (`std::fs::write`、`File::create` など) か。
pub(super) fn writes_files(func: &syn::Expr) -> bool {
    let syn::Expr::Path(path) = func else { return false };
    let names: Vec<String> = path.path.segments.iter().map(|segment| segment.ident.to_string()).collect();
    match names.as_slice() {
        [.., module, name] if module == "fs" => FS_WRITES.contains(&name.as_str()),
        [.., ty, name] if ty == "File" => name == "create" || name == "create_new",
        _ => false,
    }
}

/// `None` を失敗に変える (`a.ok_or(..)`) 式か。
pub(super) fn converts_none(expr: &syn::Expr) -> bool {
    matches!(expr, syn::Expr::MethodCall(call) if matches!(call.method.to_string().as_str(), "ok_or" | "ok_or_else"))
}

/// 失敗しても何も変えないと契約が言うか。`Result` なら「失敗: 何も変えない」、`Option` なら
/// 「拒む」が `None` のとき何も変えないと言うこと。
pub(super) fn claims_unchanged(func: &Func) -> bool {
    let Some(contract) = &func.contract else { return false };
    let fail = contract.get(Key::Fail).is_some_and(|clause| clause.plain() == UNCHANGED);
    let refuse = func.option && contract.get(Key::Refuse).is_some_and(|clause| clause.plain().contains(UNCHANGED));
    fail || refuse
}

pub(super) fn frame_of(func: &Func) -> Option<&Clause> {
    func.contract.as_ref().and_then(|contract| contract.get(Key::Frame))
}

pub(super) fn is_base(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Path(path) => path.path.get_ident().is_some(),
        syn::Expr::Paren(inner) => is_base(&inner.expr),
        syn::Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Deref(_)) => is_base(&unary.expr),
        syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)
            | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | syn::Expr::Closure(_)
            | syn::Expr::Const(_) | syn::Expr::Continue(_) | syn::Expr::Field(_) | syn::Expr::ForLoop(_) | syn::Expr::Group(_)
            | syn::Expr::If(_) | syn::Expr::Index(_) | syn::Expr::Infer(_) | syn::Expr::Let(_) | syn::Expr::Lit(_)
            | syn::Expr::Loop(_) | syn::Expr::Macro(_) | syn::Expr::Match(_) | syn::Expr::MethodCall(_) | syn::Expr::Range(_)
            | syn::Expr::RawAddr(_) | syn::Expr::Reference(_) | syn::Expr::Repeat(_) | syn::Expr::Return(_)
            | syn::Expr::Struct(_) | syn::Expr::Try(_) | syn::Expr::TryBlock(_) | syn::Expr::Tuple(_) | syn::Expr::Unary(_)
            | syn::Expr::Unsafe(_) | syn::Expr::Verbatim(_) | syn::Expr::While(_) | syn::Expr::Yield(_) | _ => false,
    }
}

/// 型が共有の参照 (`&T`、`&'a T`) か (`&mut T` でない)。
pub(super) fn shared_reference(ty: &str) -> bool {
    let Some(rest) = ty.strip_prefix('&') else { return false };
    let rest = rest.trim_start();
    let rest = match rest.strip_prefix('\'') {
        Some(lifetime) => lifetime.split_once(' ').map_or("", |(_, after)| after),
        None => rest,
    };
    !rest.trim_start().starts_with("mut ")
}
