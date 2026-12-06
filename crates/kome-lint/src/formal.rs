//! 規則 formal-cover: 公開された関数と、関数を持つモジュールの全てを、何かしらの形式検証が覆う。
//!
//! 台帳 docs/formal.tsv の一行は「項目、道具、証拠」である。項目は `ファイル#型::関数`、`ファイル#関数`
//! (自由な関数)、`ファイル` (モジュール)。道具と証拠は次のどれかで、規則は証拠が実在し、しかもその項目を
//! 実際に動かすことを確かめる (名前を挙げただけの行は通らない)。
//!
//! - `kani` 証明の名前: crates/kome/src/proofs.rs・crates/kome-host-std/src/proofs.rs・crates/kome-trace/src/proofs.rs の `#[kani::proof]` の関数。その本体か、本体が呼ぶ同じファイルの
//!   自由な関数 (辿れる限り) が項目を呼ぶ。
//! - `tla` モデルの名前: crates/kome/src/conform.rs の `impl Driven for ..` のうち `NAME` がそのモデルのもの。
//!   tla/expect.tsv にモデルがあり、`conform::<..>()` を呼ぶ試験があり (TLC の状態グラフと実装の遷移の全体を
//!   突き合わせる)、その impl か、impl が呼ぶ自由な関数が項目を呼ぶ。
//! - `lean` 試験の名前: crates/kome-testkit/tests/lean.rs の試験 (Lean のモデルを実行した結果と実装を突き合わせる)。
//! - `loom` / `shuttle` 試験の名前: crates/kome-host-std/tests/ の loom.rs / shuttle.rs の試験。本体か、
//!   tests/support/mod.rs と同じファイルの自由な関数を辿った先が項目を呼ぶ。
//! - `verus` 関数の名前: 項目そのものが `verus_spec` を持ち、docs/verus.tsv にある。
//! - `flux` `spec`: 項目そのものが篩型の仕様 (`flux::spec` / `flux::sig`) を持つ。
//!
//! メソッド (`self` を取る関数) は `.名前(` か `型::名前(` の呼び出しで、型の名前が証拠のファイルに現れること。
//! `self` を取らない関数は `型::名前(` の呼び出し。自由な関数は `名前(` か `..::名前(`。マクロの引数の中も見る。
//!
//! 道具が `none` の行は、まだどの検証も覆っていない項目である。その数は [`FORMAL_UNCOVERED`] と一致しなければ
//! ならず、増やせない (ratchet)。覆った項目の数は [`FORMAL_FLOOR`] と一致しなければならず、減らせない。
//! none の行の項目を動かす証拠が既にあれば、その証拠の行に替えなければならない。
//!
//! 証拠の単位からは、同じファイルの自由な関数と、単位が名前を書いた型のメソッド (`.名前(`・`型::名前(`・
//! `Self::名前(` で呼ぶもの) を辿る。

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;

use crate::{Repo, Report, contract};

/// 台帳。
pub(crate) const FORMAL_TSV: &str = "docs/formal.tsv";
/// 覆った項目の数。減らさない。覆う項目を増やしたら、ここを上げる。
pub(crate) const FORMAL_FLOOR: usize = 326;
/// どの検証も覆っていない項目の数。増やさない。覆ったら、ここを下げる。
pub(crate) const FORMAL_UNCOVERED: usize = 0;

const PROOFS_RS: &str = "crates/kome/src/proofs.rs";
const CONFORM_RS: &str = "crates/kome/src/conform.rs";
const LEAN_RS: &str = "crates/kome-testkit/tests/lean.rs";
const LOOM_RS: &str = "crates/kome-host-std/tests/loom.rs";
const SHUTTLE_RS: &str = "crates/kome-host-std/tests/shuttle.rs";
const SUPPORT_RS: &str = "crates/kome-host-std/tests/support/mod.rs";
const EXPECT_TSV: &str = "tla/expect.tsv";
const VERUS_TSV: &str = "docs/verus.tsv";

/// 呼び出しの集まり。
#[derive(Debug, Default)]
struct Calls {
    /// `.名前(`。
    methods: BTreeSet<String>,
    /// `型::名前(` (型、名前)。
    paths: BTreeSet<(String, String)>,
    /// 前に何も付かない `名前(`。
    free: BTreeSet<String>,
    /// 型として書かれた名前 (`x: 型`、`-> 型`)。
    typed: BTreeSet<String>,
}

