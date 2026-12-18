//! 関数を読み集める: 型の名前、返り値、貸すか、篩型の仕様、範囲から外す属性、関数の一覧。

use super::*;

/// 型の名前 (パスの最後の要素。参照と括弧を外す)。
/// 欄の型の名前。共有の参照 (`&T`) の欄は `&` を頭に付ける: その欄を通しては、内側の可変性でしか
/// 書き換えられない。
pub(super) fn field_type(ty: &syn::Type) -> String {
    if let syn::Type::Reference(reference) = ty && reference.mutability.is_none() {
        format!("&{}", last_name(&reference.elem))
    } else {
        last_name(ty)
    }
}

pub(super) fn last_name(ty: &syn::Type) -> String {
    match ty {
        syn::Type::Path(path) => {
            let Some(segment) = path.path.segments.last() else { return String::new() };
            // `Box<T>` などの指すだけの入れ物は、メソッドの呼び出しが中の `T` へ届く。
            let pointer = ["Box", "Rc", "Arc"].contains(&segment.ident.to_string().as_str());
            if let (true, syn::PathArguments::AngleBracketed(args)) = (pointer, &segment.arguments)
                && let Some(syn::GenericArgument::Type(inner)) = args.args.first() {
                    return last_name(inner);
                }
            segment.ident.to_string()
        }
        syn::Type::Reference(reference) => last_name(&reference.elem),
        syn::Type::Paren(paren) => last_name(&paren.elem),
        syn::Type::Group(group) => last_name(&group.elem),
        syn::Type::Slice(_) => "[]".to_owned(),
        // trait の object (`dyn Meter`) は、その trait の名前 (メソッドはその trait の宣言で読む)。
        syn::Type::TraitObject(object) => object
            .bounds
            .iter()
            .find_map(|bound| match bound {
                syn::TypeParamBound::Trait(bound) => bound.path.segments.last().map(|segment| segment.ident.to_string()),
                syn::TypeParamBound::Lifetime(_) | syn::TypeParamBound::PreciseCapture(_) | syn::TypeParamBound::Verbatim(_) | _ => None,
            })
            .unwrap_or_default(),
        syn::Type::Array(_)
        | syn::Type::BareFn(_)
        | syn::Type::ImplTrait(_)
        | syn::Type::Infer(_)
        | syn::Type::Macro(_)
        | syn::Type::Never(_)
        | syn::Type::Ptr(_)
        | syn::Type::Tuple(_)
        | syn::Type::Verbatim(_) => String::new(),
        _ => String::new(),
    }
}

pub(super) fn returns(output: &syn::ReturnType, name: &str) -> bool {
    match output {
        syn::ReturnType::Default => false,
        syn::ReturnType::Type(_, ty) => last_name(ty) == name,
    }
}

/// 戻り値の型が書き換えられる参照 (`&mut T`、`Option<&mut T>`、錠の guard など) を含むか。
/// `guards` は、そのファイルで guard の別名として定義した型の名前 (`type Guard<'a> = MutexGuard<'a, S>`)。
pub(super) fn lends(output: &syn::ReturnType, guards: &BTreeSet<String>) -> bool {
    match output {
        syn::ReturnType::Default => false,
        syn::ReturnType::Type(_, ty) => lends_type(ty, guards),
    }
}

/// 戻り値の型が共有の参照 (`&T`、`Option<&T>`、`Result<&T, E>`) を含むか。共有の参照でも、指す先に内側の
/// 可変性 (原子変数、`Cell`、錠) があれば、呼んだ側がそれを通して受け手の中を書き換えられる。
pub(super) fn shares(output: &syn::ReturnType) -> bool {
    let syn::ReturnType::Type(_, ty) = output else { return false };
    let mut found = Shares(false);
    found.visit_type(ty);
    found.0
}

/// 共有の参照を探す。
struct Shares(bool);

impl<'ast> Visit<'ast> for Shares {
    fn visit_type_reference(&mut self, reference: &'ast syn::TypeReference) {
        self.0 |= reference.mutability.is_none();
        syn::visit::visit_type_reference(self, reference);
    }
}

