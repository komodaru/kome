//! 資源を名指す操作が、名指したプロセスの保持を確かめていることを、構文の形 (syn) で確かめる
//! (レビュー 38ccff8 §7.3)。
//!
//! kome の資源の固定を増やすのは `Kernel::pin` と、資源の値の `Object::add_pin` だけである。どちらかを呼ぶ関数は、同じ関数の中で
//! `can_pin` か `can_notify` (どちらも `holds_object` で保持を確かめる) を通すか、そうした確かめを
//! 済ませた関数を前提に持つ (`parcel_depart` は `parcel_sendable` の後にだけ呼ぶ)。
//! 固定を足せるかの判定 `can_pin` と、数を変える `signal` と、読むだけの口 (`signal_count`、`backing_len`、
//! `channel_queued`、`next_message_len`) は、保持の一覧の `require` (通信路のどちらかの端は `require_end`) を呼ぶ
//! (自前レビュー e1d5472 §S2)。`Kernel` の公開の関数で資源の ID を引数に取るものは、名指す側の
//! `ProcessId` か `ThreadId` も取る。
//!
//! 確かめの呼び出し (`can_pin`、`can_notify`、`require`) は、その結果を呼んだ側へ伝えるときだけ数える
//! (レビュー 40582d5 §6)。伝える形は二つ: `?` を付けて呼ぶか、関数の本体の最後の式 (戻り値) として呼ぶ。
//! `let _ = self.can_notify(..);`、`.ok()`、`.is_ok()` のように結果を捨てる呼び出しは、確かめていないとみなす。
//!
//! 見ないもの: 確かめと固定の順序 (固定の後に確かめても通る)、確かめの対象が固定する資源と同じか、
//! `?` を付けた式の値をさらに捨てる書き方 (`let _ = (|| { self.can_pin(..)?; Ok(()) })();` のような閉包)。
//! 順序と対象は、試験 (`only_a_holder_may_name_a_resource`)、決定的シミュレーション、TLA+ の ObjectLife が確かめる。

use syn::spanned::Spanned;
use syn::visit::Visit;

/// 見つけた誤り: ファイル、行、文。
pub(crate) type Found = (String, usize, String);

/// 確かめを済ませた関数を前提に `pin` を呼ぶ関数と、その前提の関数。前提の関数は `can_pin` を呼ぶ。
const PRECHECKED: [(&str, &str); 1] = [("parcel_depart", "parcel_sendable")];
/// 保持を確かめるメソッド (`Holdings::require` と、通信路の端の `Process::require_end`)。
const HOLDS: [&str; 2] = ["require", "require_end"];
/// `Kernel` の中で、保持の確かめ (`HOLDS`) を自分で呼ばなければならない関数: 固定を足せるかの判定、数の変更、
/// 読むだけの口 (自前レビュー e1d5472 §S2)。
const MUST_HOLD: [&str; 6] = ["can_pin", "signal", "signal_count", "backing_len", "channel_queued", "next_message_len"];
/// 資源を指す ID の型。`Kernel` の公開の関数がこれを引数に取るなら、名指したプロセス (`ProcessId`) か、
/// プロセスの決まるスレッド (`ThreadId`) も取る (読むだけの口も含む。自前レビュー e1d5472 §S2)。
const NAMED: [&str; 3] = ["ObjectId", "ChannelId", "BackingId"];
/// 名指す側を決める ID の型。
const NAMERS: [&str; 2] = ["ProcessId", "ThreadId"];
/// 名指す側を取らずに資源の ID を受け取ってよい `Kernel` の公開の関数と、その理由。どれもホストが全ての
/// プロセスについて問う口で、ゲストの名指しを中継する口ではない。
const HOST_QUERIES: [(&str, &str); 1] = [("executable_views", "書き込まれた実体を実行できる権限で見せている全てのプロセスの範囲を、変換済みのコードを捨てるホストが知る")];
/// 確かめを別の確かめに任せる関数と、任せる先。`can_notify` を通った呼び出しを確かめ済みとみなすので、
/// `can_notify` は `can_pin` の結果を伝えなければならない。
const DELEGATES: [(&str, &str); 1] = [("can_notify", "can_pin")];