impl Calls {
    fn merge(&mut self, other: Calls) {
        self.methods.extend(other.methods);
        self.paths.extend(other.paths);
        self.free.extend(other.free);
        self.typed.extend(other.typed);
    }
}

/// トークン列の中の呼び出しを集める (マクロの引数の中も)。
fn calls_in(tokens: TokenStream, out: &mut Calls) {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    for (at, tree) in trees.iter().enumerate() {
        if let TokenTree::Group(group) = tree {
            calls_in(group.stream(), out);
            continue;
        }
        let TokenTree::Ident(ident) = tree else { continue };
        let before = |back: usize| match at.checked_sub(back).and_then(|place| trees.get(place)) {
            Some(TokenTree::Punct(punct)) => Some((punct.as_char(), punct.spacing())),
            _ => None,
        };
        // `x: 型`・`x: &型`・`x: &mut 型` (`::` の後ろではない)、`-> 型` (`&` も)、`名前<型` (型の引数)。
        let mut back = 1usize;
        loop {
            let skip = match at.checked_sub(back).and_then(|place| trees.get(place)) {
                Some(TokenTree::Punct(punct)) => punct.as_char() == '&',
                Some(TokenTree::Ident(word)) => word == "mut",
                _ => false,
            };
            if !skip {
                break;
            }
            back = back.saturating_add(1);
        }
        let ascribed = matches!(before(back), Some((':', proc_macro2::Spacing::Alone))) && !matches!(before(back.saturating_add(1)), Some((':', proc_macro2::Spacing::Joint)));
        let returned = matches!(before(back), Some(('>', _))) && matches!(before(back.saturating_add(1)), Some(('-', proc_macro2::Spacing::Joint)));
        let argument = matches!(before(1), Some(('<', _))) && matches!(at.checked_sub(2).and_then(|place| trees.get(place)), Some(TokenTree::Ident(_)));
        if ascribed || returned || argument {
            out.typed.insert(ident.to_string());
        }
        let called = matches!(trees.get(at.saturating_add(1)), Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Parenthesis);
        if !called {
            continue;
        }
        let name = ident.to_string();
        let punct = |back: usize| match at.checked_sub(back).and_then(|place| trees.get(place)) {
            Some(TokenTree::Punct(punct)) => Some(punct.as_char()),
            _ => None,
        };
        if punct(1) == Some('.') {
            out.methods.insert(name);
        } else if punct(1) == Some(':') && punct(2) == Some(':') {
            match at.checked_sub(3).and_then(|place| trees.get(place)) {
                Some(TokenTree::Ident(owner)) => {
                    out.paths.insert((owner.to_string(), name));
                }
                _ => {
                    out.free.insert(name);
                }
            }
        } else if name != "fn" {
            out.free.insert(name);
        }
    }
}

/// 証拠のファイルの中の、一つの単位 (証明・試験・impl) と、辿ってよい自由な関数。
#[derive(Default)]
struct Source {
    /// 単位の名前と、そのトークン列。
    units: BTreeMap<String, TokenStream>,
    /// 自由な関数 (モジュールの中も) の名前と本体。
    helpers: BTreeMap<String, TokenStream>,
    /// 証拠のファイルが定める型の名前と、そのメソッドの名前と本体。
    methods: BTreeMap<String, BTreeMap<String, TokenStream>>,
    /// ファイルの識別子 (型の名前が現れるかを見る)。
    idents: BTreeSet<String>,
}

impl Source {
    /// 単位 `unit` が、辿れる自由な関数と、使う型のメソッドを含めて呼ぶもの。型のメソッドは、辿った中にその型の
    /// 名前が現れ、`.名前(`・`型::名前(`・`Self::名前(` で呼ばれるものだけを辿る。
    fn reach(&self, unit: &str) -> Option<Calls> {
        let start = self.units.get(unit)?;
        let mut calls = Calls::default();
        let mut mentioned = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut todo = vec![start.clone()];
        loop {
            while let Some(tokens) = todo.pop() {
                idents_of(tokens.clone(), &mut mentioned);
                let mut found = Calls::default();
                calls_in(tokens, &mut found);
                let next: Vec<String> = found
                    .free
                    .iter()
                    .chain(found.paths.iter().filter(|(owner, _)| owner == "Self" || owner == "support" || owner == "super").map(|(_, name)| name))
                    .filter(|name| self.helpers.contains_key(*name))
                    .cloned()
                    .collect();
                calls.merge(found);
                for name in next {
                    if let Some(body) = self.helpers.get(&name).filter(|_| seen.insert(name.clone())) {
                        todo.push(body.clone());
                    }
                }
            }
            for (ty, methods) in self.methods.iter().filter(|(ty, _)| mentioned.contains(*ty)) {
                for (name, body) in methods {
                    let called = calls.methods.contains(name) || calls.paths.contains(&(ty.clone(), name.clone())) || calls.paths.contains(&("Self".to_owned(), name.clone()));
                    if called && seen.insert(format!("{ty}::{name}")) {
                        todo.push(body.clone());
                    }
                }
            }
            if todo.is_empty() {
                return Some(calls);
            }
        }
    }
}

