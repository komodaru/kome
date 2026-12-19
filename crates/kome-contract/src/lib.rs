//! 関数の契約 (`# 契約` の節) を読み、本体と食い違わないことを確かめる (kome-lint と sake-lint が共有する、
//! 開発のときだけの解析。kome の本体は依存しない)。
//!
//! 読むファイルは [`Source`] から、見つけた違反は [`Sink`] へ渡す。どの関数に契約を求めるか、どの
//! 台帳を見るかは [`Setting`] で決め、規則の自己試験 (壊し方) は使う側の lint が持つ。
//!
//! 契約は関数の文書の `# 契約` の見出しの下に、一行に一つの条項として書く:
//!
//! ```text
//! /// # 契約
//! /// - 前: 呼ぶ側が守ること。守らなかったときの結果は約束しない (無ければ書かない。「前: なし」とは書かない)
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
//! `type` (型が守る。「前」だけ)、`caller` (確かめずに呼ぶ側に任せる。「前」だけ)、`rollback` (書き込んだ後で
//! 失敗するときに書き込みを戻すことを確かめる試験。「失敗」と「拒む」だけ)、`capacity` (この関数は確保済みの
//! 容量だけを増やす。「変える」だけで、名前を取らない)。名前は実在を確かめる。
//!
//! 本体と照らすもの:
//!
//! - 変える: 本体が書き込みうる場所 (代入、`&mut` の借用、`&mut self` のメソッドの呼び出し、
//!   呼んだ関数の「変える」) が全て挙がっていて、挙げた場所は全て書き込みうる。
//! - 失敗: 「何も変えない」なら、どの経路でも、失敗で抜ける位置 (`?`、`return Err`、末尾の
//!   失敗) より前に書き込みが無い。呼んだ関数が「何も変えない」なら、その失敗は書き込みの前に数える。
//!   書き込んだ後で戻す作りなら、戻すことを確かめる試験を `@rollback(..)` で添える (`@test`、`@kani`、`@frame` は
//!   この順序の検査を外さない。レビュー e1a4c2c §2.7)。容量だけを増やす呼び出しは書き込みの前に数える。内部の不変条件の
//!   違反 (`Error::Broken`) だけで抜ける位置は数えない (`Broken` は内部の誤りを表し、状態の保証は無い)。
//! - 拒む: 失敗で抜ける位置が無い関数は「なし」、ある関数は「なし」にしない。

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{TokenStream, TokenTree};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

mod cfg;
mod check;
mod test_ids;
mod expr;
mod flow;
mod read;
mod walk;

#[cfg(test)]
mod tests;

pub use cfg::{Holds, holds_outside_tests};
pub use check::{check_all, facts};

/// 解析が読むファイル (パスと中身)。
pub trait Source {
    /// 全てのファイル (パスの順)。
    fn files(&self) -> Vec<(&str, &str)>;
    /// `path` の中身 (無ければ空)。
    fn text(&self, path: &str) -> &str;
}

/// 解析が見つけた違反を受け取る所。
pub trait Sink {
    /// 違反を一つ受け取る。
    fn finding(&mut self, path: &str, line: usize, message: String);
    /// `text` を読んだ構文木。読み直さない作り (同じ内容の木を覚える) は受け取る側が持てる。
    ///
    /// # Errors
    /// Rust として読めなければ、その誤り。
    fn parsed(&mut self, text: &str) -> syn::Result<std::rc::Rc<syn::File>> {
        syn::parse_file(text).map(std::rc::Rc::new)
    }
}

impl dyn Sink + '_ {
    /// 違反を一つ記録する。
    pub fn add(&mut self, path: &str, line: usize, message: impl Into<String>) {
        self.finding(path, line, message.into());
    }
}

/// 読む側。
type Repo = dyn Source;
/// 知らせる側。
type Report = dyn Sink;

/// 何も覚えない受け取り手 (下調べの [`facts`] が使う)。
struct Discard;

impl Sink for Discard {
    fn finding(&mut self, _: &str, _: usize, _: String) {}
}
use expr::*;
use flow::call_path;
use read::*;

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

/// 「変える」に書く、プログラムの外の場所 (ホストのファイル)。引数でも `self` でもない。
pub(crate) const OUTSIDE_FILES: &str = "外のファイル";