/// 関数の名前、その中で `self.<名前>(..)` として呼んだメソッドの名前、どの受け手でも呼んだメソッドの名前、
/// 結果を呼んだ側へ伝えた (`?` か戻り値) メソッドの名前、行。
struct Function {
    name: String,
    /// `impl` の型の名前 (`Kernel` など)。
    owner: String,
    /// 公開の関数か (`pub`)。
    public: bool,
    /// 引数の型に現れる型の名前 (経路の最後の部分)。
    params: Vec<String>,
    calls: Vec<String>,
    any: Vec<String>,
    propagated: Vec<String>,
    line: usize,
}

#[derive(Default)]
struct Calls {
    names: Vec<String>,
    any: Vec<String>,
    propagated: Vec<String>,
}

impl Calls {
    /// 関数の本体の最後の式 (戻り値) がメソッドの呼び出しなら、その結果は呼んだ側へ伝わる。
    fn tail(&mut self, block: &syn::Block) {
        if let Some(syn::Stmt::Expr(syn::Expr::MethodCall(call), None)) = block.stmts.last() {
            self.propagated.push(call.method.to_string());
        }
    }
}

impl<'a> Visit<'a> for Calls {
    fn visit_expr_method_call(&mut self, call: &'a syn::ExprMethodCall) {
        self.any.push(call.method.to_string());
        if let syn::Expr::Path(receiver) = call.receiver.as_ref()
            && receiver.path.is_ident("self")
        {
            self.names.push(call.method.to_string());
        }
        syn::visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_try(&mut self, tried: &'a syn::ExprTry) {
        if let syn::Expr::MethodCall(call) = tried.expr.as_ref() {
            self.propagated.push(call.method.to_string());
        }
        syn::visit::visit_expr_try(self, tried);
    }
}

#[derive(Default)]
struct Functions {
    found: Vec<Function>,
    /// いま読んでいる `impl` の型の名前。
    owner: String,
}

/// 型の中に現れる型の名前 (経路の最後の部分) を集める。
#[derive(Default)]
struct TypeNames {
    names: Vec<String>,
}

impl<'a> Visit<'a> for TypeNames {
    /// 閉包や関数の型の引数 (`impl FnMut(ProcessId, ..)`) は、呼ぶ側が名指す ID ではない。
    fn visit_type_impl_trait(&mut self, _: &'a syn::TypeImplTrait) {}

    fn visit_type_bare_fn(&mut self, _: &'a syn::TypeBareFn) {}

    fn visit_type_path(&mut self, path: &'a syn::TypePath) {
        if let Some(last) = path.path.segments.last() {
            self.names.push(last.ident.to_string());
        }
        syn::visit::visit_type_path(self, path);
    }
}

impl<'a> Visit<'a> for Functions {
    fn visit_impl_item_fn(&mut self, item: &'a syn::ImplItemFn) {
        let mut calls = Calls::default();
        calls.visit_block(&item.block);
        calls.tail(&item.block);
        let mut params = TypeNames::default();
        for input in &item.sig.inputs {
            if let syn::FnArg::Typed(typed) = input {
                params.visit_type(&typed.ty);
            }
        }
        self.found.push(Function {
            name: item.sig.ident.to_string(),
            owner: self.owner.clone(),
            public: matches!(item.vis, syn::Visibility::Public(_)),
            params: params.names,
            calls: calls.names,
            any: calls.any,
            propagated: calls.propagated,
            line: item.sig.span().start().line,
        });
        syn::visit::visit_impl_item_fn(self, item);
    }

    fn visit_item_impl(&mut self, item: &'a syn::ItemImpl) {
        let outer = core::mem::take(&mut self.owner);
        if let syn::Type::Path(path) = item.self_ty.as_ref()
            && let Some(last) = path.path.segments.last()
        {
            self.owner = last.ident.to_string();
        }
        syn::visit::visit_item_impl(self, item);
        self.owner = outer;
    }

    fn visit_item_mod(&mut self, item: &'a syn::ItemMod) {
        // 試験のモジュールは、規則の対象にしない。
        let tests = item.attrs.iter().any(|attribute| attribute.path().is_ident("cfg") && quote::quote!(#attribute).to_string().contains("test"));
        if !tests {
            syn::visit::visit_item_mod(self, item);
        }
    }
}

/// kome の本体のファイル (`files`) を調べる。
pub(crate) fn check(files: &[(&str, &str)]) -> Vec<Found> {
    let mut found = Vec::new();
    let mut all: Vec<(String, Function)> = Vec::new();
    for (path, text) in files {
        match syn::parse_file(text) {
            Ok(file) => {
                let mut functions = Functions::default();
                functions.visit_file(&file);
                all.extend(functions.found.into_iter().map(|function| ((*path).to_owned(), function)));
            }
            Err(error) => found.push(((*path).to_owned(), 1, format!("構文を読めない: {error}"))),
        }
    }
    let calls = |function: &Function, name: &str| function.calls.iter().any(|call| call == name);
    let propagated = |function: &Function, name: &str| function.propagated.iter().any(|call| call == name);
    // 確かめは、結果を伝えたときだけ数える。`self.` で呼び、かつ `?` か戻り値で結果を伝える。
    let checked = |function: &Function| ["can_pin", "can_notify"].iter().any(|name| calls(function, name) && propagated(function, name));
    // `Kernel::pin` 自身は、`add_pin` を呼ぶ入口で、前提を呼んだ側が確かめる。
    let pins = |function: &Function| calls(function, "pin") || (function.name != "pin" && function.any.iter().any(|call| call == "add_pin"));
    for (path, function) in &all {
        if !pins(function) || checked(function) {
            continue;
        }
        match PRECHECKED.iter().find(|(name, _)| *name == function.name) {
            Some((_, before)) => {
                let before_checks = all.iter().any(|(_, other)| other.name == *before && checked(other));
                if !before_checks {
                    found.push((path.clone(), function.line, format!("`{}` の前提の `{before}` が、固定を足す前に保持を確かめていない (can_pin)", function.name)));
                }
            }
            None => found.push((
                path.clone(),
                function.line,
                format!("`{}` が資源を固定する (pin) のに、名指したプロセスの保持を確かめていない (can_pin か can_notify を通す)", function.name),
            )),
        }
    }
    for name in MUST_HOLD {
        match all.iter().find(|(_, function)| function.name == name && function.owner == "Kernel") {
            Some((path, function)) if !HOLDS.iter().any(|holds| propagated(function, holds)) => {
                found.push((path.clone(), function.line, format!("`{name}` が、名指したプロセスの保持を確かめていない ({} を呼び、その結果を `?` で伝える)", HOLDS.join(" か "))));
            }
            Some(_) => {}
            None => found.push(("crates/kome/src/object.rs".to_owned(), 1, format!("`{name}` が見つからない"))),
        }
    }
    for (path, function) in all.iter().filter(|(_, function)| function.owner == "Kernel" && function.public) {
        let names = function.params.iter().any(|param| NAMED.contains(&param.as_str()));
        let namer = function.params.iter().any(|param| NAMERS.contains(&param.as_str()));
        if names && !namer && !HOST_QUERIES.iter().any(|(name, _)| *name == function.name) {
            found.push((
                path.clone(),
                function.line,
                format!("`{}` が資源を ID で名指すのに、名指す側 ({}) を取らない。読むだけの口も、保持しているプロセスにだけ答える", function.name, NAMERS.join(" か ")),
            ));
        }
    }
    for (name, delegate) in DELEGATES {
        match all.iter().find(|(_, function)| function.name == name) {
            Some((path, function)) if !(calls(function, delegate) && propagated(function, delegate)) => {
                found.push((path.clone(), function.line, format!("`{name}` が、`{delegate}` の結果を `?` か戻り値で伝えていない (保持を確かめていない)")));
            }
            Some(_) => {}
            None => found.push(("crates/kome/src/object.rs".to_owned(), 1, format!("`{name}` が見つからない"))),
        }
    }
    found
}