fn idents_of(tokens: TokenStream, out: &mut BTreeSet<String>) {
    for tree in tokens {
        match tree {
            TokenTree::Ident(ident) => {
                out.insert(ident.to_string());
            }
            TokenTree::Group(group) => idents_of(group.stream(), out),
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
    }
}

fn has_attr(attrs: &[syn::Attribute], path: &[&str]) -> bool {
    attrs.iter().any(|attr| attr.path().segments.iter().map(|segment| segment.ident.to_string()).eq(path.iter().map(|part| (*part).to_owned())))
}

/// 自由な関数を、モジュールの中まで集める。`unit` に当たる関数は単位にもする。
fn collect_fns(items: &[syn::Item], unit: &dyn Fn(&syn::ItemFn) -> bool, source: &mut Source) {
    for item in items {
        if let syn::Item::Fn(func) = item {
            let name = func.sig.ident.to_string();
            if unit(func) {
                source.units.insert(name.clone(), func.to_token_stream());
            }
            source.helpers.insert(name, func.to_token_stream());
        } else if let syn::Item::Impl(block) = item
            && let syn::Type::Path(path) = &*block.self_ty
            && let Some(last) = path.path.segments.last()
        {
            // 証拠のファイルが定める型のメソッド (`World::apply` など)。型を使い、そのメソッドを呼ぶ単位から辿る。
            for inner in &block.items {
                if let syn::ImplItem::Fn(method) = inner {
                    source.methods.entry(last.ident.to_string()).or_default().insert(method.sig.ident.to_string(), method.to_token_stream());
                }
            }
        } else if let syn::Item::Mod(syn::ItemMod { content: Some((_, inner)), .. }) = item {
            collect_fns(inner, unit, source);
        }
    }
}

fn parse(repo: &Repo, path: &str, report: &mut Report) -> Option<syn::File> {
    match syn::parse_file(repo.text(path)) {
        Ok(file) => Some(file),
        Err(error) => {
            report.add(path, 1, format!("構文を読めない: {error}"));
            None
        }
    }
}

/// 証明・試験の関数を単位とする証拠のファイル (`paths`)。`helpers` の自由な関数も辿る。
fn fn_source(repo: &Repo, paths: &[&str], mark: &[&str], helpers: &[&str], report: &mut Report) -> Source {
    let mut source = Source::default();
    for (at, file) in paths.iter().chain(helpers).copied().enumerate() {
        let Some(parsed) = parse(repo, file, report) else { continue };
        let unit = |func: &syn::ItemFn| at < paths.len() && has_attr(&func.attrs, mark);
        collect_fns(&parsed.items, &unit, &mut source);
        idents_of(parsed.to_token_stream(), &mut source.idents);
    }
    source
}

/// TLA+ の突き合わせ。単位は `impl Driven for X` で、名前はその `NAME`。突き合わせの試験 (`conform::<X>()`) と
/// tla/expect.tsv の行があるモデルだけを単位にする。
fn tla_source(repo: &Repo, report: &mut Report) -> Source {
    let mut source = Source::default();
    let Some(parsed) = parse(repo, CONFORM_RS, report) else { return source };
    collect_fns(&parsed.items, &|_| false, &mut source);
    idents_of(parsed.to_token_stream(), &mut source.idents);
    // `conform::<X>()` を呼ぶ試験の X。
    let mut conformed = BTreeSet::new();
    for item in &parsed.items {
        if let syn::Item::Fn(func) = item
            && has_attr(&func.attrs, &["test"])
        {
            let body = func.block.to_token_stream().to_string().replace(' ', "");
            for rest in body.split("conform::<").skip(1) {
                if let Some((ty, _)) = rest.split_once(">()") {
                    conformed.insert(ty.to_owned());
                }
            }
        }
    }
    let expected: BTreeSet<&str> = repo.text(EXPECT_TSV).lines().filter(|line| !line.starts_with('#')).filter_map(|line| line.split('\t').next()).map(|cfg| cfg.trim_end_matches(".cfg")).collect();
    // 突き合わせの型の、trait でない impl (`Timers::run_with` など)。Driven の impl と同じ単位に入れる。
    let mut inherent: BTreeMap<String, TokenStream> = BTreeMap::new();
    for item in &parsed.items {
        if let syn::Item::Impl(block) = item
            && block.trait_.is_none()
        {
            inherent.entry(block.self_ty.to_token_stream().to_string()).or_default().extend(block.to_token_stream());
        }
    }
    for item in &parsed.items {
        let syn::Item::Impl(block) = item else { continue };
        let is_driven = block.trait_.as_ref().is_some_and(|(_, path, _)| path.segments.last().is_some_and(|last| last.ident == "Driven"));
        if !is_driven {
            continue;
        }
        let ty = block.self_ty.to_token_stream().to_string();
        let model = block.items.iter().find_map(|inner| match inner {
            syn::ImplItem::Const(constant) if constant.ident == "NAME" => {
                if let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(text), .. }) = &constant.expr { Some(text.value()) } else { None }
            }
            syn::ImplItem::Const(_) | syn::ImplItem::Fn(_) | syn::ImplItem::Type(_) | syn::ImplItem::Macro(_) | syn::ImplItem::Verbatim(_) | _ => None,
        });
        let Some(model) = model else { continue };
        let tested = conformed.contains(&ty);
        if tested && expected.contains(model.as_str()) && repo.has(&format!("tla/{model}.tla")) {
            let mut tokens = block.to_token_stream();
            tokens.extend(inherent.get(&ty).cloned());
            source.units.insert(model, tokens);
        }
    }
    source
}

