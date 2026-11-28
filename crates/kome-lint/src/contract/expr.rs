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
                    self.tail_exit(expr, before, after);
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
        then || other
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
            out |= self.expr(&arm.body, arm_state, tail);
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
        if let Some(root) = self.root(&node.left) {
            self.write(root);
            return true;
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
                self.write(root);
                return true;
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
                self.write(root);
                self.lending_now = false;
                // 貸すための借用は、それ自身では何も書かない (失敗の経路では書き込みとしない)。
                return !self.func.lends;
            }
        inner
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
                call.args.iter().fold(receiver, |now, arg| self.expr(arg, now, false))
            }
            syn::Expr::Call(call) => {
                let func = self.expr(&call.func, wrote, false);
                call.args.iter().fold(func, |now, arg| self.expr(arg, now, false))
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
        let before = self.writes.len();
        match expr {
            syn::Expr::MethodCall(call) if self.passes_through(call) => {
                let inner = self.call_effects(&call.receiver);
                return inner || self.passed(call.args.iter());
            }
            // 貸すだけの呼び出しは、貸す関数の中でだけ書き込みとして数える (呼んだ側へ貸し続ける)。
            syn::Expr::MethodCall(call) if self.lending_call(expr) && !self.func.lends => {
                return self.passed(call.args.iter());
            }
            syn::Expr::MethodCall(call) => {
                self.lending_now = self.lending_call(expr);
                let method = call.method.to_string();
                let on_self = matches!(&*call.receiver, syn::Expr::Path(path) if path.path.is_ident("self"));
                let receiver = if on_self { self.tracked("self") } else { self.root(&call.receiver) };
                match self.callee_of(expr) {
                    Some(callee) if self.frame_places_of(callee).is_some() => {
                        let args: Vec<(String, Option<Place>)> =
                            callee.params.iter().zip(call.args.iter()).map(|((name, _, _), arg)| (name.clone(), self.root(arg))).collect();
                        self.callee_writes(callee, receiver, &args);
                    }
                    Some(callee) => {
                        if let (Receiver::Unique, Some(place)) = (callee.receiver, receiver) {
                            self.write(place);
                        }
                        self.passed(call.args.iter());
                    }
                    None => {
                        if let Some(place) = receiver {
                            let shared = !self.unique_base(&place.base);
                            let ty = self.type_of(&place);
                            if self.changes_receiver(ty.as_deref(), &method, shared) {
                                if shared { self.write_interior(place) } else { self.write(place) }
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
            syn::Expr::Call(call) => match self.callee_of(expr) {
                Some(callee) if self.frame_places_of(callee).is_some() => {
                    let roots: Vec<Option<Place>> = call.args.iter().map(|arg| self.root(arg)).collect();
                    let (receiver, rest) = match callee.receiver {
                        Receiver::None => (None, roots.as_slice()),
                        Receiver::Shared | Receiver::Unique | Receiver::Value => (roots.first().cloned().flatten(), roots.get(1..).unwrap_or(&[])),
                    };
                    let args: Vec<(String, Option<Place>)> = callee.params.iter().zip(rest.iter()).map(|((name, _, _), root)| (name.clone(), root.clone())).collect();
                    self.callee_writes(callee, receiver, &args);
                }
                Some(_) | None => {
                    // 貸す関数の中で `Some(r)` などに包むのは、呼んだ側へ貸すためである。
                    self.lending_now = self.func.lends && constructor(&call.func);
                    self.passed(call.args.iter());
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

    /// 引数として渡した `&mut` の引数や `self` を書き込みとして数える。
    pub(super) fn passed<'e>(&mut self, args: impl Iterator<Item = &'e syn::Expr>) -> bool {
        let mut found = false;
        for arg in args {
            if let syn::Expr::Path(path) = arg
                && let Some(ident) = path.path.get_ident() {
                    let name = ident.to_string();
                    if (self.unique_base(&name) || (self.aliases.contains_key(&name) && self.aliases.get(&name).is_some_and(|place| self.unique_base(&place.base))))
                        && let Some(place) = self.tracked(&name) {
                            self.write(place);
                            found = true;
                        }
                }
        }
        found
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
