//! 検査器そのものの試験 (自前レビュー 282563c §R5: 検査器の変異試験で、kome-lint の壊し方が通らない道が見つかった)。

use super::*;

#[test]
fn marks_read_each_kind_and_argument_and_skip_a_lone_at() {
    let found = marks("前: なし @ と @@ は印でない @test(one) @kani(two) @flux");
    let read: Vec<(&str, &str)> = found.iter().map(|mark| (mark.kind.as_str(), mark.arg.as_str())).collect();
    assert_eq!(read, [("test", "one"), ("kani", "two"), ("flux", "")]);
}

#[test]
fn facts_name_the_function_its_writes_and_its_late_exits() {
    let source = "pub struct S { a: u32, b: u32 }\n\
        impl S {\n\
        \x20   pub fn set(&mut self, to: u32) -> Result<(), ()> {\n\
        \x20       self.a = to;\n\
        \x20       if to == 0 {\n\
        \x20           return Err(());\n\
        \x20       }\n\
        \x20       Ok(())\n\
        \x20   }\n\
        }\n";
    let facts = facts(&[("src/s.rs", source)], "src/s.rs");
    assert_eq!(facts.len(), 1, "{facts:?}");
    let line = &facts[0];
    assert!(line.starts_with("src/s.rs:3 S::set [公開] result=true option=false 変える=[self.a] "), "{line}");
    assert!(line.contains(" 書いた後に抜ける=[6]") && line.ends_with(" 契約=false"), "{line}");
}

/// 本体の形ごとに、読んだ「変える」と「書いた後に抜ける」行を確かめる。`body` は `S::run(&mut self, to: u32)` の本体。
fn facts_of(body: &str) -> (String, String) {
    let source = format!("pub struct S {{ a: u32, b: u32 }}\nimpl S {{\n    pub fn run(&mut self, to: u32) -> Result<(), ()> {{\n{body}\n        Ok(())\n    }}\n}}\n");
    let facts = facts(&[("src/s.rs", source.as_str())], "src/s.rs");
    assert_eq!(facts.len(), 1, "{facts:?}");
    let line = &facts[0];
    let field = |name: &str| line.split(&format!(" {name}=[")).nth(1).and_then(|rest| rest.split(']').next()).unwrap_or("?").to_owned();
    (field("変える"), field("書いた後に抜ける"))
}

#[test]
fn facts_follow_loops_tuples_and_blocks() {
    // 本体は 4 行目から。
    let cases = [
        // 書き込みは本体の中だけ。条件が偽で始まっても、二周めの後は書いたかもしれない。
        ("        let mut n = to;\n        while n > 0 { self.a = n; n -= 1; }\n        if to == 3 { return Err(()); }", "self.a", "6"),
        // 組への代入は、組の各々の根への書き込み。
        ("        (self.a, self.b) = (to, to);\n        if to == 3 { return Err(()); }", "self.a, self.b", "5"),
        // 非同期のブロックの中の書き込みも数える。
        ("        let _ = async { self.a = to; };\n        if to == 3 { return Err(()); }", "self.a", "5"),
        // 書く前に抜けるだけなら、書いた後に抜ける所は無い。
        ("        if to == 3 { return Err(()); }\n        self.b = to;", "self.b", ""),
    ];
    for (body, writes, late) in cases {
        assert_eq!(facts_of(body), (writes.to_owned(), late.to_owned()), "{body}");
    }
}