/// ホストのファイルに触れる局所変数の種類。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileLocal {
    /// 開いたファイル (`File`): [`FILE_WRITES`] のメソッドが中身を変える。
    Handle,
    /// 開き方 (`OpenOptions`): `open` が作る・切り詰める。
    Opener,
}

/// 外のファイルを書き換える `std::fs` の関数。
/// 開いたファイル (`File`) のメソッドのうち、ホストのファイルの中身や長さを変えるもの。
const FILE_WRITES: [&str; 8] = ["write", "write_all", "write_vectored", "write_fmt", "flush", "set_len", "sync_all", "sync_data"];

const FS_WRITES: [&str; 10] = ["write", "create_dir", "create_dir_all", "remove_file", "remove_dir", "remove_dir_all", "rename", "copy", "hard_link", "set_permissions"];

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
    /// 引数の型の全体の書き方 (`params` と同じ順)。型の引数 (`Ctx<'_, '_, Gdi>` の `Gdi`) を読むのに使う。
    pub full_params: Vec<String>,
    /// 返す型の名前 (`read::field_type` の書き方: 共有の参照なら `&` が付く)。何も返さなければ `None`。
    pub returned: Option<String>,
    /// 共有の参照 (`&T`) で受け取る引数の名前。そこへ渡したものは、呼んだ関数の中で変わらない。
    pub shared_params: BTreeSet<String>,
    /// `Result` を返すか。
    pub result: bool,
    /// `Option` を返すか。
    pub option: bool,
    /// 書き換えられる参照 (`&mut`) を返すか。返す関数は、貸した先で呼んだ側が書き込む。
    pub lends: bool,
    /// 共有の参照 (`&T`) を返すか。返した参照を通した内側の可変性の書き込み (`store` など) は、受け手の
    /// 中への書き込みである (レビュー e1a4c2c §2.7: `let seat = self.seat(w)?; seat.taken.store(..)` を見逃さない)。
    pub shares: bool,
    /// 錠の guard を値で受け取るか (`sleep(guard) -> guard`)。受け取った guard を通して自ら書き、
    /// 返す guard は受け取ったものなので、貸すだけの関数とは扱わない。
    pub takes_guard: bool,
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

/// 受け手の要素をそのまま渡す、繰り返しの組み替え。`a.iter_mut().zip(b)` の要素は `a` の中を指す。
/// 貸す繰り返し (`iter_mut()` など) から要素を一つ取り出すメソッド。取り出した要素は受け手の中を指す。
pub(crate) const ELEMENT_TAKERS: [&str; 9] = ["next", "next_back", "last", "nth", "find", "min_by_key", "max_by_key", "min_by", "max_by"];

pub(crate) const ADAPTERS: [&str; 16] = [
    "zip", "enumerate", "rev", "skip", "step_by", "chain", "filter", "filter_map", "map", "take_while", "skip_while", "peekable",
    "flat_map", "flatten", "into_iter", "by_ref",
];

trait TokensText {
    fn to_token_stream_string(&self) -> String;
}

impl TokensText for syn::Meta {
    fn to_token_stream_string(&self) -> String {
        quote::ToTokens::to_token_stream(self).to_string()
    }
}

/// 型の欄 (欄の名前と、型の最後の名前)。
pub type Fields = BTreeMap<String, Vec<(String, String)>>;

/// 読んだ関数の全体。
#[derive(Default)]
pub struct Funcs {
    /// 関数。
    pub funcs: Vec<Func>,
    /// 構造体の欄。
    pub fields: Fields,
    /// 範囲の中で宣言した trait。
    pub traits: BTreeSet<String>,
    /// ファイルごとの、範囲の外の crate から `use` した名前 (`wasmi::Memory` の `Memory` など)。同じ名前の
    /// 範囲の中の型と取り違えないために使う。
    pub imported: BTreeMap<String, BTreeSet<String>>,
    /// 名前ごとの関数の位置 (`funcs` の添字)。同じ名前の関数だけを探す (全ての関数を毎回なめない)。
    pub by_name: BTreeMap<String, Vec<usize>>,
    /// メソッドを持つ型の名前 (`Func::type_name`)。
    pub owners: BTreeSet<String>,
    /// 欄の型の全体の書き方 (型の位置付きの名前と欄の名前から)。入れ物の要素の型 (`BTreeMap<K, V>` の `V`) と、
    /// 開いたファイル (`File`) を持つか (その中身への書き込みはホストのファイルを変える) を読むのに使う。
    pub full_fields: BTreeMap<(String, String), String>,
    /// `macro_rules!` の中で宣言した型のうち、そのマクロが `&mut self` のメソッドを作らないもの。
    /// その型のメソッドは本体を読めないが、どれも受け手を変えない。
    pub shared_only: BTreeSet<String>,
}