/// 型が書き換えられる参照を中に持つか (`&mut T`、`IterMut`、`RefMut`、錠の guard と、その別名)。
pub(super) fn lends_type(ty: &syn::Type, guards: &BTreeSet<String>) -> bool {
    let mut found = Lends { found: false, guards };
    found.visit_type(ty);
    found.found
}

/// 値の型が錠の guard (かその別名) そのものか。`impl FnMut` などは値で受け取っても書き換えない。
pub(super) fn guard_type(ty: &syn::Type, guards: &BTreeSet<String>) -> bool {
    let syn::Type::Path(path) = ty else { return false };
    path.path.segments.last().is_some_and(|segment| {
        let name = segment.ident.to_string();
        GUARD_TYPES.contains(&name.as_str()) || guards.contains(&name)
    })
}

/// 書き込める guard を返す錠の型 (`lock()` などの戻り値)。中身を `*guard = ..` で書き換えられる。
pub(super) const GUARD_TYPES: [&str; 4] = ["MutexGuard", "RwLockWriteGuard", "MappedMutexGuard", "MappedRwLockWriteGuard"];

/// 一つの crate の全てのファイルの、書き換えられる参照を中に持つ型の別名 (`type Guard<'a> = MutexGuard<'a, S>`) と、
/// それを一つだけ包む tuple の構造体 (`struct Waited<'a>(Result<Guard<'a>, E>)`、[`wrapped`])。別名を定義した
/// ファイルと使うファイルが違っても (`caught.rs` の `Guard` を `lib.rs` の `Waited` が包む)、同じに見つける。
pub(super) fn lending_aliases_of(files: &[&syn::File]) -> BTreeSet<String> {
    let mut aliases = BTreeSet::new();
    // 別名の別名も見つかるまで繰り返す (別名の数より多くは回らない)。
    loop {
        let before = aliases.len();
        for item in files.iter().flat_map(|file| file.items.iter()) {
            if let syn::Item::Type(alias) = item
                && lends_type(&alias.ty, &aliases) {
                    aliases.insert(alias.ident.to_string());
                }
            if let Some(name) = wrapped(item, &aliases) {
                aliases.insert(name);
            }
        }
        if aliases.len() == before {
            return aliases;
        }
    }
}

/// `item` が、書き換えられる参照を中に持つ値を一つだけ包む tuple の構造体なら、その名前。
fn wrapped(item: &syn::Item, guards: &BTreeSet<String>) -> Option<String> {
    let syn::Item::Struct(item) = item else { return None };
    let syn::Fields::Unnamed(fields) = &item.fields else { return None };
    let mut fields = fields.unnamed.iter();
    let (Some(only), None) = (fields.next(), fields.next()) else { return None };
    lends_type(&only.ty, guards).then(|| item.ident.to_string())
}

/// 戻り値の `&mut T` の `T` の名前。`Result` と `Option` の中も見る。
pub(super) fn lent_ty(output: &syn::ReturnType) -> Option<String> {
    fn inner(ty: &syn::Type) -> Option<String> {
        if let syn::Type::Reference(reference) = ty && reference.mutability.is_some() {
            Some(last_name(&reference.elem))
        } else if let syn::Type::Path(path) = ty {
            let segment = path.path.segments.last()?;
            let wrapper = segment.ident == "Result" || segment.ident == "Option";
            let syn::PathArguments::AngleBracketed(args) = &segment.arguments else { return None };
            let first = args.args.first()?;
            if let syn::GenericArgument::Type(ty) = first
                && wrapper
            {
                inner(ty)
            } else {
                None
            }
        } else {
            None
        }
    }
    match output {
        syn::ReturnType::Default => None,
        syn::ReturnType::Type(_, ty) => inner(ty),
    }
}

/// パターンが束縛する名前。
pub(super) struct Names(pub(super) Vec<String>);