/// 試験用の小さなリポジトリ: 一つのファイルだけを持つ。
struct One(&'static str, String);

impl Source for One {
    fn files(&self) -> Vec<(&str, &str)> {
        vec![(self.0, self.1.as_str())]
    }
    fn text(&self, path: &str) -> &str {
        if path == self.0 { &self.1 } else { "" }
    }
}

/// 見つけた違反の文を集める。
struct Collect(Vec<String>);

impl Sink for Collect {
    fn finding(&mut self, path: &str, line: usize, message: String) {
        self.0.push(format!("{path}:{line}: {message}"));
    }
}

/// `source` を、`K` に「不変」を求める設定で確かめた違反。
fn findings_with_k_owning_invariants(source: String) -> Vec<String> {
    let repo = One("src/k.rs", source);
    let methods = BTreeSet::new();
    let setting = Setting {
        ledger: "",
        verus: "",
        tests: "",
        demands: Demands { invariant_owners: &["K"], ordered_owners: &[] },
        frames: Frames { owners: &["K"], methods: &methods },
        library: &[],
    };
    let mut found = Collect(Vec::new());
    check_all(&repo, &repo.files(), &setting, &mut found);
    found.0
}

#[test]
fn an_invariant_clause_is_demanded_only_of_owner_methods_that_write_the_owner() {
    let method = |ty: &str, receiver: &str, body: &str, frame: &str| {
        format!("    /// 名前。\n    ///\n    /// # 契約\n    /// - 後: なし\n    /// - 変える: {frame}\n    pub fn run({receiver}) {{ {body} }}\n").replace("run", &format!("run_{}", ty.to_lowercase()))
    };
    let source = format!(
        "pub struct K {{ a: u32 }}\npub struct S {{ a: u32 }}\nimpl K {{\n{}{}{}}}\nimpl S {{\n{}}}\n",
        method("K", "&self", "let _ = self.a;", "なし"),
        method("Kw", "&mut self", "self.a = 1;", "self.a"),
        method("Kr", "&mut self", "let _ = self.a;", "なし"),
        method("S", "&mut self", "self.a = 1;", "self.a"),
    );
    let found = findings_with_k_owning_invariants(source);
    let invariant: Vec<&String> = found.iter().filter(|line| line.contains("不変")).collect();
    // `K` を書く `&mut self` のメソッドだけが「不変」を求められる。読むだけのメソッド (`&mut self` で受けても) と、`K` でない型のメソッドは求められない。
    assert_eq!(invariant.len(), 1, "{found:#?}");
    assert!(invariant[0].contains("K::run_kw"), "{found:#?}");
}

#[test]
fn a_call_to_a_method_without_a_frame_clause_writes_its_receiver() {
    let source = "pub struct S { a: u32 }\n\
        impl S {\n\
        \x20   /// 書く。\n\
        \x20   ///\n\
        \x20   /// # 契約\n\
        \x20   /// - 後: なし\n\
        \x20   fn helper(&mut self) { self.a = 1; }\n\
        \x20   /// 呼ぶ。\n\
        \x20   ///\n\
        \x20   /// # 契約\n\
        \x20   /// - 後: なし\n\
        \x20   /// - 変える: なし\n\
        \x20   pub fn run(&mut self) { self.helper(); }\n\
        }\n";
    let found = findings_with_k_owning_invariants(source.to_owned());
    // 「変える」の無い `&mut self` のメソッドを呼べば、受け手の全体が変わりうる。
    assert!(found.iter().any(|line| line.contains("S::run") && line.contains("self")), "{found:#?}");
}

/// `files` を読み、`path` の関数 `name` の推定した「変える」。
fn inferred_frame(files: &[(&str, &str)], path: &str, name: &str) -> String {
    let facts = facts(files, path);
    let line = facts.iter().find(|line| line.contains(&format!("::{name} ")) || line.contains(&format!(" {name} "))).unwrap_or_else(|| panic!("{name} が無い: {facts:#?}"));
    line.split(" 変える=[").nth(1).and_then(|rest| rest.split(']').next()).unwrap_or("?").to_owned()
}

#[test]
fn opening_for_writing_and_writing_an_open_file_change_the_outside_files() {
    let source = "use std::io::Write;\n\
        pub struct H { a: u32, log: Option<std::fs::File> }\n\
        impl H {\n\
        \x20   pub fn by_file_options(&self) { let opener = std::fs::File::options(); let _ = opener.open(\"x\"); }\n\
        \x20   pub fn by_held_file(&mut self) -> Result<(), ()> { let _ = self.log.as_mut().ok_or(())?.write_all(b\"a\"); Ok(()) }\n\
        \x20   pub fn by_options(&self) { let opener = std::fs::OpenOptions::new(); let _ = opener.open(\"x\"); }\n\
        \x20   pub fn by_handle(&self) { if let Ok(mut file) = std::fs::File::create(\"x\") { let _ = file.write_all(b\"a\"); } }\n\
        \x20   pub fn only_reads(&self) { let _ = std::fs::File::open(\"x\"); }\n\
        }\n";
    let files = [("src/h.rs", source)];
    assert_eq!(inferred_frame(&files, "src/h.rs", "by_options"), crate::OUTSIDE_FILES);
    assert_eq!(inferred_frame(&files, "src/h.rs", "by_handle"), crate::OUTSIDE_FILES);
    assert_eq!(inferred_frame(&files, "src/h.rs", "by_file_options"), crate::OUTSIDE_FILES);
    // 欄の型 (`Option<File>`) が持つ開いたファイルは、取り出すだけのメソッドを通しても開いたファイルを指す。
    assert!(inferred_frame(&files, "src/h.rs", "by_held_file").contains(crate::OUTSIDE_FILES));
    assert_eq!(inferred_frame(&files, "src/h.rs", "only_reads"), "");
}

#[test]
fn a_call_to_a_function_without_a_frame_clause_writes_what_it_borrows_mutably() {
    let source = "pub struct S { a: u32 }\n\
        /// 書く。\n\
        ///\n\
        /// # 契約\n\
        /// - 後: なし\n\
        fn bump(s: &mut S) { s.a = 1; }\n\
        impl S {\n\
        \x20   /// 呼ぶ。\n\
        \x20   ///\n\
        \x20   /// # 契約\n\
        \x20   /// - 後: なし\n\
        \x20   /// - 変える: なし\n\
        \x20   pub fn run(&mut self) { bump(self); }\n\
        }\n";
    let found = findings_with_k_owning_invariants(source.to_owned());
    assert!(found.iter().any(|line| line.contains("S::run") && line.contains("self")), "{found:#?}");
}

#[test]
fn methods_are_found_through_field_types_other_files_and_macros() {
    let inner = "pub struct In { v: u32 }\n\
        impl In {\n\
        \x20   pub fn peek(&self) -> u32 { self.v }\n\
        }\n\
        pub struct Other { w: u32 }\n\
        impl Other {\n\
        \x20   pub fn peek(&mut self) -> u32 { self.w += 1; self.w }\n\
        }\n\
        pub fn reset_far(s: &mut crate::s::S) { s.b = 0; }\n\
        macro_rules! counter { ($name:ident) => { pub struct Meter { n: u32 } impl Meter { pub fn $name(&mut self) { self.n += 1; } } }; }\n\
        counter!(tick);\n\
        macro_rules! gauge { ($name:ident) => { pub struct Gauge { n: u32 } impl Gauge { pub fn $name(&self) -> u32 { self.n } } }; }\n\
        gauge!(level);\n";
    let outer = "pub struct S { inner: In, b: u32, m: Meter, g: Gauge, list: Vec<In> }\n\
        impl S {\n\
        \x20   pub fn looks(&mut self) -> u32 { self.inner.peek() }\n\
        \x20   pub fn looks_into(&mut self) -> u32 { self.list[0].peek() }\n\
        \x20   fn inner_mut(&mut self) -> &mut In { &mut self.inner }\n\
        \x20   pub fn looks_through(&mut self) -> u32 { self.inner_mut().peek() }\n\
        \x20   pub fn resets(&mut self) { reset_far(self); }\n\
        \x20   pub fn ticks(&mut self) { self.m.tick(); }\n\
        \x20   pub fn levels(&mut self) -> u32 { self.g.level() }\n\
        }\n";
    let files = [("src/in.rs", inner), ("src/s.rs", outer)];
    // 共有の参照で受けるメソッドを、欄の型から見つける (同じ名前の `&mut self` のメソッドが別の型にある)。見つからなければ、欄を変えうるとみなす。
    assert_eq!(inferred_frame(&files, "src/s.rs", "looks"), "");
    // 添字の要素の型は入れ物の型から、貸す関数の結果の型は貸す先の型から読む。
    assert_eq!(inferred_frame(&files, "src/s.rs", "looks_into"), "");
    assert_eq!(inferred_frame(&files, "src/s.rs", "looks_through"), "");
    // 別のファイルに一つだけある関数を、名前で見つける。
    assert_eq!(inferred_frame(&files, "src/s.rs", "resets"), "self.b");
    // マクロが作る `&mut self` のメソッドは受け手を変えうる。
    assert_eq!(inferred_frame(&files, "src/s.rs", "ticks"), "self.m");
    // `&mut self` を一つも書かないマクロが作る型のメソッドは、受け手を変えない。
    assert_eq!(inferred_frame(&files, "src/s.rs", "levels"), "");
}

#[test]
fn calling_a_closure_taken_by_unique_reference_changes_it() {
    let source = "pub fn call_it(f: &mut impl FnMut(u32), g: &impl Fn(u32)) { f(1); g(2); }\n";
    let files = [("src/c.rs", source)];
    // `&mut` の閉包は呼ぶと変わり、共有の参照の閉包は変わらない。
    assert_eq!(inferred_frame(&files, "src/c.rs", "call_it"), "f");
}

/// guard を一つだけ包む tuple の構造体は guard として読む (レビュー 3c0c986 §4: 参照ホストの `Waited`)。読まなければ、
/// 包みを返す関数が貸すと読めず (中の `lock()` の書き込みを数え落として「変える」が空に読める)、包みを受け取る関数も
/// guard を受け取ると読めない。
#[test]
fn a_struct_wrapping_a_guard_lends_what_the_guard_lends() {
    let source = "use std::sync::{Mutex, MutexGuard};\n\
        type Guard<'a> = MutexGuard<'a, u32>;\n\
        struct Waited<'a>(Result<Guard<'a>, ()>);\n\
        pub struct S { state: Mutex<u32>, count: u32 }\n\
        impl S {\n\
        \x20   fn lock(&self) -> Waited<'_> {\n\
        \x20       Waited(self.state.lock().map_err(|_| ()))\n\
        \x20   }\n\
        }\n";
    let facts = facts(&[("src/s.rs", source)], "src/s.rs");
    assert_eq!(facts.len(), 1, "{facts:?}");
    assert!(facts[0].contains(" 変える=[self.state] "), "{}", facts[0]);
    let file = syn::parse_file(source).unwrap();
    let guards = read::lending_aliases_of(&[&file]);
    assert!(guards.contains("Waited") && guards.contains("Guard"), "{guards:?}");
    // 二つの値を包む構造体や、guard を持たない包みは数えない。
    let others = syn::parse_file("struct Two<'a>(MutexGuard<'a, u32>, u32);\nstruct Plain(u32);\n").unwrap();
    assert_eq!(read::lending_aliases_of(&[&others]), BTreeSet::new());
}

/// guard の別名を別のファイルで定義しても、同じ crate の中では guard として読む (参照ホストの `Guard` は caught.rs に、
/// それを包む `Waited` と錠を取る `lock` は lib.rs にある)。読まなければ、`lock` の「変える」が空に読める。
#[test]
fn a_guard_alias_from_another_file_of_the_crate_still_lends() {
    let alias = "use std::sync::MutexGuard;\npub(crate) type Guard<'a> = MutexGuard<'a, u32>;\n";
    let user = "use std::sync::Mutex;\n\
        struct Waited<'a>(Result<Guard<'a>, ()>);\n\
        pub struct S { state: Mutex<u32> }\n\
        impl S {\n\
        \x20   fn lock(&self) -> Waited<'_> {\n\
        \x20       Waited(self.state.lock().map_err(|_| ()))\n\
        \x20   }\n\
        }\n";
    let together = facts(&[("crates/h/src/guard.rs", alias), ("crates/h/src/lib.rs", user)], "crates/h/src/lib.rs");
    assert_eq!(together.len(), 1, "{together:?}");
    assert!(together[0].contains(" 変える=[self.state] "), "{}", together[0]);
    // 別の crate の別名は使わない。
    let apart = facts(&[("crates/g/src/guard.rs", alias), ("crates/h/src/lib.rs", user)], "crates/h/src/lib.rs");
    assert!(!apart[0].contains(" 変える=[self.state] "), "{}", apart[0]);
}

#[test]
fn methods_returning_a_type_parameter_take_the_type_from_the_receivers_argument() {
    let source = "pub struct Ctx<'a, D> { d: &'a mut D }\n\
        impl<'a, D> Ctx<'a, D> {\n\
        \x20   pub fn dll(&self) -> &D { &*self.d }\n\
        \x20   pub fn dll_mut(&mut self) -> &mut D { &mut *self.d }\n\
        }\n\
        pub struct G { v: u32 }\n\
        impl G {\n\
        \x20   pub fn look(&self) -> u32 { self.v }\n\
        \x20   pub fn bump(&mut self) { self.v += 1; }\n\
        }\n\
        pub struct Other { w: u32 }\n\
        impl Other {\n\
        \x20   pub fn look(&mut self) -> u32 { self.w += 1; self.w }\n\
        }\n\
        pub fn reads(ctx: &mut Ctx<'_, G>) -> u32 { ctx.dll().look() }\n\
        pub fn reads_through_unique(ctx: &mut Ctx<'_, G>) -> u32 { ctx.dll_mut().look() }\n\
        pub fn writes(ctx: &mut Ctx<'_, G>) { ctx.dll_mut().bump(); }\n";
    let files = [("src/c.rs", source)];
    // `ctx.dll()` は `Ctx<'_, G>` の `G` の共有の参照: `G::look` は受け手を変えない (同じ名前の `&mut self` の
    // メソッドが別の型にあっても)。
    assert_eq!(inferred_frame(&files, "src/c.rs", "reads"), "");
    // `ctx.dll_mut()` も型は `G`: `&self` のメソッドなら書かない。
    assert_eq!(inferred_frame(&files, "src/c.rs", "reads_through_unique"), "");
    // `&mut self` のメソッドは文脈を変える (貸す関数を通した他の呼び出しと同じく、受け手の根に呼んだ関数の欄を付ける)。
    assert_eq!(inferred_frame(&files, "src/c.rs", "writes"), "ctx.v");
}

/// 試験用のリポジトリ: 一つのファイルと、試験の一覧 (`tests.txt`) を持つ。
struct Listed(&'static str, String, &'static str);

impl Source for Listed {
    fn files(&self) -> Vec<(&str, &str)> {
        vec![(self.0, self.1.as_str())]
    }
    fn text(&self, path: &str) -> &str {
        match path {
            "tests.txt" => self.2,
            _ if path == self.0 => &self.1,
            _ => "",
        }
    }
}

/// 証拠が `id` の試験を指す関数を、試験の一覧 `list` (`tests` の置き場) で確かめた違反。
fn findings_with_test_list(id: &str, list: &'static str, tests: &str) -> Vec<String> {
    let source = format!("/// 同じ。\n///\n/// # 契約\n/// - 後: 同じ値 @test({id})\npub fn same(a: u32) -> u32 {{ a }}\n");
    let repo = Listed("src/same.rs", source, list);
    let methods = BTreeSet::new();
    let setting = Setting { ledger: "", verus: "", tests, demands: Demands { invariant_owners: &[], ordered_owners: &[] }, frames: Frames { owners: &[], methods: &methods }, library: &[] };
    let mut found = Collect(Vec::new());
    check_all(&repo, &repo.files(), &setting, &mut found);
    found.0
}

#[test]
fn a_test_made_by_a_macro_is_found_through_the_test_list() {
    let id = "c::generated scenario::matches";
    let missing = |found: &[String]| found.iter().any(|finding| finding.contains(&format!("試験 `{id}` が無い")));
    assert!(missing(&findings_with_test_list(id, "c::generated scenario::matches\n", "")));
    assert!(missing(&findings_with_test_list(id, "c::generated scenario::other\n", "tests.txt")));
    assert!(!missing(&findings_with_test_list(id, "# 一覧\nc::generated scenario::matches\n", "tests.txt")));
    // 名前だけでも、一覧の一つの試験を指す。
    assert!(findings_with_test_list("matches", "c::generated scenario::matches\n", "tests.txt").is_empty());
}

/// 「前」の条項 `pre` (無ければ空) を持つ関数の違反。
fn findings_with_pre(pre: &str) -> Vec<String> {
    let source = format!("/// 同じ。\n///\n/// # 契約\n{pre}/// - 後: 同じ値 @test(same)\npub fn same(a: u32) -> u32 {{ a }}\n");
    let repo = Listed("src/same.rs", source, "c::t same\n");
    let methods = BTreeSet::new();
    let setting = Setting { ledger: "", verus: "", tests: "tests.txt", demands: Demands { invariant_owners: &[], ordered_owners: &[] }, frames: Frames { owners: &[], methods: &methods }, library: &[] };
    let mut found = Collect(Vec::new());
    check_all(&repo, &repo.files(), &setting, &mut found);
    found.0
}

#[test]
fn a_missing_precondition_means_none_and_none_is_not_written() {
    assert!(findings_with_pre("").is_empty(), "{:?}", findings_with_pre(""));
    let written = findings_with_pre("/// - 前: なし\n");
    assert!(written.iter().any(|finding| finding.contains("「前: なし」は書かない")), "{written:?}");
    assert!(findings_with_pre("/// - 前: `a` は 0 でない @caller\n").is_empty());
}
