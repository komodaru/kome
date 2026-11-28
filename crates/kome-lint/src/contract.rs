//! 関数の契約 (`# 契約` の節) を読み、本体と食い違わないことを確かめる。
//!
//! 契約は関数の文書の `# 契約` の見出しの下に、一行に一つの条項として書く:
//!
//! ```text
//! /// # 契約
//! /// - 前: 呼ぶ側が守ること。守らなかったときの結果は約束しない (無ければ「なし」)
//! /// - 拒む: 受け付けずに返す条件と、そのとき返すもの (Result / Option を返す関数)
//! /// - 後: 成功したときに成り立つこと
//! /// - 変える: 変えてよい状態 (`self`、`self.欄`、引数の名前、`引数.欄`。無ければ「なし」)
//! /// - 失敗: 失敗したときの保証 (「何も変えない」か「変えうる 名前, 名前 — 理由」)
//! /// - 順序: 操作の順序や、後で成り立つことの約束 (無ければ「なし」)
//! /// - 不変: 守る不変条件の台帳の識別子 (無ければ「なし」)
//! ```
//!
//! 条項には、それを確かめているものを `@種類(名前)` の形で添える。種類は `test` (試験の関数)、
//! `kani` (証明)、`verus` (Verus の一覧の関数)、`lean` (定理)、`tla` (`モジュール:性質`)、
//! `inv` (台帳の識別子)、`flux` (この関数の篩型の仕様)、`frame` (操作ごとの変える範囲の検査)、
//! `type` (型が守る。「前」だけ)、`caller` (確かめずに呼ぶ側に任せる。「前」だけ)。名前は実在を確かめる。
//!
//! 本体と照らすもの:
//!
//! - 変える: 本体が書き込みうる場所 (代入、`&mut` の借用、`&mut self` のメソッドの呼び出し、
//!   呼んだ関数の「変える」) が全て挙がっていて、挙げた場所は全て書き込みうる。
//! - 失敗: 「何も変えない」なら、どの経路でも、失敗で抜ける位置 (`?`、`return Err`、末尾の
//!   失敗) より前に書き込みが無い。呼んだ関数が「何も変えない」なら、その失敗は書き込みの前に数える。
//!   書き込んだ後で戻す作りなら、戻すことを確かめる試験を `@test(..)` で添える。内部の不変条件の
//!   違反 (`Error::Broken`) だけで抜ける位置は数えない (`Broken` は kome の誤りを表し、状態の保証は無い)。
//! - 拒む: 失敗で抜ける位置が無い関数は「なし」、ある関数は「なし」にしない。

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{TokenStream, TokenTree};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

use crate::scan::{Holds, holds_outside_tests};
use crate::{Repo, Report};

/// 条項の種類。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    /// 前: 呼ぶ側の責任。
    Pre,
    /// 拒む: 受け付けない条件。
    Refuse,
    /// 後: 成功したときに成り立つこと。
    Post,
    /// 変える: 変えてよい状態。
    Frame,
    /// 失敗: 失敗したときの保証。
    Fail,
    /// 順序: 時間についての約束。
    Order,
    /// 不変: 守る不変条件。
    Inv,
}

impl Key {
    const ALL: [Key; 7] = [Key::Pre, Key::Refuse, Key::Post, Key::Frame, Key::Fail, Key::Order, Key::Inv];

    /// 文書に書く名前。
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Key::Pre => "前",
            Key::Refuse => "拒む",
            Key::Post => "後",
            Key::Frame => "変える",
            Key::Fail => "失敗",
            Key::Order => "順序",
            Key::Inv => "不変",
        }
    }

    fn from_word(word: &str) -> Option<Key> {
        Key::ALL.into_iter().find(|key| key.word() == word)
    }
}

/// 「無い」ことを表す値。
const NONE: &str = "なし";
/// 失敗しても何も変えないことを表す値。
const UNCHANGED: &str = "何も変えない";
/// 失敗したときに変えうるものを挙げる書き出し。
const MAY_CHANGE: &str = "変えうる ";
/// 契約の見出し。
const HEADING: &str = "# 契約";

/// 一つの条項。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clause {
    /// 種類。
    pub key: Key,
    /// 本文 (証拠の印を含む)。
    pub text: String,
    /// 書いてある行。
    pub line: usize,
}

impl Clause {
    /// 証拠の印 (`@種類(名前)` か `@種類`)。
    #[must_use]
    pub fn evidence(&self) -> Vec<(String, String)> {
        evidence_in(&self.text)
    }

    /// 証拠の印を除いた本文。
    #[must_use]
    pub fn plain(&self) -> String {
        let mut out = String::new();
        let mut from = 0usize;
        for mark in marks(&self.text) {
            out.push_str(self.text.get(from..mark.start).unwrap_or(""));
            from = mark.end;
        }
        out.push_str(self.text.get(from..).unwrap_or(""));
        out.trim().to_owned()
    }

    fn is_none(&self) -> bool {
        self.plain() == NONE
    }
}

/// 文の中の一つの証拠の印 (`@種類(名前)` か `@種類`)。
struct Mark {
    start: usize,
    end: usize,
    kind: String,
    arg: String,
}

/// 文の中の証拠の印を、現れた順に返す。
fn marks(text: &str) -> Vec<Mark> {
    let mut found = Vec::new();
    let mut at = 0usize;
    while let Some(offset) = text.get(at..).and_then(|rest| rest.find('@')) {
        let start = at.saturating_add(offset);
        let after = text.get(start.saturating_add(1)..).unwrap_or("");
        let kind_len = after.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(after.len());
        let tail = after.get(kind_len..).unwrap_or("");
        let (arg, arg_len) = match tail.strip_prefix('(').and_then(|inner| inner.find(')').map(|close| (inner.get(..close).unwrap_or(""), close.saturating_add(2)))) {
            Some((arg, len)) => (arg.to_owned(), len),
            None => (String::new(), 0),
        };
        let end = start.saturating_add(1).saturating_add(kind_len).saturating_add(arg_len);
        if kind_len > 0 {
            found.push(Mark { start, end, kind: after.get(..kind_len).unwrap_or("").to_owned(), arg });
        }
        at = end.max(start.saturating_add(1));
    }
    found
}

/// 文の中の証拠の印 (種類と名前)。
fn evidence_in(text: &str) -> Vec<(String, String)> {
    marks(text).into_iter().map(|mark| (mark.kind, mark.arg)).collect()
}

/// 関数の契約。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Contract {
    /// 条項。書いた順。
    pub clauses: Vec<Clause>,
    /// 見出しの行。
    pub line: usize,
    /// 読めなかった行と理由。
    pub malformed: Vec<(usize, String)>,
}

impl Contract {
    /// `key` の条項。
    #[must_use]
    pub fn get(&self, key: Key) -> Option<&Clause> {
        self.clauses.iter().find(|clause| clause.key == key)
    }
}