impl<'ast> Visit<'ast> for Names {
    fn visit_pat_ident(&mut self, ident: &'ast syn::PatIdent) {
        self.0.push(ident.ident.to_string());
        syn::visit::visit_pat_ident(self, ident);
    }
}

/// 型の中の `&mut` を探す。
pub(super) struct Lends<'g> {
    found: bool,
    guards: &'g BTreeSet<String>,
}

impl<'ast> Visit<'ast> for Lends<'_> {
    fn visit_type_reference(&mut self, reference: &'ast syn::TypeReference) {
        self.found |= reference.mutability.is_some();
        syn::visit::visit_type_reference(self, reference);
    }

    /// `IterMut`、`RefMut` など、書き換えられる参照を中に持つ型。錠の guard と、その別名。
    fn visit_path_segment(&mut self, segment: &'ast syn::PathSegment) {
        let name = segment.ident.to_string();
        self.found |= name.ends_with("Mut") || GUARD_TYPES.contains(&name.as_str()) || self.guards.contains(&name);
        syn::visit::visit_path_segment(self, segment);
    }
}

/// `Some`、`Ok` など、値を包むだけの呼び出しか (最後の名前が大文字で始まる)。
pub(super) fn constructor(func: &syn::Expr) -> bool {
    let syn::Expr::Path(path) = func else { return false };
    path.path.segments.last().is_some_and(|segment| segment.ident.to_string().starts_with(|c: char| c.is_ascii_uppercase()))
}

/// 篩型の仕様の本文。
/// 一つだけのもの。無いか二つ以上なら `None`。
fn only<'a>(mut found: impl Iterator<Item = &'a Func>) -> Option<&'a Func> {
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// ファイル `path` の crate の名前 (`crates/<名前>/` の名前。外なら空)。
pub(super) fn crate_of(path: &str) -> &str {
    path.strip_prefix("crates/").and_then(|rest| rest.split('/').next()).unwrap_or("")
}

/// ファイル `path` の crate の中の型 `ty` の、欄の表の鍵。
pub(super) fn scoped(path: &str, ty: &str) -> String {
    format!("{}::{ty}", crate_of(path))
}

pub(super) fn flux_of(attrs: &[syn::Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| {
        let text = attr.meta.to_token_stream_string();
        let at = ["flux :: spec", "flux :: sig", "flux_rs :: spec", "flux_rs :: sig"].iter().find_map(|needle| text.find(needle))?;
        Some(text.get(at..).unwrap_or("").to_owned())
    })
}

pub(super) fn excluded(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let path = attr.path();
        path.is_ident("test")
            || path.segments.iter().map(|segment| segment.ident.to_string()).collect::<Vec<_>>() == ["kani", "proof"]
            || (path.is_ident("cfg") && attr.parse_args::<syn::Meta>().is_ok_and(|condition| holds_outside_tests(&condition) == Holds::Never || deliberately_broken(&condition)))
    })
}

/// 検査器が誤りを検出することを確かめるために、わざと誤って書いた定義の cfg (`flux_broken` など)。
pub(super) fn deliberately_broken(condition: &syn::Meta) -> bool {
    condition.path().get_ident().is_some_and(|ident| ident.to_string().ends_with("_broken"))
}

pub(super) fn public(vis: &syn::Visibility) -> bool {
    matches!(vis, syn::Visibility::Public(_))
}

pub(super) struct Collect<'a> {
    path: &'a str,
    owner: Vec<Owner>,
    funcs: Vec<Func>,
    fields: Fields,
    traits: BTreeSet<String>,
    full_fields: BTreeMap<(String, String), String>,
    /// このファイルの、書き換えられる参照を中に持つ型の別名。
    guards: BTreeSet<String>,
    /// `macro_rules!` の中で宣言した型のうち、そのマクロが `&mut self` のメソッドを作らないもの。
    shared_only: BTreeSet<String>,
}