/// 覆う対象の一つ。
struct Item {
    /// 台帳での名前。
    key: String,
    /// 呼び出しとして探す名前。
    name: String,
    /// 型の名前 (メソッドと関連関数)。
    owner: Option<String>,
    /// `self` を取るか。
    method: bool,
    /// 篩型の仕様を持つか。
    flux: bool,
    /// Verus の仕様を持つか。
    verus: bool,
    /// 同じ名前のメソッドを持つ型が、範囲の中に他にもあるか。
    ambiguous: bool,
}

impl Item {
    fn called_by(&self, calls: &Calls, source: &Source) -> bool {
        match (&self.owner, self.method) {
            // 同じ名前のメソッドが他の型にもあれば、`.名前(` だけでは どの型のものか分からない。証拠の中で
            // その型を型として書く (`let x: 型 = ..`) か、`型::名前(` で呼ぶ。
            (Some(owner), true) if self.ambiguous => (calls.methods.contains(&self.name) && calls.typed.contains(owner)) || calls.paths.contains(&(owner.clone(), self.name.clone())),
            (Some(owner), true) => (calls.methods.contains(&self.name) && source.idents.contains(owner)) || calls.paths.contains(&(owner.clone(), self.name.clone())),
            (Some(owner), false) => calls.paths.contains(&(owner.clone(), self.name.clone())),
            (None, _) => calls.free.contains(&self.name) || calls.paths.iter().any(|(_, name)| *name == self.name),
        }
    }
}

/// 台帳の一行。
struct Row<'a> {
    line: usize,
    item: &'a str,
    tool: &'a str,
    evidence: &'a str,
}

fn rows<'a>(repo: &'a Repo, report: &mut Report) -> Vec<Row<'a>> {
    let mut out = Vec::new();
    for (at, line) in repo.text(FORMAL_TSV).lines().enumerate() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let columns: Vec<&str> = line.split('\t').collect();
        match columns.as_slice() {
            [item, tool, evidence] => out.push(Row { line: at.saturating_add(1), item, tool, evidence }),
            _ => report.add(FORMAL_TSV, at.saturating_add(1), "行は「項目、道具、証拠」の三つの欄"),
        }
    }
    out
}