/// 文書の属性から契約を読む。見出しが無ければ `None`。
#[must_use]
pub fn contract_of(attrs: &[syn::Attribute]) -> Option<Contract> {
    let mut lines: Vec<(usize, String)> = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        let syn::Meta::NameValue(pair) = &attr.meta else { continue };
        let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(text), .. }) = &pair.value else { continue };
        let line = attr.span().start().line;
        for part in text.value().split('\n') {
            lines.push((line, part.strip_prefix(' ').unwrap_or(part).to_owned()));
        }
    }
    let start = lines.iter().position(|(_, text)| text.trim_end() == HEADING)?;
    let mut contract = Contract { line: lines.get(start).map_or(0, |(line, _)| *line), ..Contract::default() };
    for (line, text) in lines.iter().skip(start.saturating_add(1)) {
        if text.starts_with('#') {
            break;
        }
        if text.trim().is_empty() {
            if contract.clauses.is_empty() {
                continue;
            }
            break;
        }
        if let Some(item) = text.strip_prefix("- ") {
            let Some((word, body)) = item.split_once(':') else {
                contract.malformed.push((*line, format!("条項に「種類: 本文」の形が無い: {item}")));
                continue;
            };
            match Key::from_word(word.trim()) {
                Some(key) if contract.get(key).is_some() => contract.malformed.push((*line, format!("「{}」が二つある", key.word()))),
                Some(key) => contract.clauses.push(Clause { key, text: body.trim().to_owned(), line: *line }),
                None => contract.malformed.push((*line, format!("知らない条項「{}」", word.trim()))),
            }
        } else if let Some(last) = contract.clauses.last_mut() {
            if text.starts_with("  ") {
                last.text.push(' ');
                last.text.push_str(text.trim());
            } else {
                contract.malformed.push((*line, format!("条項は「- 種類: 本文」で書く: {text}")));
            }
        } else {
            contract.malformed.push((*line, format!("条項は「- 種類: 本文」で書く: {text}")));
        }
    }
    Some(contract)
}

/// 書き込みうる場所: `self` か引数 (`base`) と、その一段目の欄。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    /// `self` か引数の名前。
    pub base: String,
    /// 一段目の欄。全体なら `None`。
    pub field: Option<String>,
}

impl Place {
    fn whole(base: &str) -> Place {
        Place { base: base.to_owned(), field: None }
    }

    fn parse(text: &str) -> Option<Place> {
        let text = text.trim();
        let (base, field) = match text.split_once('.') {
            Some((base, field)) => (base, Some(field)),
            None => (text, None),
        };
        let plain = |word: &str| !word.is_empty() && word.chars().all(|c| c.is_alphanumeric() || c == '_');
        if !plain(base) || field.is_some_and(|field| !plain(field)) {
            return None;
        }
        Some(Place { base: base.to_owned(), field: field.map(str::to_owned) })
    }

    fn shown(&self) -> String {
        match &self.field {
            Some(field) => format!("{}.{field}", self.base),
            None => self.base.clone(),
        }
    }

    /// `self` がこの場所を含むか (同じか、`self` が全体)。
    fn covers(&self, other: &Place) -> bool {
        self.base == other.base && (self.field.is_none() || self.field == other.field)
    }
}

/// 「変える」の本文を場所の並びとして読む。
fn frame_places(clause: &Clause) -> Result<Vec<Place>, String> {
    if clause.is_none() {
        return Ok(Vec::new());
    }
    let plain = clause.plain();
    let names = plain.split([',', '、']).map(str::trim).filter(|part| !part.is_empty());
    names.map(|name| Place::parse(name).ok_or_else(|| format!("「変える」に場所でないものがある: {name}"))).collect()
}

/// 関数の種類。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owner {
    /// 自由な関数。
    Free,
    /// `impl 型` のメソッド。
    Inherent(String),
    /// trait の宣言の中の関数。
    TraitDecl(String),
    /// `impl trait for 型` のメソッド (trait の名前、型の名前)。
    TraitImpl(String, String),
}

/// 受け取り方。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Receiver {
    /// `self` を取らない。
    None,
    /// `&self`。
    Shared,
    /// `&mut self`。
    Unique,
    /// `self` (値)。
    Value,
}

/// 一つの関数。
#[derive(Clone)]
pub struct Func {
    /// ファイル。
    pub path: String,
    /// `fn` の行。
    pub line: usize,
    /// 名前。
    pub name: String,
    /// 種類。
    pub owner: Owner,
    /// 無制限に公開されているか。
    pub public: bool,
    /// 受け取り方。
    pub receiver: Receiver,
    /// 引数 (名前と、型の最後の名前と、`&mut` か)。
    pub params: Vec<(String, String, bool)>,
    /// `Result` を返すか。
    pub result: bool,
    /// `Option` を返すか。
    pub option: bool,
    /// 書き換えられる参照 (`&mut`) を返すか。返す関数は、貸した先で呼んだ側が書き込む。
    pub lends: bool,
    /// 貸す参照の先の型の名前 (`Result<&mut Process, _>` なら `Process`)。
    pub lent_ty: Option<String>,
    /// 篩型の仕様の本文 (`flux::spec(..)` / `flux::sig(..)` の中)。
    pub flux: Option<String>,
    /// 契約。
    pub contract: Option<Contract>,
    /// 本体。
    pub body: Option<syn::Block>,
}

impl Func {
    fn type_name(&self) -> Option<&str> {
        match &self.owner {
            Owner::Free => None,
            Owner::Inherent(name) | Owner::TraitDecl(name) | Owner::TraitImpl(_, name) => Some(name),
        }
    }

