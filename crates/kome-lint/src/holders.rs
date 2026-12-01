//! 資源を名指す操作が、名指したプロセスの保持を確かめていることを、構文の形 (syn) で確かめる
//! (レビュー 38ccff8 §7.3)。
//!
//! kome の資源の固定を増やすのは `Kernel::pin` と、資源の値の `Object::add_pin` だけである。どちらかを呼ぶ関数は、同じ関数の中で
//! `can_pin` か `can_notify` (どちらも `holds_object` で保持を確かめる) を通すか、そうした確かめを
//! 済ませた関数を前提に持つ (`parcel_depart` は `parcel_sendable` の後にだけ呼ぶ)。
//! 固定を足せるかの判定 `can_pin` と、数を変える `signal` は、保持の一覧の `require` を呼ぶ。

use syn::spanned::Spanned;
use syn::visit::Visit;

/// 見つけた誤り: ファイル、行、文。
pub(crate) type Found = (String, usize, String);

/// 確かめを済ませた関数を前提に `pin` を呼ぶ関数と、その前提の関数。前提の関数は `can_pin` を呼ぶ。
const PRECHECKED: [(&str, &str); 1] = [("parcel_depart", "parcel_sendable")];
/// 保持を確かめるメソッド (`Holdings::require`)。
const HOLDS: &str = "require";
/// `require` を自分で呼ばなければならない関数 (固定を足せるかの判定と、数の変更)。
const MUST_HOLD: [&str; 2] = ["can_pin", "signal"];

/// 関数の名前、その中で `self.<名前>(..)` として呼んだメソッドの名前、どの受け手でも呼んだメソッドの名前、行。
struct Function {
    name: String,
    calls: Vec<String>,
    any: Vec<String>,
    line: usize,
}

#[derive(Default)]
struct Calls {
    names: Vec<String>,
    any: Vec<String>,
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
}

#[derive(Default)]
struct Functions {
    found: Vec<Function>,
}

impl<'a> Visit<'a> for Functions {
    fn visit_impl_item_fn(&mut self, item: &'a syn::ImplItemFn) {
        let mut calls = Calls::default();
        calls.visit_block(&item.block);
        self.found.push(Function { name: item.sig.ident.to_string(), calls: calls.names, any: calls.any, line: item.sig.span().start().line });
        syn::visit::visit_impl_item_fn(self, item);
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
    let checked = |function: &Function| calls(function, "can_pin") || calls(function, "can_notify");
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
        match all.iter().find(|(_, function)| function.name == name) {
            Some((path, function)) if !function.any.iter().any(|call| call == HOLDS) => {
                found.push((path.clone(), function.line, format!("`{name}` が、名指したプロセスの保持を確かめていない ({HOLDS})")));
            }
            Some(_) => {}
            None => found.push(("crates/kome/src/object.rs".to_owned(), 1, format!("`{name}` が見つからない"))),
        }
    }
    found
}