/// 標準ライブラリの、受け手を変えるメソッド。
const STD_UNIQUE: [&str; 60] = [
    "push", "push_back", "push_front", "pop", "pop_back", "pop_front", "insert", "remove", "clear", "extend", "extend_from_slice",
    "truncate", "retain", "retain_mut", "sort", "sort_by", "sort_by_key", "sort_unstable", "sort_unstable_by", "sort_unstable_by_key",
    "dedup", "drain", "append", "split_off", "swap", "swap_remove", "get_mut", "iter_mut", "values_mut", "last_mut", "first_mut",
    "entry", "take", "replace", "copy_from_slice", "clone_from_slice", "fill", "reverse", "rotate_left", "rotate_right", "resize",
    "reserve", "try_reserve", "try_reserve_exact", "reserve_exact", "shrink_to_fit", "as_mut", "as_mut_slice", "chunks_mut",
    "split_at_mut", "as_mut_ptr", "get_or_insert", "get_or_insert_with", "make_contiguous", "pop_if", "pop_front_if", "pop_back_if",
    "pop_first", "pop_last", "copy_within",
];

/// 貸すメソッドのうち、空きなら初めの値を入れるもの (貸す関数の外では書き込みと数える)。
pub(crate) const STD_FILLS: [&str; 2] = ["get_or_insert", "get_or_insert_with"];

/// 標準ライブラリの、書き換えられる参照を貸すだけのメソッド。`get_or_insert` は空きなら初めの値を
/// 入れてから貸す (入れることは貸す先を用意することで、貸す関数の中の書き込みとは数えない)。
pub(crate) const STD_LENDS: [&str; 15] = [
    "get_or_insert", "get_or_insert_with", "get_mut", "iter_mut", "values_mut", "last_mut", "first_mut", "as_mut", "as_mut_slice", "chunks_mut",
    "split_at_mut", "borrow_mut", "try_borrow_mut", "lock", "try_lock",
];

/// `&self` のままで、中身を書き換えられる guard を貸すメソッド (`Mutex::lock`)。guard を通した書き込みは
/// 錠の持ち主の書き込みである。
pub(crate) const GUARD_LENDS: [&str; 2] = ["lock", "try_lock"];

/// 標準ライブラリと基本の型 (メソッドが受け手を変えるかは STD_UNIQUE で決める)。
pub(crate) const STD_TYPES: [&str; 41] = [
    "Vec", "VecDeque", "String", "str", "BTreeMap", "BTreeSet", "HashMap", "HashSet", "BinaryHeap", "Option", "Result", "Box", "Rc",
    "Arc", "Cell", "RefCell", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "bool", "char",
    "NonZero", "NonZeroU8", "NonZeroU16", "NonZeroU32", "NonZeroU64", "NonZeroUsize", "Duration", "Ordering", "Instant", "SystemTime", "PathBuf",
];

/// `&self` のままで中身を変えるメソッド (内側の可変性)。
const INTERIOR: [&str; 15] = [
    "set", "replace", "take", "borrow_mut", "try_borrow_mut", "swap", "fetch_add", "fetch_sub", "fetch_max", "fetch_min", "fetch_or", "fetch_and", "store", "compare_exchange",
    "compare_exchange_weak",
];

/// `Broken` の他の失敗を表す語 (`Lineage::missing` は `Stale` か `Foreign` を作る)。
const OTHER_FAILURES: [&str; 6] = ["Exhausted", "Refused", "Stale", "Foreign", "missing", "NotRun"];

/// 失敗を変えずに次へ渡すだけのメソッド。`a.map_err(..)?` の失敗は `a` の失敗である。
const PASS_THROUGH: [&str; 7] = ["map_err", "map", "ok_or", "ok_or_else", "inspect_err", "inspect", "or"];