/// 規則 formal-cover の本体。
pub(crate) fn formal_cover(repo: &Repo, report: &mut Report) {
    if !repo.has(FORMAL_TSV) {
        report.add(FORMAL_TSV, 1, "形式検証の台帳が無い");
    }
    let files = crate::rules::contract_files(repo);
    let funcs = contract::Funcs::read(files.iter().copied(), report);
    let verus_listed: BTreeSet<&str> = repo.text(VERUS_TSV).lines().filter(|line| !line.starts_with('#')).filter_map(|line| line.split('\t').next()).filter_map(|path| path.rsplit("::").next()).collect();
    // 関数の項目と、ファイルごとの全ての関数 (モジュールの行を確かめる)。
    let mut owners_of: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for func in &funcs.funcs {
        if let contract::Owner::Inherent(owner) = &func.owner
            && func.receiver != contract::Receiver::None
        {
            owners_of.entry(func.name.as_str()).or_default().insert(owner.as_str());
        }
    }
    let mut items: BTreeMap<String, Item> = BTreeMap::new();
    let mut by_file: BTreeMap<String, Vec<Item>> = BTreeMap::new();
    for func in &funcs.funcs {
        let owner = match &func.owner {
            contract::Owner::Free => None,
            contract::Owner::Inherent(owner) => Some(owner.clone()),
            contract::Owner::TraitDecl(_) | contract::Owner::TraitImpl(..) => continue,
        };
        let shown = owner.as_ref().map_or_else(|| func.name.clone(), |owner| format!("{owner}::{}", func.name));
        let key = format!("{}#{shown}", func.path);
        // 関数の上の属性と説明 (空行か、前の項目の終わりまで) に verus_spec があるか。
        let above: Vec<&str> = repo.text(&func.path).lines().take(func.line.saturating_sub(1)).collect();
        let attached = above.iter().rev().take_while(|line| !line.is_empty() && **line != "}").any(|line| line.contains("verus_spec("));
        let verus = attached && verus_listed.contains(func.name.as_str());
        let ambiguous = owners_of.get(func.name.as_str()).is_some_and(|owners| owners.len() > 1);
        let item = Item { key: key.clone(), name: func.name.clone(), owner, method: func.receiver != contract::Receiver::None, flux: func.flux.is_some(), verus, ambiguous };
        if func.public {
            by_file.entry(func.path.clone()).or_default().push(Item { key: key.clone(), name: item.name.clone(), owner: item.owner.clone(), method: item.method, flux: item.flux, verus: item.verus, ambiguous: item.ambiguous });
            items.insert(key, item);
        } else {
            by_file.entry(func.path.clone()).or_default().push(item);
        }
    }
    let sources: BTreeMap<&str, Source> = [
        ("kani", fn_source(repo, &[PROOFS_RS, crate::rules::OTHER_PROOFS[0].0, crate::rules::OTHER_PROOFS[1].0], &["kani", "proof"], &[], report)),
        ("tla", tla_source(repo, report)),
        ("lean", fn_source(repo, &[LEAN_RS], &["test"], &[], report)),
        ("loom", fn_source(repo, &[LOOM_RS], &["test"], &[SUPPORT_RS], report)),
        ("shuttle", fn_source(repo, &[SHUTTLE_RS], &["test"], &[SUPPORT_RS], report)),
    ]
    .into_iter()
    .collect();
    let proves = |item: &Item, tool: &str, evidence: &str| -> Result<(), String> {
        match tool {
            "flux" if evidence == "spec" && item.flux => Ok(()),
            "flux" => Err("項目が篩型の仕様 (flux::spec) を持たない (証拠は `spec`)".to_owned()),
            "verus" if item.verus && evidence == item.name => Ok(()),
            "verus" => Err("項目が verus_spec を持たないか、docs/verus.tsv に無いか、証拠が項目の名前でない".to_owned()),
            _ => {
                let Some(source) = sources.get(tool) else { return Err(format!("知らない道具 `{tool}` (kani・tla・lean・loom・shuttle・verus・flux・none)")) };
                let Some(calls) = source.reach(evidence) else { return Err(format!("{tool} の証拠 `{evidence}` が無い (TLA+ なら突き合わせの試験と tla/expect.tsv の行も要る)")) };
                if item.called_by(&calls, source) { Ok(()) } else { Err(format!("{tool} の証拠 `{evidence}` は `{}` を呼ばない", item.key)) }
            }
        }
    };
    let mut covered: BTreeSet<String> = BTreeSet::new();
    let mut uncovered: BTreeSet<String> = BTreeSet::new();
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();
    for row in rows(repo, report) {
        if !seen.insert((row.item.to_owned(), row.tool.to_owned(), row.evidence.to_owned())) {
            report.add(FORMAL_TSV, row.line, format!("同じ行が二つある: {}", row.item));
        }
        let module = by_file.get(row.item);
        let item = items.get(row.item);
        if module.is_none() && item.is_none() {
            report.add(FORMAL_TSV, row.line, format!("`{}` は覆う対象 (公開された関数か、関数を持つモジュール) に無い", row.item));
            continue;
        }
        if row.tool == "none" {
            uncovered.insert(row.item.to_owned());
            continue;
        }
        let result = match (item, module) {
            (Some(item), _) => proves(item, row.tool, row.evidence),
            (None, Some(fns)) => {
                if fns.iter().any(|inner| proves(inner, row.tool, row.evidence).is_ok()) {
                    Ok(())
                } else {
                    Err(format!("{} の証拠 `{}` は、このモジュールのどの関数も動かさない", row.tool, row.evidence))
                }
            }
            (None, None) => Err(String::new()),
        };
        match result {
            Ok(()) => {
                covered.insert(row.item.to_owned());
            }
            Err(why) => report.add(FORMAL_TSV, row.line, why),
        }
    }
    // 関数を持つモジュールは、その公開された関数のどれかを覆えば覆われる。そうでなければモジュールの行が要る。
    let through_items: Vec<String> = by_file.keys().filter(|file| covered.iter().any(|key| key.strip_prefix(file.as_str()).is_some_and(|rest| rest.starts_with('#')))).cloned().collect();
    covered.extend(through_items);
    for both in covered.intersection(&uncovered) {
        report.add_at(repo, FORMAL_TSV, both, format!("`{both}` は覆われているのに none の行が残っている。none の行を消して FORMAL_UNCOVERED を下げる"));
    }
    // 項目そのもの (モジュールなら、その中の関数のどれか) を既に動かしている証拠 (三つまで)。
    let evidence_for = |key: &str| -> Vec<String> {
        let candidates: Vec<&Item> = items.get(key).map_or_else(|| by_file.get(key).map(|fns| fns.iter().collect()).unwrap_or_default(), |item| vec![item]);
        let own = candidates.iter().flat_map(|item| [(item.verus, format!("verus\t{}", item.name)), (item.flux, "flux\tspec".to_owned())]).filter(|(has, _)| *has).map(|(_, row)| row);
        let called = sources.iter().flat_map(|(tool, source)| {
            source.units.keys().filter(|unit| source.reach(unit).is_some_and(|calls| candidates.iter().any(|item| item.called_by(&calls, source)))).map(move |unit| format!("{tool}\t{unit}"))
        });
        own.chain(called).take(3).collect()
    };
    for key in items.keys().chain(by_file.keys()) {
        if !covered.contains(key) && !uncovered.contains(key) {
            let (path, _) = key.split_once('#').unwrap_or((key.as_str(), ""));
            let found = evidence_for(key);
            let hint = if found.is_empty() { String::new() } else { format!(" (この項目を呼ぶ証拠: {})", found.join(" / ")) };
            report.add(path, 1, format!("`{key}` をどの形式検証も覆っていない。docs/formal.tsv に「{key}\\t道具\\t証拠」の行を足す{hint}"));
        }
    }
    // none の行は、どの証拠もその項目を動かさないものだけ。動かす証拠があれば、その行に替える。
    for key in uncovered.difference(&covered) {
        let found = evidence_for(key);
        if !found.is_empty() {
            report.add_at(repo, FORMAL_TSV, key, format!("`{key}` は none だが、この項目を呼ぶ証拠がある: {}。none の行をその証拠の行に替えて FORMAL_UNCOVERED を下げる", found.join(" / ")));
        }
    }
    if covered.len() != FORMAL_FLOOR {
        report.add(FORMAL_TSV, 1, format!("覆った項目は {} 個 (FORMAL_FLOOR は {FORMAL_FLOOR})。減らさない。増やしたら FORMAL_FLOOR を上げる", covered.len()));
    }
    let open = uncovered.difference(&covered).count();
    if open != FORMAL_UNCOVERED {
        report.add(FORMAL_TSV, 1, format!("覆っていない項目は {open} 個 (FORMAL_UNCOVERED は {FORMAL_UNCOVERED})。増やさない。覆ったら FORMAL_UNCOVERED を下げる"));
    }
}