    fn shown(&self) -> String {
        match self.type_name() {
            Some(owner) => format!("{owner}::{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// 型の名前 (パスの最後の要素。参照と括弧を外す)。
fn last_name(ty: &syn::Type) -> String {
    match ty {
        syn::Type::Path(path) => path.path.segments.last().map(|segment| segment.ident.to_string()).unwrap_or_default(),
        syn::Type::Reference(reference) => last_name(&reference.elem),
        syn::Type::Paren(paren) => last_name(&paren.elem),
        syn::Type::Group(group) => last_name(&group.elem),
        syn::Type::Slice(_) => "[]".to_owned(),
        syn::Type::Array(_)
        | syn::Type::BareFn(_)
        | syn::Type::ImplTrait(_)
        | syn::Type::Infer(_)
        | syn::Type::Macro(_)
        | syn::Type::Never(_)
        | syn::Type::Ptr(_)
        | syn::Type::TraitObject(_)
        | syn::Type::Tuple(_)
        | syn::Type::Verbatim(_) => String::new(),
        _ => String::new(),
    }
}

fn returns(output: &syn::ReturnType, name: &str) -> bool {
    match output {
        syn::ReturnType::Default => false,
        syn::ReturnType::Type(_, ty) => last_name(ty) == name,
    }
}

/// 戻り値の型が書き換えられる参照 (`&mut T`、`Option<&mut T>` など) を含むか。
fn lends(output: &syn::ReturnType) -> bool {
    match output {
        syn::ReturnType::Default => false,
        syn::ReturnType::Type(_, ty) => {
            let mut found = Lends(false);
            found.visit_type(ty);
            found.0
        }
    }
}

/// 戻り値の `&mut T` の `T` の名前。`Result` と `Option` の中も見る。
fn lent_ty(output: &syn::ReturnType) -> Option<String> {
    fn inner(ty: &syn::Type) -> Option<String> {
        match ty {
            syn::Type::Reference(reference) if reference.mutability.is_some() => Some(last_name(&reference.elem)),
            syn::Type::Path(path) => {
                let segment = path.path.segments.last()?;
                let wrapper = segment.ident == "Result" || segment.ident == "Option";
                let syn::PathArguments::AngleBracketed(args) = &segment.arguments else { return None };
                let first = args.args.first()?;
                match first {
                    syn::GenericArgument::Type(ty) if wrapper => inner(ty),
                    syn::GenericArgument::Lifetime(_) | syn::GenericArgument::Type(_) | syn::GenericArgument::Const(_)
                        | syn::GenericArgument::AssocType(_) | syn::GenericArgument::AssocConst(_)
                        | syn::GenericArgument::Constraint(_) | _ => None,
                }
            }
            syn::Type::Array(_) | syn::Type::BareFn(_) | syn::Type::Group(_) | syn::Type::ImplTrait(_) | syn::Type::Infer(_)
                | syn::Type::Macro(_) | syn::Type::Never(_) | syn::Type::Paren(_) | syn::Type::Ptr(_) | syn::Type::Reference(_)
                | syn::Type::Slice(_) | syn::Type::TraitObject(_) | syn::Type::Tuple(_) | syn::Type::Verbatim(_) | _ => None,
        }
    }
    match output {
        syn::ReturnType::Default => None,
        syn::ReturnType::Type(_, ty) => inner(ty),
    }
}

/// パターンが束縛する名前。
struct Names(Vec<String>);

impl<'ast> Visit<'ast> for Names {
    fn visit_pat_ident(&mut self, ident: &'ast syn::PatIdent) {
        self.0.push(ident.ident.to_string());
        syn::visit::visit_pat_ident(self, ident);
    }
}

/// 型の中の `&mut` を探す。
struct Lends(bool);

impl<'ast> Visit<'ast> for Lends {
    fn visit_type_reference(&mut self, reference: &'ast syn::TypeReference) {
        self.0 |= reference.mutability.is_some();
        syn::visit::visit_type_reference(self, reference);
    }

    /// `IterMut`、`RefMut` など、書き換えられる参照を中に持つ型。
    fn visit_path_segment(&mut self, segment: &'ast syn::PathSegment) {
        self.0 |= segment.ident.to_string().ends_with("Mut");
        syn::visit::visit_path_segment(self, segment);
    }
}

/// 受け手の要素をそのまま渡す、繰り返しの組み替え。`a.iter_mut().zip(b)` の要素は `a` の中を指す。
const ADAPTERS: [&str; 16] = [
    "zip", "enumerate", "rev", "skip", "step_by", "chain", "filter", "filter_map", "map", "take_while", "skip_while", "peekable",
    "flat_map", "flatten", "into_iter", "by_ref",
];

/// `Some`、`Ok` など、値を包むだけの呼び出しか (最後の名前が大文字で始まる)。
fn constructor(func: &syn::Expr) -> bool {
    let syn::Expr::Path(path) = func else { return false };
    path.path.segments.last().is_some_and(|segment| segment.ident.to_string().starts_with(|c: char| c.is_ascii_uppercase()))
}

/// 篩型の仕様の本文。
fn flux_of(attrs: &[syn::Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| {
        let text = attr.meta.to_token_stream_string();
        let at = text.find("flux :: spec").or_else(|| text.find("flux :: sig"))?;
        Some(text.get(at..).unwrap_or("").to_owned())
    })
}

trait TokensText {
    fn to_token_stream_string(&self) -> String;
}

impl TokensText for syn::Meta {
    fn to_token_stream_string(&self) -> String {
        quote::ToTokens::to_token_stream(self).to_string()
    }
}

fn excluded(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let path = attr.path();
        path.is_ident("test")
            || path.segments.iter().map(|segment| segment.ident.to_string()).collect::<Vec<_>>() == ["kani", "proof"]
            || (path.is_ident("cfg") && attr.parse_args::<syn::Meta>().is_ok_and(|condition| holds_outside_tests(&condition) == Holds::Never || deliberately_broken(&condition)))
    })
}

/// 検査器が誤りを検出することを確かめるために、わざと誤って書いた定義の cfg (`flux_broken` など)。
fn deliberately_broken(condition: &syn::Meta) -> bool {
    condition.path().get_ident().is_some_and(|ident| ident.to_string().ends_with("_broken"))
}

fn public(vis: &syn::Visibility) -> bool {
    matches!(vis, syn::Visibility::Public(_))
}

/// 型の欄 (欄の名前と、型の最後の名前)。
pub type Fields = BTreeMap<String, Vec<(String, String)>>;

struct Collect<'a> {
    path: &'a str,
    owner: Vec<Owner>,
    funcs: Vec<Func>,
    fields: Fields,
    traits: BTreeSet<String>,
}

impl Collect<'_> {
    fn push(&mut self, sig: &syn::Signature, attrs: &[syn::Attribute], vis: &syn::Visibility, body: Option<&syn::Block>) {
        let mut receiver = Receiver::None;
        let mut params = Vec::new();
        for input in &sig.inputs {
            match input {
                syn::FnArg::Receiver(taken) => {
                    receiver = match (&taken.reference, taken.mutability) {
                        (Some(_), Some(_)) => Receiver::Unique,
                        (Some(_), None) => Receiver::Shared,
                        (None, _) => match &*taken.ty {
                            syn::Type::Reference(reference) if reference.mutability.is_some() => Receiver::Unique,
                            syn::Type::Reference(_) => Receiver::Shared,
                            syn::Type::Array(_) | syn::Type::BareFn(_) | syn::Type::Group(_) | syn::Type::ImplTrait(_)
                                | syn::Type::Infer(_) | syn::Type::Macro(_) | syn::Type::Never(_) | syn::Type::Paren(_)
                                | syn::Type::Path(_) | syn::Type::Ptr(_) | syn::Type::Slice(_) | syn::Type::TraitObject(_)
                                | syn::Type::Tuple(_) | syn::Type::Verbatim(_) | _ => Receiver::Value,
                        },
                    };
                }
                syn::FnArg::Typed(typed) => {
                    let name = match &*typed.pat {
                        syn::Pat::Ident(ident) => ident.ident.to_string(),
                        syn::Pat::Const(_) | syn::Pat::Lit(_) | syn::Pat::Macro(_) | syn::Pat::Or(_) | syn::Pat::Paren(_)
                            | syn::Pat::Path(_) | syn::Pat::Range(_) | syn::Pat::Reference(_) | syn::Pat::Rest(_)
                            | syn::Pat::Slice(_) | syn::Pat::Struct(_) | syn::Pat::Tuple(_) | syn::Pat::TupleStruct(_)
                            | syn::Pat::Type(_) | syn::Pat::Verbatim(_) | syn::Pat::Wild(_) | _ => String::new(),
                    };
                    let unique = matches!(&*typed.ty, syn::Type::Reference(reference) if reference.mutability.is_some());
                    params.push((name, last_name(&typed.ty), unique));
                }
            }
        }
        let owner = self.owner.last().cloned().unwrap_or(Owner::Free);
        let public = match &owner {
            Owner::TraitDecl(_) | Owner::TraitImpl(..) => false,
            Owner::Free | Owner::Inherent(_) => public(vis),
        };
        self.funcs.push(Func {
            path: self.path.to_owned(),
            line: sig.ident.span().start().line,
            name: sig.ident.to_string(),
            owner,
            public,
            receiver,
            params,
            result: returns(&sig.output, "Result"),
            option: returns(&sig.output, "Option"),
            lends: lends(&sig.output),
            lent_ty: lent_ty(&sig.output),
            flux: flux_of(attrs),
            contract: contract_of(attrs),
            body: body.cloned(),
        });
    }
}