impl Collect<'_> {
    pub(super) fn push(&mut self, sig: &syn::Signature, attrs: &[syn::Attribute], vis: &syn::Visibility, body: Option<&syn::Block>) {
        let mut receiver = Receiver::None;
        let mut params = Vec::new();
        let mut full_params = Vec::new();
        let mut shared_params = BTreeSet::new();
        for input in &sig.inputs {
            match input {
                syn::FnArg::Receiver(taken) => {
                    receiver = match (&taken.reference, taken.mutability) {
                        (Some(_), Some(_)) => Receiver::Unique,
                        (Some(_), None) => Receiver::Shared,
                        (None, _) => if let syn::Type::Reference(reference) = &*taken.ty && reference.mutability.is_some() {
                            Receiver::Unique
                        } else if let syn::Type::Reference(_) = &*taken.ty {
                            Receiver::Shared
                        } else {
                            Receiver::Value
                        },
                    };
                }
                syn::FnArg::Typed(typed) => {
                    let name = if let syn::Pat::Ident(ident) = &*typed.pat {
                        ident.ident.to_string()
                    } else {
                        String::new()
                    };
                    // 値で受け取った guard (`mut guard: Guard<'_>`) も、錠の中身を書き換えられる。
                    let unique = matches!(&*typed.ty, syn::Type::Reference(reference) if reference.mutability.is_some())
                        || guard_type(&typed.ty, &self.guards);
                    if matches!(&*typed.ty, syn::Type::Reference(reference) if reference.mutability.is_none()) {
                        shared_params.insert(name.clone());
                    }
                    params.push((name, last_name(&typed.ty), unique));
                    full_params.push(quote::ToTokens::to_token_stream(&typed.ty).to_string());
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
            full_params,
            returned: match &sig.output {
                syn::ReturnType::Default => None,
                syn::ReturnType::Type(_, ty) => Some(field_type(ty)),
            },
            shared_params,
            result: returns(&sig.output, "Result"),
            option: returns(&sig.output, "Option"),
            lends: lends(&sig.output, &self.guards),
            shares: shares(&sig.output),
            takes_guard: sig.inputs.iter().any(|input| matches!(input, syn::FnArg::Typed(typed) if guard_type(&typed.ty, &self.guards))),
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
            .filter_map(|field| Some((field.ident.as_ref()?.to_string(), field_type(&field.ty))))
            .collect();
        let ty = scoped(self.path, &node.ident.to_string());
        for field in &node.fields {
            if let Some(name) = &field.ident {
                self.full_fields.insert((ty.clone(), name.to_string()), quote::ToTokens::to_token_stream(&field.ty).to_string());
            }
        }
        self.fields.insert(ty, fields);
    }

    fn visit_item_macro(&mut self, node: &'ast syn::ItemMacro) {
        if node.mac.path.is_ident("macro_rules") {
            let (declared, unique) = macro_types(node.mac.tokens.clone());
            if !unique {
                self.shared_only.extend(declared);
            }
        }
        visit::visit_item_macro(self, node);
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

/// `macro_rules!` の本体の字句から、宣言する構造体の名前 (`struct Name`) と、`&mut self` を
/// どこかに書くか (書くなら、そのマクロが作るメソッドのどれかが受け手を変えうる) を読む。
/// メソッドの名前はマクロの引数 (`$name`) で決まり読めないので、型ごとにまとめて決める。
pub(crate) fn macro_types(tokens: proc_macro2::TokenStream) -> (Vec<String>, bool) {
    fn walk(tokens: proc_macro2::TokenStream, flat: &mut Vec<proc_macro2::TokenTree>) {
        for tree in tokens {
            match tree {
                proc_macro2::TokenTree::Group(group) => walk(group.stream(), flat),
                other @ (proc_macro2::TokenTree::Ident(_) | proc_macro2::TokenTree::Punct(_) | proc_macro2::TokenTree::Literal(_)) => flat.push(other),
            }
        }
    }
    let mut flat = Vec::new();
    walk(tokens, &mut flat);
    let word = |tree: Option<&proc_macro2::TokenTree>, expected: &str| matches!(tree, Some(proc_macro2::TokenTree::Ident(ident)) if ident == expected);
    let mut declared = Vec::new();
    let mut unique = false;
    for (at, tree) in flat.iter().enumerate() {
        if word(Some(tree), "struct") && let Some(proc_macro2::TokenTree::Ident(name)) = flat.get(at.saturating_add(1)) {
            declared.push(name.to_string());
        }
        if matches!(tree, proc_macro2::TokenTree::Punct(punct) if punct.as_char() == '&') && word(flat.get(at.saturating_add(1)), "mut") && word(flat.get(at.saturating_add(2)), "self") {
            unique = true;
        }
    }
    (declared, unique)
}

/// `use` の木 `tree` の葉 (使える名前) を、最初の段の名前 `root` と組にして `found` に渡す。`self` の葉は
/// その上の段の名前になる。
fn use_leaves(tree: &syn::UseTree, root: Option<&str>, found: &mut impl FnMut(String, String)) {
    match tree {
        syn::UseTree::Path(path) => {
            let ident = path.ident.to_string();
            use_leaves(&path.tree, Some(root.unwrap_or(&ident)), found);
        }
        syn::UseTree::Name(name) => {
            let ident = name.ident.to_string();
            if ident != "self" {
                found(root.unwrap_or(&ident).to_owned(), ident);
            }
        }
        syn::UseTree::Rename(rename) => {
            let ident = rename.ident.to_string();
            found(root.unwrap_or(&ident).to_owned(), rename.rename.to_string());
        }
        syn::UseTree::Glob(_) => {}
        syn::UseTree::Group(group) => {
            for tree in &group.items {
                use_leaves(tree, root, found);
            }
        }
    }
}

impl Funcs {
    /// 名前が `name` の関数 (読んだ順)。
    pub(super) fn named<'s>(&'s self, name: &str) -> impl Iterator<Item = &'s Func> + Clone + 's {
        self.by_name.get(name).into_iter().flatten().filter_map(|at| self.funcs.get(*at))
    }

    /// `files` を読む。読めないファイルは `report` に書く。
    pub fn read<'a>(files: impl Iterator<Item = (&'a str, &'a str)>, report: &mut Report) -> Funcs {
        let mut all = Funcs::default();
        let mut uses: Vec<(String, String, String)> = Vec::new();
        let mut parsed = Vec::new();
        for (path, text) in files {
            let file = match report.parsed(text) {
                Ok(file) => file,
                Err(error) => {
                    report.add(path, 1, format!("構文を読めない: {error}"));
                    continue;
                }
            };
            if file.attrs.iter().any(|attr| excluded(std::slice::from_ref(attr))) {
                continue;
            }
            parsed.push((path, file));
        }
        // guard の別名は crate ごとに集める (別のファイルで定義した別名も、同じ crate の中では同じ型)。
        let mut by_crate: BTreeMap<&str, Vec<&syn::File>> = BTreeMap::new();
        for (path, file) in &parsed {
            by_crate.entry(crate_of(path)).or_default().push(&**file);
        }
        let aliases: BTreeMap<&str, BTreeSet<String>> = by_crate.iter().map(|(name, files)| (*name, lending_aliases_of(files))).collect();
        for (path, file) in parsed {
            let guards = aliases.get(crate_of(path)).cloned().unwrap_or_default();
            let mut collect = Collect { path, owner: Vec::new(), funcs: Vec::new(), fields: Fields::new(), traits: BTreeSet::new(), full_fields: BTreeMap::new(), guards, shared_only: BTreeSet::new() };
            collect.visit_file(&file);
            all.funcs.extend(collect.funcs);
            all.fields.extend(collect.fields);
            all.traits.extend(collect.traits);
            all.full_fields.extend(collect.full_fields);
            all.shared_only.extend(collect.shared_only);
            for item in &file.items {
                if let syn::Item::Use(item) = item {
                    use_leaves(&item.tree, None, &mut |root, name| uses.push((path.to_owned(), root, name)));
                }
            }
        }
        for (at, func) in all.funcs.iter().enumerate() {
            all.by_name.entry(func.name.clone()).or_default().push(at);
            if let Some(owner) = func.type_name() {
                all.owners.insert(owner.to_owned());
            }
        }
        let scope: BTreeSet<String> = all.funcs.iter().map(|func| crate_of(&func.path).replace('-', "_")).collect();
        for (path, root, name) in uses {
            let inside = scope.contains(&root) || ["crate", "self", "super", "std", "core", "alloc"].contains(&root.as_str());
            if !inside {
                all.imported.entry(path).or_default().insert(name);
            }
        }
        all
    }

    /// `from` (ファイル) が範囲の外の crate から `use` した名前か。
    pub(super) fn imported(&self, from: &str, ty: &str) -> bool {
        self.imported.get(from).is_some_and(|names| names.contains(ty))
    }

    /// `from` (ファイル) から見た型 `ty` のメソッド `name`。同じ crate の型を先に探し、無ければ他の crate の
    /// 同じ名前の型 (依存する crate の型) から一つだけのものを使う。
    pub(super) fn method(&self, from: &str, ty: &str, name: &str) -> Option<&Func> {
        if self.imported(from, ty) {
            return None;
        }
        let mut found = self.named(name).filter(|func| func.type_name() == Some(ty) && !matches!(func.owner, Owner::TraitImpl(..)));
        let same = found.clone().find(|func| crate_of(&func.path) == crate_of(from));
        same.or_else(|| {
            let first = found.next()?;
            found.next().is_none().then_some(first)
        })
    }

    /// `from` (ファイル) から見た型 `ty` の欄。同じ crate の型を先に探し、無ければ他の crate の同じ名前の
    /// 型から一つだけのものを使う (同じ名前の型が crate ごとにある: sake-cpu と sake-ssa の `Regs` など)。
    pub(super) fn fields_of(&self, from: &str, ty: &str) -> Option<&Vec<(String, String)>> {
        if self.imported(from, ty) {
            return None;
        }
        self.fields.get(&scoped(from, ty)).or_else(|| {
            let suffix = format!("::{ty}");
            let mut found = self.fields.iter().filter(|(key, _)| key.ends_with(&suffix)).map(|(_, fields)| fields);
            let first = found.next()?;
            found.next().is_none().then_some(first)
        })
    }

    /// `from` (ファイル) から見た型 `ty` の欄 `field` が、開いたファイル (`File`) を持つか。
    pub(super) fn holds_file(&self, from: &str, ty: &str, field: &str) -> bool {
        self.field_full(from, ty, field).is_some_and(|full| full.split(|c: char| !c.is_alphanumeric() && c != '_').any(|word| word == "File"))
    }

    /// `from` (ファイル) から見た型 `ty` の欄 `field` の型の全体の書き方。同じ名前の型が範囲に二つあれば読まない。
    pub(super) fn field_full(&self, from: &str, ty: &str, field: &str) -> Option<&str> {
        if self.imported(from, ty) {
            return None;
        }
        if let Some(full) = self.full_fields.get(&(scoped(from, ty), field.to_owned())) {
            return Some(full);
        }
        let suffix = format!("::{ty}");
        let mut found = self.full_fields.iter().filter(|((owner, name), _)| name == field && owner.ends_with(&suffix)).map(|(_, full)| full.as_str());
        let first = found.next()?;
        found.next().is_none().then_some(first)
    }

    /// `path` (ファイル) から呼んだ関数 `name`。同じファイルのものを先に探し、無ければ同じ crate に一つだけの
    /// もの、それも無ければ全体に一つだけのものを使う。
    pub(super) fn free(&self, path: &str, name: &str) -> Option<&Func> {
        let named = || self.named(name).filter(|func| func.owner == Owner::Free);
        named()
            .find(|func| func.path == path)
            .or_else(|| only(named().filter(|func| crate_of(&func.path) == crate_of(path))))
            .or_else(|| only(named()))
    }

    pub(super) fn unique_methods(&self) -> BTreeSet<String> {
        self.funcs.iter().filter(|func| func.receiver == Receiver::Unique).map(|func| func.name.clone()).collect()
    }
}
