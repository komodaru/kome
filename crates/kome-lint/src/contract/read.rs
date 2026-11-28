//! 関数を読み集める: 型の名前、返り値、貸すか、篩型の仕様、範囲から外す属性、関数の一覧。

use super::*;

/// 型の名前 (パスの最後の要素。参照と括弧を外す)。
pub(super) fn last_name(ty: &syn::Type) -> String {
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

pub(super) fn returns(output: &syn::ReturnType, name: &str) -> bool {
    match output {
        syn::ReturnType::Default => false,
        syn::ReturnType::Type(_, ty) => last_name(ty) == name,
    }
}

/// 戻り値の型が書き換えられる参照 (`&mut T`、`Option<&mut T>` など) を含むか。
pub(super) fn lends(output: &syn::ReturnType) -> bool {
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
pub(super) fn lent_ty(output: &syn::ReturnType) -> Option<String> {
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
pub(super) struct Names(pub(super) Vec<String>);

impl<'ast> Visit<'ast> for Names {
    fn visit_pat_ident(&mut self, ident: &'ast syn::PatIdent) {
        self.0.push(ident.ident.to_string());
        syn::visit::visit_pat_ident(self, ident);
    }
}

/// 型の中の `&mut` を探す。
pub(super) struct Lends(pub(super) bool);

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

/// `Some`、`Ok` など、値を包むだけの呼び出しか (最後の名前が大文字で始まる)。
pub(super) fn constructor(func: &syn::Expr) -> bool {
    let syn::Expr::Path(path) = func else { return false };
    path.path.segments.last().is_some_and(|segment| segment.ident.to_string().starts_with(|c: char| c.is_ascii_uppercase()))
}

/// 篩型の仕様の本文。
pub(super) fn flux_of(attrs: &[syn::Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| {
        let text = attr.meta.to_token_stream_string();
        let at = text.find("flux :: spec").or_else(|| text.find("flux :: sig"))?;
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
}

impl Collect<'_> {
    pub(super) fn push(&mut self, sig: &syn::Signature, attrs: &[syn::Attribute], vis: &syn::Visibility, body: Option<&syn::Block>) {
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

    pub(super) fn method(&self, ty: &str, name: &str) -> Option<&Func> {
        self.funcs.iter().find(|func| func.type_name() == Some(ty) && func.name == name && !matches!(func.owner, Owner::TraitImpl(..)))
    }

    pub(super) fn free(&self, path: &str, name: &str) -> Option<&Func> {
        let same_file = self.funcs.iter().find(|func| func.owner == Owner::Free && func.name == name && func.path == path);
        same_file.or_else(|| {
            let mut found = self.funcs.iter().filter(|func| func.owner == Owner::Free && func.name == name);
            let first = found.next()?;
            found.next().is_none().then_some(first)
        })
    }

    pub(super) fn unique_methods(&self) -> BTreeSet<String> {
        self.funcs.iter().filter(|func| func.receiver == Receiver::Unique).map(|func| func.name.clone()).collect()
    }
}