impl<'ast> Visit<'ast> for Collect<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let attrs: &[syn::Attribute] = match item {
            syn::Item::Fn(node) => &node.attrs,
            syn::Item::Impl(node) => &node.attrs,
            syn::Item::Mod(node) => &node.attrs,
            syn::Item::Trait(node) => &node.attrs,
            syn::Item::Struct(node) => &node.attrs,
            syn::Item::Const(_)
            | syn::Item::Enum(_)
            | syn::Item::ExternCrate(_)
            | syn::Item::ForeignMod(_)
            | syn::Item::Macro(_)
            | syn::Item::Static(_)
            | syn::Item::TraitAlias(_)
            | syn::Item::Type(_)
            | syn::Item::Union(_)
            | syn::Item::Use(_)
            | syn::Item::Verbatim(_) => &[],
            _ => &[],
        };
        if excluded(attrs) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        let fields = node
            .fields
            .iter()
            .filter_map(|field| Some((field.ident.as_ref()?.to_string(), last_name(&field.ty))))
            .collect();
        self.fields.insert(node.ident.to_string(), fields);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        self.push(&node.sig, &node.attrs, &node.vis, Some(&node.block));
        self.owner.push(Owner::Free);
        visit::visit_block(self, &node.block);
        self.owner.pop();
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        let ty = last_name(&node.self_ty);
        let owner = match &node.trait_ {
            Some((_, path, _)) => Owner::TraitImpl(path.segments.last().map(|segment| segment.ident.to_string()).unwrap_or_default(), ty),
            None => Owner::Inherent(ty),
        };
        self.owner.push(owner);
        for item in &node.items {
            if let syn::ImplItem::Fn(method) = item {
                if excluded(&method.attrs) {
                    continue;
                }
                self.push(&method.sig, &method.attrs, &method.vis, Some(&method.block));
                visit::visit_block(self, &method.block);
            }
        }
        self.owner.pop();
    }

    fn visit_item_trait(&mut self, node: &'ast syn::ItemTrait) {
        self.traits.insert(node.ident.to_string());
        self.owner.push(Owner::TraitDecl(node.ident.to_string()));
        for item in &node.items {
            if let syn::TraitItem::Fn(method) = item {
                if excluded(&method.attrs) {
                    continue;
                }
                self.push(&method.sig, &method.attrs, &node.vis, method.default.as_ref());
            }
        }
        self.owner.pop();
    }
}

/// 読んだ関数の全体。
#[derive(Default)]
pub struct Funcs {
    /// 関数。
    pub funcs: Vec<Func>,
    /// 構造体の欄。
    pub fields: Fields,
    /// 範囲の中で宣言した trait。
    pub traits: BTreeSet<String>,
}

impl Funcs {
    /// `files` を読む。読めないファイルは `report` に書く。
    pub fn read<'a>(files: impl Iterator<Item = (&'a str, &'a str)>, report: &mut Report) -> Funcs {
        let mut all = Funcs::default();
        for (path, text) in files {
            let file = match syn::parse_file(text) {
                Ok(file) => file,
                Err(error) => {
                    report.add(path, 1, format!("構文を読めない: {error}"));
                    continue;
                }
            };
            if file.attrs.iter().any(|attr| excluded(std::slice::from_ref(attr))) {
                continue;
            }
            let mut collect = Collect { path, owner: Vec::new(), funcs: Vec::new(), fields: Fields::new(), traits: BTreeSet::new() };
            collect.visit_file(&file);
            all.funcs.extend(collect.funcs);
            all.fields.extend(collect.fields);
            all.traits.extend(collect.traits);
        }
        all
    }

    fn method(&self, ty: &str, name: &str) -> Option<&Func> {
        self.funcs.iter().find(|func| func.type_name() == Some(ty) && func.name == name && !matches!(func.owner, Owner::TraitImpl(..)))
    }

    fn free(&self, path: &str, name: &str) -> Option<&Func> {
        let same_file = self.funcs.iter().find(|func| func.owner == Owner::Free && func.name == name && func.path == path);
        same_file.or_else(|| {
            let mut found = self.funcs.iter().filter(|func| func.owner == Owner::Free && func.name == name);
            let first = found.next()?;
            found.next().is_none().then_some(first)
        })
    }

    fn unique_methods(&self) -> BTreeSet<String> {
        self.funcs.iter().filter(|func| func.receiver == Receiver::Unique).map(|func| func.name.clone()).collect()
    }
}

/// 標準ライブラリの、受け手を変えるメソッド。
const STD_UNIQUE: [&str; 52] = [
    "push", "push_back", "push_front", "pop", "pop_back", "pop_front", "insert", "remove", "clear", "extend", "extend_from_slice",
    "truncate", "retain", "retain_mut", "sort", "sort_by", "sort_by_key", "sort_unstable", "sort_unstable_by", "sort_unstable_by_key",
    "dedup", "drain", "append", "split_off", "swap", "swap_remove", "get_mut", "iter_mut", "values_mut", "last_mut", "first_mut",
    "entry", "take", "replace", "copy_from_slice", "clone_from_slice", "fill", "reverse", "rotate_left", "rotate_right", "resize",
    "reserve", "try_reserve", "try_reserve_exact", "reserve_exact", "shrink_to_fit", "as_mut", "as_mut_slice", "chunks_mut",
    "split_at_mut", "get_or_insert_with", "make_contiguous",
];

/// 標準ライブラリの、書き換えられる参照を貸すだけで、それ自身は書き込まないメソッド。
const STD_LENDS: [&str; 10] = ["get_mut", "iter_mut", "values_mut", "last_mut", "first_mut", "as_mut", "as_mut_slice", "chunks_mut", "split_at_mut", "borrow_mut"];

/// `&self` のままで中身を変えるメソッド (内側の可変性)。
const INTERIOR: [&str; 13] = [
    "set", "replace", "take", "borrow_mut", "swap", "fetch_add", "fetch_sub", "fetch_max", "fetch_min", "fetch_or", "fetch_and", "store", "compare_exchange",
];

/// `Broken` の他の失敗を表す語 (`Lineage::missing` は `Stale` か `Foreign` を作る)。
const OTHER_FAILURES: [&str; 6] = ["Exhausted", "Refused", "Stale", "Foreign", "missing", "NotRun"];

/// 失敗を変えずに次へ渡すだけのメソッド。`a.map_err(..)?` の失敗は `a` の失敗である。
const PASS_THROUGH: [&str; 7] = ["map_err", "map", "ok_or", "ok_or_else", "inspect_err", "inspect", "or"];

/// 標準ライブラリの、失敗したときは受け手を変えないと文書が約束するメソッド。
const STD_STRONG: [&str; 3] = ["try_reserve", "try_reserve_exact", "try_insert"];