/// 標準ライブラリの、確保済みの容量だけを増やすメソッド。要素も比較される状態も変えないので、その後で
/// 失敗しても、失敗の経路に観測できる変化を残さない (レビュー e1a4c2c §2.7)。
pub(crate) const STD_CAPACITY: [&str; 4] = ["try_reserve", "try_reserve_exact", "reserve", "reserve_exact"];

/// 標準ライブラリの、失敗したときは受け手を変えないと文書が約束するメソッド。
/// 取り出すメソッド (`pop` など) は、`None` を返すとき何も取り出していない。
/// `pop_if` などの述語は要素を `&mut` で受け取り、取り出さずに (`None` で) 要素を書き換えられるので、ここに入れない。
/// 原子的な比較と交換 (`compare_exchange`) は、今の値が期待と違えば書かずに `Err(今の値)` を返す。
const STD_STRONG: [&str; 10] = [
    "try_reserve", "try_reserve_exact", "try_insert", "pop", "pop_front", "pop_back", "pop_first", "pop_last", "compare_exchange",
    "compare_exchange_weak",
];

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
    /// ホストのファイルに触れる局所変数: 開いたファイル (`File`) か、開き方 (`OpenOptions`)。
    file_locals: BTreeMap<String, FileLocal>,
    /// いま数えている書き込みが、貸す呼び出しによるものか。
    lending_now: bool,
    /// いま数えている書き込みが、容量だけを増やす呼び出し (`try_reserve`、「変える」に `@capacity` の関数) によるものか。
    capacity_now: bool,
    /// 容量だけを増やす呼び出しの他の書き込みがあったか (`@capacity` の関数は、容量の他を変えない)。
    beyond_capacity: bool,
    /// 貸す呼び出しの他の書き込みがあったか (貸す関数は、それ自身では書き込まない)。
    plain: bool,
}

/// 推定した「変える」: (ファイル, 行) ごとの場所。
type Inferred = BTreeMap<(String, usize), Vec<Place>>;

/// 証拠の印が指すものの一覧。
#[derive(Debug, Default)]
pub struct Evidence {
    /// `#[test]` の関数の名前から、その名前の試験の識別 (`crate::binary module::name`、cargo nextest の名前)。
    /// 同じ名前の試験が crate・試験の binary・module の違う所に複数あれば、名前だけでは一つを指さない。
    tests: BTreeMap<String, Vec<String>>,
    /// 全ての試験の識別。
    test_ids: BTreeSet<String>,
    proofs: BTreeSet<String>,
    verus: BTreeSet<String>,
    lean: BTreeSet<String>,
    tla: BTreeSet<String>,
    invariants: BTreeSet<String>,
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
    /// 試験の一覧 (cargo nextest が名乗る識別 `crate::binary module::name` を一行に一つ)。ソースから読めない試験
    /// (macro が作る試験など) も、ここにあれば `@test(..)` で指せる。空なら、ソースの試験だけ。
    pub tests: &'a str,
    /// どの条項を求めるか。
    pub demands: Demands<'a>,
    /// 操作ごとの変える範囲の検査が見るメソッド (`@frame`)。
    pub frames: Frames<'a>,
    /// 範囲の外の、呼び先として契約を読むだけのファイル (パスと中身)。ここの関数は確かめない。範囲の関数が
    /// それを呼んだときの「拒む」「失敗」「変える」を、その契約から読む (sake が kome の操作を呼ぶ所)。
    pub library: &'a [(&'a str, &'a str)],
}

/// kome の本体の全てのソース (`crates/kome/src/*.rs`)。kome を呼ぶ側 (sake) が [`Setting::library`] に渡す。
/// build.rs がディレクトリから作る (ファイルを足しても一覧を手で直さない)。
pub const KOME_LIBRARY: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/kome_library.rs"));

/// 操作ごとの変える範囲の検査 (`@frame`) が見る型と、そのメソッド。
#[derive(Debug, Clone, Copy)]
pub struct Frames<'a> {
    /// メソッドを持つ型 (kome の `Kernel` と、それを進める権利 `Timekeeper`)。
    pub owners: &'a [&'a str],
    /// 検査が実際に呼んで照らすメソッドの名前。
    pub methods: &'a BTreeSet<String>,
}
