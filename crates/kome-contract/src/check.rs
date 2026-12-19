//! 契約を本体と照らし、証拠を確かめる。

use super::*;

impl Evidence {
    /// リポジトリから集める。`ledger` は不変条件の台帳、`verus` は Verus の一覧、`tests` は試験の一覧
    /// ([`Setting::tests`])。
    #[must_use]
    pub fn gather(repo: &Repo, ledger: &str, verus: &str, tests: &str, report: &mut Report) -> Evidence {
        let mut found = Evidence::default();
        for (path, text) in repo.files() {
            if path.ends_with(".rs") {
                let ids = match report.parsed(text) {
                    Ok(file) => test_ids::ids(path, &file),
                    // 読めないファイルの試験は、置き場で識別する (名前だけで指せるのは一つだけのとき)。
                    Err(_) => marked_fns(text, "#[test]").into_iter().map(|name| (name.clone(), format!("{path} {name}"))).collect(),
                };
                for (name, id) in ids {
                    found.test_ids.insert(id.clone());
                    found.tests.entry(name).or_default().push(id);
                }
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
        for id in repo.text(tests).lines().filter(|line| !line.is_empty() && !line.starts_with('#')) {
            let Some((_, path)) = id.split_once(' ') else { continue };
            let name = path.rsplit("::").next().unwrap_or(path);
            if found.test_ids.insert(id.to_owned()) {
                found.tests.entry(name.to_owned()).or_default().push(id.to_owned());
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
    pub(super) fn check(&self, kind: &str, arg: &str, key: Key, func: &Func, frames: Frames<'_>) -> Result<(), String> {
        let known = |set: &BTreeSet<String>, what: &str| if set.contains(arg) { Ok(()) } else { Err(format!("{what} `{arg}` が無い")) };
        match kind {
            "test" => self.test(arg),
            "kani" => known(&self.proofs, "Kani の証明"),
            "verus" => known(&self.verus, "Verus の一覧の関数"),
            "lean" => known(&self.lean, "Lean の定理"),
            "tla" => known(&self.tla, "TLA+ の定義"),
            "inv" => arg.split(',').map(str::trim).try_for_each(|id| if self.invariants.contains(id) { Ok(()) } else { Err(format!("台帳の不変条件 `{id}` が無い")) }),
            "flux" if func.flux.is_some() => Ok(()),
            "flux" => Err("篩型の仕様 (flux::spec) が無いのに @flux としている".to_owned()),
            "frame" if frames.methods.contains(&func.name) && func.type_name().is_some_and(|owner| frames.owners.contains(&owner)) => Ok(()),
            "frame" => Err("操作ごとの変える範囲の検査 (Operation::frame) に無いのに @frame としている".to_owned()),
            "rollback" if matches!(key, Key::Fail | Key::Refuse) => self.test(arg),
            "rollback" => Err("@rollback は「失敗」か「拒む」(書き込みを戻すことを確かめる試験) にだけ使う".to_owned()),
            "capacity" if key == Key::Frame && arg.is_empty() => Ok(()),
            "capacity" => Err("@capacity は「変える」にだけ、名前を付けずに使う".to_owned()),
            "type" | "caller" if key == Key::Pre => Ok(()),
            "type" => Err("@type は「前」(型が守る呼ぶ側の責任) にだけ使う".to_owned()),
            "caller" => Err("@caller は「前」(確かめずに呼ぶ側に任せること) にだけ使う".to_owned()),
            other => Err(format!("知らない証拠の種類 @{other}")),
        }
    }
}

impl Evidence {
    /// `@test(arg)` が一つの試験を指すか。`arg` は試験の関数の名前か、試験の識別 (`crate::binary module::name`)。
    /// 同じ名前の試験が複数あれば、名前だけでは指さない。
    fn test(&self, arg: &str) -> Result<(), String> {
        if arg.contains(' ') {
            return if self.test_ids.contains(arg) { Ok(()) } else { Err(format!("試験 `{arg}` が無い (crate::binary module::name で書く)")) };
        }
        match self.tests.get(arg).map(Vec::as_slice).unwrap_or_default() {
            [] => Err(format!("試験 `{arg}` が無い")),
            [_] => Ok(()),
            many => {
                let some: Vec<&str> = many.iter().take(3).map(String::as_str).collect();
                Err(format!("試験 `{arg}` は {} 個ある。crate・binary・module を含む識別で一つを指す (例: {some:?})", many.len()))
            }
        }
    }
}

/// 属性 `mark` (`#[test]` など) の付いた関数の名前。試験の中の補助の関数は試験ではない。
pub(super) fn marked_fns(text: &str, mark: &str) -> Vec<String> {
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

/// 範囲の中の trait の実装 `func` の本体が変えうる場所が、trait `name` の宣言の「変える」の中にあるか。
fn check_impl_frame(funcs: &Funcs, func: &Func, name: &str, unique: &BTreeSet<String>, report: &mut Report) {
    let declared = funcs.named(&func.name).find(|decl| matches!(&decl.owner, Owner::TraitDecl(owner) if owner == name));
    // 宣言に契約がまだ無ければ、宣言の側で知らせる。
    let Some(declared) = declared.filter(|declared| declared.contract.is_some()) else { return };
    let places = match frame_of(declared).map(frame_places) {
        Some(Ok(places)) => places,
        // 宣言の書き方の誤りは宣言の側で知らせる。「変える」が無ければ、何も変えない約束。
        Some(Err(_)) => return,
        None => Vec::new(),
    };
    // 宣言の引数の名前を、実装の引数の名前に移す。
    let renamed: Vec<Place> = places
        .iter()
        .map(|place| {
            let at = declared.params.iter().position(|(param, _, _)| *param == place.base);
            let base = at.and_then(|at| func.params.get(at)).map_or_else(|| place.base.clone(), |(param, _, _)| param.clone());
            Place { base, field: place.field.clone() }
        })
        .collect();
    let mut flow = Flow::new(funcs, func, unique);
    if let Some(body) = &func.body {
        let _ = flow.block(body, false, true);
    }
    for write in &flow.writes {
        if !renamed.iter().any(|place| place.covers(write)) {
            report.add(&func.path, func.line, format!("{}: 本体が {} を変えうるのに、trait の宣言 {name}::{} の「変える」に無い", func.shown(), write.shown(), func.name));
        }
    }
}

/// 関数の契約を一つ確かめる。
pub(super) fn check_func(funcs: &Funcs, func: &Func, evidence: &Evidence, setting: &Setting<'_>, unique: &BTreeSet<String>, report: &mut Report) {
    let (demands, frames) = (setting.demands, setting.frames);
    if let Owner::TraitImpl(name, _) = &func.owner {
        // 範囲の外の trait (標準ライブラリなど) の実装の契約は、その trait の文書が持つ。
        if !funcs.traits.contains(name) {
            return;
        }
        // 範囲の中の trait の実装は、宣言の契約に従う。本体が変えうる場所は、宣言の「変える」の中に
        // なければならない (引数は位置で対応させる)。
        check_impl_frame(funcs, func, name, unique, report);
        // 実装が自分の契約を書いたなら、それも本体と合わなければならない (宣言より細かい約束が古くならない)。
        if func.contract.is_none() {
            return;
        }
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
    // 「前」は呼ぶ側に求めることがあるときだけ書く。無ければ「なし」で、「前: なし」と書く形は一つにするため拒む。
    let pre = contract.get(Key::Pre).cloned();
    if let Some(none) = pre.as_ref().filter(|pre| pre.is_none()) {
        report.add(&func.path, none.line, format!("{}: 「前: なし」は書かない (「前」が無ければ「なし」)", func.shown()));
    }
    let post = need(Key::Post, report);
    let refuse = if func.result || func.option { need(Key::Refuse, report) } else { contract.get(Key::Refuse).cloned() };
    // 本体の書き込みと、失敗の経路。
    let mut flow = Flow::new(funcs, func, unique);
    if let Some(body) = &func.body {
        let _ = flow.block(body, false, true);
    }
    let writes = flow.writes.clone();
    if crate::flow::capacity_only(func) && flow.beyond_capacity {
        report.add(&func.path, func.line, format!("{}: 「変える」が @capacity (容量だけを増やす) なのに、容量の他を変える", func.shown()));
    }
    if func.lends && flow.plain && !func.takes_guard {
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
        let rolled_back = refuse.evidence().iter().any(|(kind, _)| kind == "rollback");
        if !flow.late_exits.is_empty() && !rolled_back {
            let lines: Vec<String> = flow.late_exits.iter().map(usize::to_string).collect();
            report.add(&func.path, refuse.line, format!("{}: 「拒む」が `None` のとき何も変えないと言うのに、書き込みの後に `None` で抜ける (行 {})", func.shown(), lines.join(", ")));
        }
    }
    let fail = if func.result && !writes.is_empty() { need(Key::Fail, report) } else { contract.get(Key::Fail).cloned() };
    if let Some(fail) = &fail {
        check_fail(func, &flow, frame.as_ref(), fail, report);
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
    check_evidence(func, contract, evidence, frames, [pre.as_ref(), post.as_ref(), fail.as_ref()], report);
    // 篩型の仕様が入力を絞るなら、「前」はそれを指す。
    if let Some(spec) = &func.flux {
        let inputs = spec.split("->").next().unwrap_or("");
        let narrows = inputs.contains("requires") || inputs.matches('{').count() > 0;
        if narrows && !pre.as_ref().is_some_and(|pre| pre.evidence().iter().any(|(kind, _)| kind == "flux")) {
            report.add(&func.path, func.line, format!("{}: 篩型の仕様が入力を絞っているのに、「前」が @flux でそれを指していない", func.shown()));
        }
    }
}

/// 「失敗」が、本体の失敗の経路と「変える」に合う。
pub(super) fn check_fail(func: &Func, flow: &Flow<'_>, frame: Option<&Clause>, fail: &Clause, report: &mut Report) {
    let plain = fail.plain();
    if plain == UNCHANGED {
        // 試験・証明・変える範囲の検査 (@test/@kani/@frame) は、この順序の検査を外さない。書き込みを戻す作りだけが、
        // 戻すことを確かめる試験 (@rollback) を添えて外せる (レビュー e1a4c2c §2.7)。
        let rolled_back = fail.evidence().iter().any(|(kind, _)| kind == "rollback");
        if !flow.late_exits.is_empty() && !rolled_back {
            let lines: Vec<String> = flow.late_exits.iter().map(usize::to_string).collect();
            report.add(
                &func.path,
                fail.line,
                format!("{}: 「失敗: 何も変えない」なのに、書き込みの後に失敗で抜ける (行 {})。先に確かめてから変えるか、戻す作りなら戻すことを確かめる試験を @rollback(..) で添える", func.shown(), lines.join(", ")),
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

/// 証拠の印が実在し、公開の関数の約束には確かめているものの印がある。
pub(super) fn check_evidence(func: &Func, contract: &Contract, evidence: &Evidence, frames: Frames<'_>, clauses: [Option<&Clause>; 3], report: &mut Report) {
    let [pre, post, fail] = clauses;
    for clause in &contract.clauses {
        for (kind, arg) in clause.evidence() {
            if let Err(why) = evidence.check(&kind, &arg, clause.key, func, frames) {
                report.add(&func.path, clause.line, format!("{}: 「{}」の証拠: {why}", func.shown(), clause.key.word()));
            }
        }
    }
    if func.public {
        let wants = [post, fail, contract.get(Key::Order)];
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
}

pub(super) fn check_places(func: &Func, funcs: &Funcs, places: &[Place], line: usize, report: &mut Report) {
    for place in places {
        if place.base == OUTSIDE_FILES && place.field.is_none() {
            continue;
        }
        let known_base = if place.base == "self" { func.receiver != Receiver::None && func.receiver != Receiver::Value } else { func.params.iter().any(|(name, _, _)| *name == place.base) };
        if !known_base {
            report.add(&func.path, line, format!("{}: 「変える」の {} は self でも引数でもない", func.shown(), place.shown()));
            continue;
        }
        let ty = if place.base == "self" { func.type_name().map(str::to_owned) } else { func.params.iter().find(|(name, _, _)| *name == place.base).map(|(_, ty, _)| ty.clone()) };
        if let (Some(field), Some(fields)) = (&place.field, ty.as_ref().and_then(|ty| funcs.fields_of(&func.path, ty)))
            && !fields.iter().any(|(name, _)| name == field) {
                report.add(&func.path, line, format!("{}: 「変える」の {} という欄は無い", func.shown(), place.shown()));
            }
    }
}

/// 範囲の全ての関数の契約を確かめる。契約の無い関数を咎めない例外 (書き終えていないファイルの一覧) は
/// 無い: 契約を書き終えたファイルを、契約を外して例外へ戻すことはできない。
///
/// 呼び先の契約は、範囲のファイルと [`Setting::library`] の両方から読む。確かめるのは範囲の関数だけ。
pub fn check_all(repo: &Repo, files: &[(&str, &str)], setting: &Setting<'_>, report: &mut Report) {
    let funcs = Funcs::read(files.iter().chain(setting.library).copied(), report);
    let evidence = Evidence::gather(repo, setting.ledger, setting.verus, setting.tests, report);
    let unique = funcs.unique_methods();
    for func in funcs.funcs.iter().filter(|func| files.iter().any(|(path, _)| *path == func.path)) {
        check_func(&funcs, func, &evidence, setting, &unique, report);
    }
}

/// 推定した「変える」を使って、関数の本体をたどる。
pub(super) fn traced<'a>(funcs: &'a Funcs, func: &'a Func, unique: &'a BTreeSet<String>, inferred: &'a Inferred) -> Flow<'a> {
    let mut flow = Flow::new(funcs, func, unique);
    flow.inferred = Some(inferred);
    if let Some(body) = &func.body {
        let _ = flow.block(body, false, true);
    }
    flow
}

/// 全体を含む場所があれば、その中の欄を除く (`self` と `self.a` なら `self`)。
pub(super) fn minimal(places: BTreeSet<Place>) -> Vec<Place> {
    places.iter().filter(|place| !places.iter().any(|other| other != *place && other.covers(place))).cloned().collect()
}

/// 範囲の関数ごとに、本体から読んだ事実 (書き込みうる場所、失敗で抜ける位置) を一行ずつ返す。
/// 契約を書くときの下調べに使う。
#[must_use]
pub fn facts(files: &[(&str, &str)], only: &str) -> Vec<String> {
    let mut discard = Discard;
    let funcs = Funcs::read(files.iter().copied(), &mut discard);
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
    // `only` が `/` で終われば、その下の全てのファイル。
    for func in funcs.funcs.iter().filter(|func| func.path == only || (only.ends_with('/') && func.path.starts_with(only))) {
        let flow = traced(&funcs, func, &unique, &inferred);
        let writes: Vec<String> = minimal(flow.writes.clone()).iter().map(Place::shown).collect();
        let late: Vec<String> = flow.late_exits.iter().map(usize::to_string).collect();
        let kind = match (&func.owner, func.public) {
            (Owner::TraitImpl(name, _), _) if !funcs.traits.contains(name) => "外のtrait",
            (Owner::TraitImpl(..), _) => "範囲のtrait",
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