/// 本体の書き込みと、失敗の経路を調べる。
struct Flow<'a> {
    funcs: &'a Funcs,
    func: &'a Func,
    unique_methods: &'a BTreeSet<String>,
    /// 書き込みうる場所。
    writes: BTreeSet<Place>,
    /// 書き込みの後に失敗で抜ける位置。
    late_exits: Vec<usize>,
    /// 失敗で抜ける位置があったか。
    exits: bool,
    /// 別名: 局所変数の名前と、それが指す場所。
    aliases: BTreeMap<String, Place>,
    /// 閉包の中 (中の `?` は関数から抜けない)。
    closure: usize,
    /// 契約の代わりに使う、推定した「変える」(関数の位置ごと)。下調べ (`facts`) だけが使う。
    inferred: Option<&'a Inferred>,
    /// 別名の型の名前 (貸す関数の戻り値から分かったもの)。
    alias_types: BTreeMap<String, String>,
    /// いま数えている書き込みが、貸す呼び出しによるものか。
    lending_now: bool,
    /// 貸す呼び出しの他の書き込みがあったか (貸す関数は、それ自身では書き込まない)。
    plain: bool,
}

/// 推定した「変える」: (ファイル, 行) ごとの場所。
type Inferred = BTreeMap<(String, usize), Vec<Place>>;

impl<'a> Flow<'a> {
    fn new(funcs: &'a Funcs, func: &'a Func, unique_methods: &'a BTreeSet<String>) -> Flow<'a> {
        Flow { funcs, func, unique_methods, writes: BTreeSet::new(), late_exits: Vec::new(), exits: false, aliases: BTreeMap::new(), closure: 0, inferred: None, lending_now: false, plain: false, alias_types: BTreeMap::new() }
    }

    /// 呼んだ関数の「変える」。契約が無ければ `None`。
    fn frame_places_of(&self, callee: &Func) -> Option<Vec<Place>> {
        match self.inferred {
            Some(inferred) => inferred.get(&(callee.path.clone(), callee.line)).cloned(),
            None => frame_of(callee).and_then(|frame| frame_places(frame).ok()),
        }
    }

    fn tracked(&self, name: &str) -> Option<Place> {
        if name == "self" {
            return matches!(self.func.receiver, Receiver::Unique | Receiver::Shared).then(|| Place::whole("self"));
        }
        if let Some(place) = self.aliases.get(name) {
            return Some(place.clone());
        }
        self.func.params.iter().any(|(param, _, _)| param == name).then(|| Place::whole(name))
    }

    fn unique_base(&self, base: &str) -> bool {
        if base == "self" {
            return self.func.receiver == Receiver::Unique;
        }
        self.func.params.iter().any(|(param, _, unique)| param == base && *unique)
    }

    /// 場所の式の根 (`self.a.b[i]` なら `self.a`)。
    fn root(&self, expr: &syn::Expr) -> Option<Place> {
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
    fn lends(&self, method: &str) -> bool {
        STD_UNIQUE.contains(&method) || INTERIOR.contains(&method) || self.unique_methods.contains(method)
    }

    /// 書き込みを記録する。値で受け取った引数 (`&mut` でない引数) への代入は局所の変更なので数えない。
    fn write(&mut self, place: Place) {
        if place.base == "self" || self.unique_base(&place.base) {
            self.note_plain();
            self.writes.insert(place);
        }
    }

    /// 内側の可変性による書き込み (`&self` や値で受け取った共有の入れ物の中身) を記録する。
    fn write_interior(&mut self, place: Place) {
        self.note_plain();
        self.writes.insert(place);
    }

    fn note_plain(&mut self) {
        if !self.lending_now {
            self.plain = true;
        }
    }

    /// 呼び出しが書き換えられる参照を貸すだけか。貸した先への書き込みは、別名か場所の根として数える。
    fn lending_call(&self, expr: &syn::Expr) -> bool {
        let syn::Expr::MethodCall(call) = expr else { return false };
        match self.callee_of(expr) {
            Some(callee) => callee.lends,
            None => STD_LENDS.contains(&call.method.to_string().as_str()),
        }
    }

    /// 型 `ty` の値の上で `method` を呼ぶと、受け手を変えるか。分からなければ名前で決める。
    fn changes_receiver(&self, ty: Option<&str>, method: &str, shared_base: bool) -> bool {
        if shared_base {
            return INTERIOR.contains(&method);
        }
        if let Some(found) = ty.and_then(|ty| self.funcs.method(ty, method)) {
            return found.receiver == Receiver::Unique;
        }
        STD_UNIQUE.contains(&method) || self.unique_methods.contains(method)
    }

    /// 場所の型の名前 (分かる範囲で)。
    fn type_of(&self, place: &Place) -> Option<String> {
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
    fn callee_writes(&mut self, callee: &Func, receiver: Option<Place>, args: &[(String, Option<Place>)]) {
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

    fn strong(callee: &Func) -> bool {
        claims_unchanged(callee)
    }

    /// 受け手の型から見つけたメソッド。
    fn method_callee(&self, call: &syn::ExprMethodCall) -> Option<&'a Func> {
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
    fn place_type(&self, expr: &syn::Expr) -> Option<String> {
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
    fn passes_through(&self, call: &syn::ExprMethodCall) -> bool {
        PASS_THROUGH.contains(&call.method.to_string().as_str()) && self.method_callee(call).is_none()
    }

    /// 式が呼ぶ関数 (渡すだけのメソッドを外して)。
    fn callee_of(&self, expr: &syn::Expr) -> Option<&'a Func> {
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
    fn strong_call(&self, expr: &syn::Expr) -> bool {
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
    fn exit(&mut self, expr: &syn::Expr, wrote: bool) {
        if self.closure > 0 {
            return;
        }
        self.exits = true;
        if wrote && !self.broken_only(expr) {
            self.late_exits.push(expr.span().start().line);
        }
    }

    /// 式の失敗が、内部の不変条件の違反 (`Broken`) だけか。
    fn broken_only(&self, expr: &syn::Expr) -> bool {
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

    fn block(&mut self, block: &syn::Block, wrote: bool, tail: bool) -> bool {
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
    fn bind(&mut self, pat: &syn::Pat, init: &syn::Expr) {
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
    fn type_of_expr(&self, expr: &syn::Expr) -> Option<String> {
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
    fn lent_source(&self, init: &syn::Expr) -> Option<Place> {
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
    fn lent_by(&self, expr: &syn::Expr) -> Option<Place> {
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

    fn alias(&mut self, pat: &syn::Pat, source: &Place) {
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

    fn mac(&mut self, mac: &syn::Macro, wrote: bool) -> bool {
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
    fn mut_borrows(&mut self, tokens: TokenStream) -> bool {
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

    fn err_like(expr: &syn::Expr) -> Option<bool> {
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

    fn fails(&self) -> bool {
        self.func.result || (self.func.option && claims_unchanged(self.func))
    }

    /// 末尾 (関数の返す値) の式が失敗で抜けうるか。
    fn tail_exit(&mut self, expr: &syn::Expr, before: bool, after: bool) {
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

    fn expr(&mut self, expr: &syn::Expr, wrote: bool, tail: bool) -> bool {
        match expr {
            syn::Expr::Block(block) => self.block(&block.block, wrote, tail),
            syn::Expr::Unsafe(block) => self.block(&block.block, wrote, tail),
            syn::Expr::Const(block) => self.block(&block.block, wrote, tail),
            syn::Expr::If(node) => {
                let after_cond = self.expr(&node.cond, wrote, false);
                let then = self.block(&node.then_branch, after_cond, tail);
                let other = match &node.else_branch {
                    Some((_, branch)) => self.expr(branch, after_cond, tail),
                    None => after_cond,
                };
                then || other
            }
            syn::Expr::Let(node) => {
                let now = self.expr(&node.expr, wrote, false);
                self.bind(&node.pat, &node.expr);
                now
            }
            syn::Expr::Match(node) => {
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
            syn::Expr::Loop(node) => {
                let once = self.block(&node.body, wrote, false);
                self.block(&node.body, once, false)
            }
            syn::Expr::While(node) => {
                let cond = self.expr(&node.cond, wrote, false);
                let once = self.block(&node.body, cond, false);
                let again = self.expr(&node.cond, once, false);
                let twice = self.block(&node.body, again, false);
                cond || twice
            }
            syn::Expr::ForLoop(node) => {
                let start = self.expr(&node.expr, wrote, false);
                self.bind(&node.pat, &node.expr);
                let once = self.block(&node.body, start, false);
                let twice = self.block(&node.body, once, false);
                start || twice
            }
            syn::Expr::Closure(node) => {
                self.closure = self.closure.saturating_add(1);
                let inside = self.expr(&node.body, false, false);
                self.closure = self.closure.saturating_sub(1);
                wrote || inside
            }
            syn::Expr::Try(node) => {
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
            syn::Expr::Return(node) => {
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
            syn::Expr::Assign(node) => {
                let value = self.expr(&node.right, wrote, false);
                let place = self.expr(&node.left, value, false);
                if let Some(root) = self.root(&node.left) {
                    self.write(root);
                    return true;
                }
                place
            }
            syn::Expr::Binary(node) => {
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
            syn::Expr::Reference(node) => {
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

    /// 呼び出しの受け手と引数を評価する (呼び出しそのものの書き込みは数えない)。
    fn args_of(&mut self, expr: &syn::Expr, wrote: bool) -> bool {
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
    fn call_effects(&mut self, expr: &syn::Expr) -> bool {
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
    fn passed<'e>(&mut self, args: impl Iterator<Item = &'e syn::Expr>) -> bool {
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
fn converts_none(expr: &syn::Expr) -> bool {
    matches!(expr, syn::Expr::MethodCall(call) if matches!(call.method.to_string().as_str(), "ok_or" | "ok_or_else"))
}

/// 失敗しても何も変えないと契約が言うか。`Result` なら「失敗: 何も変えない」、`Option` なら
/// 「拒む」が `None` のとき何も変えないと言うこと。
fn claims_unchanged(func: &Func) -> bool {
    let Some(contract) = &func.contract else { return false };
    let fail = contract.get(Key::Fail).is_some_and(|clause| clause.plain() == UNCHANGED);
    let refuse = func.option && contract.get(Key::Refuse).is_some_and(|clause| clause.plain().contains(UNCHANGED));
    fail || refuse
}

fn frame_of(func: &Func) -> Option<&Clause> {
    func.contract.as_ref().and_then(|contract| contract.get(Key::Frame))
}

fn is_base(expr: &syn::Expr) -> bool {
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

/// 証拠の印が指すものの一覧。
#[derive(Debug, Default)]
pub struct Evidence {
    tests: BTreeSet<String>,
    proofs: BTreeSet<String>,
    verus: BTreeSet<String>,
    lean: BTreeSet<String>,
    tla: BTreeSet<String>,
    invariants: BTreeSet<String>,
}

impl Evidence {
    /// リポジトリから集める。`ledger` は不変条件の台帳、`verus` は Verus の一覧。
    #[must_use]
    pub fn gather(repo: &Repo, ledger: &str, verus: &str) -> Evidence {
        let mut found = Evidence::default();
        for (path, text) in repo.all() {
            if path.ends_with(".rs") {
                found.tests.extend(marked_fns(text, "#[test]"));
                found.proofs.extend(marked_fns(text, "#[kani::proof]"));
            } else if path.ends_with(".lean") {
                for word in ["theorem ", "lemma "] {
                    for rest in text.split(word).skip(1) {
                        if let Some(name) = rest.split_whitespace().next() {
                            found.lean.insert(name.to_owned());
                        }
                    }
                }
            } else if path.ends_with(".tla") {
                let module = path.rsplit('/').next().and_then(|name| name.strip_suffix(".tla")).unwrap_or("");
                for line in text.lines() {
                    if let Some((name, _)) = line.split_once(" ==") {
                        let name = name.split('(').next().unwrap_or("").trim();
                        if !name.is_empty() && !name.contains(' ') {
                            found.tla.insert(format!("{module}:{name}"));
                        }
                    }
                }
            }
        }
        for line in repo.text(verus).lines().filter(|line| !line.starts_with('#')) {
            if let Some(name) = line.split('\t').next().and_then(|path| path.rsplit("::").next()) {
                found.verus.insert(name.to_owned());
            }
        }
        for line in repo.text(ledger).lines() {
            if let Some(id) = line.strip_prefix("id = \"").and_then(|rest| rest.strip_suffix('"')) {
                found.invariants.insert(id.to_owned());
            }
        }
        found
    }

    /// 印が実在するものを指すか。指さなければ理由。
    fn check(&self, kind: &str, arg: &str, key: Key, func: &Func, frames: &BTreeSet<String>) -> Result<(), String> {
        let known = |set: &BTreeSet<String>, what: &str| if set.contains(arg) { Ok(()) } else { Err(format!("{what} `{arg}` が無い")) };
        match kind {
            "test" => known(&self.tests, "試験"),
            "kani" => known(&self.proofs, "Kani の証明"),
            "verus" => known(&self.verus, "Verus の一覧の関数"),
            "lean" => known(&self.lean, "Lean の定理"),
            "tla" => known(&self.tla, "TLA+ の定義"),
            "inv" => arg.split(',').map(str::trim).try_for_each(|id| if self.invariants.contains(id) { Ok(()) } else { Err(format!("台帳の不変条件 `{id}` が無い")) }),
            "flux" if func.flux.is_some() => Ok(()),
            "flux" => Err("篩型の仕様 (flux::spec) が無いのに @flux としている".to_owned()),
            "frame" if frames.contains(&func.name) && func.type_name() == Some("Kernel") => Ok(()),
            "frame" => Err("操作ごとの変える範囲の検査 (Operation::frame) に無いのに @frame としている".to_owned()),
            "type" | "caller" if key == Key::Pre => Ok(()),
            "type" => Err("@type は「前」(型が守る呼ぶ側の責任) にだけ使う".to_owned()),
            "caller" => Err("@caller は「前」(kome が確かめない、呼ぶ側の責任) にだけ使う".to_owned()),
            other => Err(format!("知らない証拠の種類 @{other}")),
        }
    }
}

/// 属性 `mark` (`#[test]` など) の付いた関数の名前。試験の中の補助の関数は試験ではない。
fn marked_fns(text: &str, mark: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut marked = false;
    for line in text.lines().map(str::trim) {
        if line == mark {
            marked = true;
            continue;
        }
        if line.is_empty() || line.starts_with("#[") || line.starts_with("///") || line.starts_with("//") {
            continue;
        }
        if marked {
            let rest = line.split_once("fn ").map(|(_, rest)| rest).unwrap_or("");
            let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            if !name.is_empty() {
                names.push(name);
            }
        }
        marked = false;
    }
    names
}

/// どの条項を求めるかの設定。
#[derive(Debug, Clone, Copy)]
pub struct Demands<'a> {
    /// 「不変」を求める型 (`&mut self` で書き込むメソッド)。
    pub invariant_owners: &'a [&'a str],
    /// 公開のメソッドに「順序」を求める型。
    pub ordered_owners: &'a [&'a str],
}

/// 確かめ方の設定。
#[derive(Debug, Clone, Copy)]
pub struct Setting<'a> {
    /// 不変条件の台帳。
    pub ledger: &'a str,
    /// Verus が扱う関数の一覧。
    pub verus: &'a str,
    /// まだ契約を書き終えていないファイルの一覧。
    pub pending: &'a str,
    /// どの条項を求めるか。
    pub demands: Demands<'a>,
    /// 操作ごとの変える範囲の検査が見る `Kernel` のメソッド。
    pub frames: &'a BTreeSet<String>,
}

/// 関数の契約を一つ確かめる。
fn check_func(funcs: &Funcs, func: &Func, evidence: &Evidence, setting: &Setting<'_>, unique: &BTreeSet<String>, report: &mut Report) {
    let (demands, frames) = (setting.demands, setting.frames);
    if let Owner::TraitImpl(name, _) = &func.owner {
        // 範囲の外の trait (標準ライブラリなど) の実装の契約は、その trait の文書が持つ。
        if !funcs.traits.contains(name) {
            return;
        }
        // 範囲の中の trait の実装は、宣言の契約に従う。
        return;
    }
    let Some(contract) = &func.contract else {
        report.add(&func.path, func.line, format!("{} に契約 (`{HEADING}` の節) が無い", func.shown()));
        return;
    };
    for (line, why) in &contract.malformed {
        report.add(&func.path, *line, format!("{}: 契約の書き方の誤り: {why}", func.shown()));
    }
    let need = |key: Key, report: &mut Report| -> Option<Clause> {
        let clause = contract.get(key).cloned();
        if clause.is_none() {
            report.add(&func.path, contract.line, format!("{}: 契約に「{}」が無い", func.shown(), key.word()));
        }
        clause
    };
    let pre = need(Key::Pre, report);
    let post = need(Key::Post, report);
    let refuse = if func.result || func.option { need(Key::Refuse, report) } else { contract.get(Key::Refuse).cloned() };
    // 本体の書き込みと、失敗の経路。
    let mut flow = Flow::new(funcs, func, unique);
    if let Some(body) = &func.body {
        let _ = flow.block(body, false, true);
    }
    let writes = flow.writes.clone();
    if func.lends && flow.plain {
        report.add(&func.path, func.line, format!("{}: 書き換えられる参照を返す関数が、それ自身でも書き込む。貸すだけの関数と、書き込む関数に分ける", func.shown()));
    }
    let has_unique = func.receiver == Receiver::Unique || func.params.iter().any(|(_, _, unique)| *unique);
    let frame = if has_unique || !writes.is_empty() { need(Key::Frame, report) } else { contract.get(Key::Frame).cloned() };
    if let Some(frame) = &frame {
        match frame_places(frame) {
            Err(why) => report.add(&func.path, frame.line, format!("{}: {why}", func.shown())),
            Ok(places) => {
                check_places(func, funcs, &places, frame.line, report);
                for write in &writes {
                    if !places.iter().any(|place| place.covers(write)) {
                        report.add(&func.path, frame.line, format!("{}: 本体が {} を変えうるのに「変える」に無い", func.shown(), write.shown()));
                    }
                }
                if func.body.is_some() {
                    for place in &places {
                        if !writes.iter().any(|write| place.covers(write) || write.covers(place)) {
                            report.add(&func.path, frame.line, format!("{}: 「変える」の {} を本体は変えない (契約が古い)", func.shown(), place.shown()));
                        }
                    }
                }
            }
        }
    }
    if let Some(refuse) = &refuse
        && func.result && func.body.is_some() {
            if refuse.is_none() && flow.exits {
                report.add(&func.path, refuse.line, format!("{}: 失敗で抜ける位置があるのに「拒む」が「なし」", func.shown()));
            }
            if !refuse.is_none() && !flow.exits {
                report.add(&func.path, refuse.line, format!("{}: 失敗で抜ける位置が無いのに「拒む」を書いている", func.shown()));
            }
        }
    if let (true, Some(refuse)) = (func.option && claims_unchanged(func), &refuse) {
        let proven_by_test = refuse.evidence().iter().any(|(kind, _)| matches!(kind.as_str(), "test" | "kani" | "frame"));
        if !flow.late_exits.is_empty() && !proven_by_test {
            let lines: Vec<String> = flow.late_exits.iter().map(usize::to_string).collect();
            report.add(&func.path, refuse.line, format!("{}: 「拒む」が `None` のとき何も変えないと言うのに、書き込みの後に `None` で抜ける (行 {})", func.shown(), lines.join(", ")));
        }
    }
    let fail = if func.result && !writes.is_empty() { need(Key::Fail, report) } else { contract.get(Key::Fail).cloned() };
    if let Some(fail) = &fail {
        let plain = fail.plain();
        if plain == UNCHANGED {
            let proven_by_test = fail.evidence().iter().any(|(kind, _)| matches!(kind.as_str(), "test" | "kani" | "frame"));
            if !flow.late_exits.is_empty() && !proven_by_test {
                let lines: Vec<String> = flow.late_exits.iter().map(usize::to_string).collect();
                report.add(
                    &func.path,
                    fail.line,
                    format!("{}: 「失敗: 何も変えない」なのに、書き込みの後に失敗で抜ける (行 {})。先に確かめてから変えるか、戻すことを確かめる試験を添える", func.shown(), lines.join(", ")),
                );
            }
        } else if let Some(names) = plain.strip_prefix(MAY_CHANGE) {
            let names = names.split(['—', '-']).next().unwrap_or("");
            let frame_places = frame.as_ref().and_then(|clause| frame_places(clause).ok()).unwrap_or_default();
            for name in names.split([',', '、']).map(str::trim).filter(|name| !name.is_empty()) {
                match Place::parse(name) {
                    Some(place) if frame_places.iter().any(|frame| frame.covers(&place)) => {}
                    Some(place) => report.add(&func.path, fail.line, format!("{}: 「失敗」の {} が「変える」に無い", func.shown(), place.shown())),
                    None => report.add(&func.path, fail.line, format!("{}: 「失敗」の「変えうる」に場所でないものがある: {name}", func.shown())),
                }
            }
        } else {
            report.add(&func.path, fail.line, format!("{}: 「失敗」は「{UNCHANGED}」か「{MAY_CHANGE}場所, … — 理由」で書く", func.shown()));
        }
    }
    let owner = func.type_name().unwrap_or("");
    let changes_owner = func.receiver == Receiver::Unique && writes.iter().any(|write| write.base == "self");
    if changes_owner && demands.invariant_owners.contains(&owner)
        && let Some(inv) = need(Key::Inv, report)
            && !inv.is_none() && inv.evidence().iter().all(|(kind, _)| kind != "inv") {
                report.add(&func.path, inv.line, format!("{}: 「不変」は @inv(識別子) で台帳を指す", func.shown()));
            }
    if func.public && demands.ordered_owners.contains(&owner) {
        let _ = need(Key::Order, report);
    }
    // 証拠の印。
    for clause in &contract.clauses {
        for (kind, arg) in clause.evidence() {
            if let Err(why) = evidence.check(&kind, &arg, clause.key, func, frames) {
                report.add(&func.path, clause.line, format!("{}: 「{}」の証拠: {why}", func.shown(), clause.key.word()));
            }
        }
    }
    if func.public {
        let wants = [post.as_ref(), fail.as_ref(), contract.get(Key::Order)];
        for clause in wants.into_iter().flatten() {
            if clause.is_none() {
                continue;
            }
            if clause.evidence().iter().all(|(kind, _)| kind == "type" || kind == "caller") {
                report.add(&func.path, clause.line, format!("{}: 公開の関数の「{}」に、確かめているものの印 (@test(..) など) が無い", func.shown(), clause.key.word()));
            }
        }
        if let Some(pre) = &pre
            && !pre.is_none() && pre.evidence().is_empty() {
                report.add(&func.path, pre.line, format!("{}: 公開の関数の「前」に、守らせる仕組みの印 (@flux、@type など) が無い", func.shown()));
            }
    }
    // 篩型の仕様が入力を絞るなら、「前」はそれを指す。
    if let Some(spec) = &func.flux {
        let inputs = spec.split("->").next().unwrap_or("");
        let narrows = inputs.contains("requires") || inputs.matches('{').count() > 0;
        if narrows && pre.as_ref().is_some_and(|pre| pre.evidence().iter().all(|(kind, _)| kind != "flux")) {
            report.add(&func.path, func.line, format!("{}: 篩型の仕様が入力を絞っているのに、「前」が @flux でそれを指していない", func.shown()));
        }
    }
}

fn check_places(func: &Func, funcs: &Funcs, places: &[Place], line: usize, report: &mut Report) {
    for place in places {
        let known_base = if place.base == "self" { func.receiver != Receiver::None && func.receiver != Receiver::Value } else { func.params.iter().any(|(name, _, _)| *name == place.base) };
        if !known_base {
            report.add(&func.path, line, format!("{}: 「変える」の {} は self でも引数でもない", func.shown(), place.shown()));
            continue;
        }
        let ty = if place.base == "self" { func.type_name().map(str::to_owned) } else { func.params.iter().find(|(name, _, _)| *name == place.base).map(|(_, ty, _)| ty.clone()) };
        if let (Some(field), Some(fields)) = (&place.field, ty.as_ref().and_then(|ty| funcs.fields.get(ty)))
            && !fields.iter().any(|(name, _)| name == field) {
                report.add(&func.path, line, format!("{}: 「変える」の {} という欄は無い", func.shown(), place.shown()));
            }
    }
}

/// 範囲の全ての関数の契約を確かめる。
///
/// `pending` は、まだ契約を書き終えていないファイルの一覧 (一行に一つ、`#` で始まる行は説明)。
/// そこに載ったファイルでは契約が無い関数を咎めないが、書いた契約は確かめる。載っているのに
/// 全ての関数が契約を持つファイルは、一覧から外すよう求める (一覧は減るだけ)。
pub fn check_all(repo: &Repo, files: &[(&str, &str)], setting: &Setting<'_>, report: &mut Report) {
    let pending = setting.pending;
    let funcs = Funcs::read(files.iter().copied(), report);
    let evidence = Evidence::gather(repo, setting.ledger, setting.verus);
    let unique = funcs.unique_methods();
    let waiting: BTreeSet<&str> = repo.text(pending).lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).collect();
    for path in &waiting {
        if !files.iter().any(|(file, _)| file == path) {
            report.add(pending, 1, format!("{path} は契約を求める範囲に無い"));
        } else if funcs.funcs.iter().filter(|func| func.path == *path).all(|func| func.contract.is_some() || matches!(func.owner, Owner::TraitImpl(..))) {
            report.add(pending, 1, format!("{path} の関数は全て契約を持つ。一覧から外す"));
        }
    }
    for func in &funcs.funcs {
        if func.contract.is_none() && waiting.contains(func.path.as_str()) {
            continue;
        }
        check_func(&funcs, func, &evidence, setting, &unique, report);
    }
}

/// 推定した「変える」を使って、関数の本体をたどる。
fn traced<'a>(funcs: &'a Funcs, func: &'a Func, unique: &'a BTreeSet<String>, inferred: &'a Inferred) -> Flow<'a> {
    let mut flow = Flow::new(funcs, func, unique);
    flow.inferred = Some(inferred);
    if let Some(body) = &func.body {
        let _ = flow.block(body, false, true);
    }
    flow
}

/// 全体を含む場所があれば、その中の欄を除く (`self` と `self.a` なら `self`)。
fn minimal(places: BTreeSet<Place>) -> Vec<Place> {
    places.iter().filter(|place| !places.iter().any(|other| other != *place && other.covers(place))).cloned().collect()
}

/// 範囲の関数ごとに、本体から読んだ事実 (書き込みうる場所、失敗で抜ける位置) を一行ずつ返す。
/// 契約を書くときの下調べに使う。
#[must_use]
pub fn facts(files: &[(&str, &str)], only: &str) -> Vec<String> {
    let mut report = Report { rule: "facts", findings: Vec::new() };
    let funcs = Funcs::read(files.iter().copied(), &mut report);
    let unique = funcs.unique_methods();
    // 呼んだ関数の「変える」を、契約ではなく本体から推定して、変わらなくなるまで繰り返す。
    let mut inferred: Inferred = funcs.funcs.iter().map(|func| ((func.path.clone(), func.line), Vec::new())).collect();
    for _ in 0..64 {
        let mut next = Inferred::new();
        for func in &funcs.funcs {
            let flow = traced(&funcs, func, &unique, &inferred);
            next.insert((func.path.clone(), func.line), minimal(flow.writes));
        }
        if next == inferred {
            break;
        }
        inferred = next;
    }
    let mut out = Vec::new();
    for func in funcs.funcs.iter().filter(|func| func.path == only) {
        let flow = traced(&funcs, func, &unique, &inferred);
        let writes: Vec<String> = minimal(flow.writes.clone()).iter().map(Place::shown).collect();
        let late: Vec<String> = flow.late_exits.iter().map(usize::to_string).collect();
        let kind = match (&func.owner, func.public) {
            (Owner::TraitImpl(name, _), _) if !funcs.traits.contains(name) => "外のtrait",
            (_, true) => "公開",
            (_, false) => "非公開",
        };
        out.push(format!(
            "{}:{} {} [{kind}] result={} option={} 変える=[{}] 抜ける={} 書いた後に抜ける=[{}] 契約={}",
            func.path,
            func.line,
            func.shown(),
            func.result,
            func.option,
            writes.join(", "),
            flow.exits,
            late.join(", "),
            func.contract.is_some()
        ));
    }
    out
}
