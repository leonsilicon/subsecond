//! Tells an edit that stays inside its crate from one other crates can see.
//!
//! The first kind needs only its own crate recompiled: every dependent reaches its functions by their symbols. That holds
//! because [`ISOLATION_FLAGS`] keep rustc from copying a body into other crates on its own, which leaves the bodies it
//! must copy (generic, `const`, `#[inline]`, and those whose return type hides part of the body).

use quote::ToTokens;
use std::collections::{BTreeSet, HashMap, HashSet};
use syn::visit::Visit;
use syn::visit_mut::VisitMut;

/// Keeps ordinary function bodies out of a crate's metadata, and so out of its dependents. The bitcode is what
/// [`super::statics`] rewrites.
pub(crate) const ISOLATION_FLAGS: &[&str] = &[
    "-Zcross-crate-inline-threshold=never",
    "-Zinline-mir=no",
    "--emit=llvm-bc",
];

/// Who can tell a crate's old sources from its new ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Nobody outside the crate.
    Home,
    /// Only code written since, which may use what was added.
    Additions(Additions),
    /// Code already compiled against the crate.
    Interface,
}

/// Whether two versions of a file differ in nothing but the bodies of functions no other crate has a copy of.
pub(crate) fn only_bodies_differ(old: &syn::File, new: &syn::File) -> bool {
    let outline = |file: &syn::File| {
        let mut file = file.clone();
        Outline { copied: false }.visit_file_mut(&mut file);
        tokens(&file)
    };
    outline(old) == outline(new)
}

/// What a crate has gained, or changed while nobody else used it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Additions {
    pub names: BTreeSet<String>,
    /// Something is in use without being named, such as a trait's implementation.
    pub nameless: bool,
}

impl Additions {
    pub fn extend(&mut self, other: Additions) {
        self.names.extend(other.names);
        self.nameless |= other.nameless;
    }

    /// Whether the code may use any of it.
    pub fn used_by(&self, code: &str) -> bool {
        self.nameless
            || (self.names.iter().any(|name| code.contains(name.as_str()))
                && words(code).any(|word| self.names.contains(word)))
    }
}

/// How far the edits between two versions of all of a crate's files reach.
///
/// `used_elsewhere` tells whether any other crate's sources mention a name. A public function or constant that none
/// does is as good as private.
pub(crate) fn reach(
    old: &[syn::File],
    new: &[syn::File],
    used_elsewhere: impl Fn(&str) -> bool,
) -> Reach {
    let (old, new) = (pieces(old), pieces(new));
    let texts = |pieces: &[Piece]| pieces.iter().map(|it| it.tokens.clone()).collect();
    let (old_texts, new_texts): (HashSet<String>, HashSet<String>) = (texts(&old), texts(&new));
    let unused: HashSet<&str> = old
        .iter()
        .filter(|it| !new_texts.contains(&it.tokens))
        .chain(new.iter().filter(|it| !old_texts.contains(&it.tokens)))
        .filter(|it| it.public)
        .filter_map(|it| it.name.as_deref())
        .filter(|name| !used_elsewhere(name))
        .collect();

    let mut before = visible(&old, &unused);
    let mut added = Additions {
        names: unused.iter().map(|it| it.to_string()).collect(),
        nameless: false,
    };
    for (item, (count, ident)) in visible(&new, &unused) {
        match before.remove(item) {
            Some((was, _)) if was == count => {}
            Some(_) => return Reach::Interface,
            // A type that starts to need dropping is dropped by its dependents too.
            None if words(item).any(|word| word == "Drop") => return Reach::Interface,
            None => match ident {
                Some(ident) => _ = added.names.insert(ident.to_string()),
                None => added.nameless = true,
            },
        }
    }
    if !before.is_empty() {
        Reach::Interface
    } else if added != Additions::default() {
        Reach::Additions(added)
    } else {
        Reach::Home
    }
}

/// A piece of a crate, without the function bodies that stay in it.
struct Piece {
    tokens: String,
    /// What code has to call it to use it, for the pieces that only a name leads to.
    name: Option<String>,
    /// What it is called, if anything.
    ident: Option<String>,
    public: bool,
}

/// The pieces of a crate its dependents can see or hold a copy of, and how often each occurs.
///
/// A piece that only the crate itself can name counts once something visible mentions its name, such as a generic
/// function that uses a private constant: dependents have a copy of that function, and so of the constant.
fn visible<'a>(
    pieces: &'a [Piece],
    unused: &HashSet<&str>,
) -> HashMap<&'a str, (usize, Option<&'a str>)> {
    let (mut found, mut private): (Vec<&Piece>, Vec<&Piece>) = pieces.iter().partition(|it| {
        it.name
            .as_deref()
            .is_none_or(|name| it.public && !unused.contains(name))
    });
    let mut seen = HashMap::new();
    let mut mentioned = HashSet::new();
    while !found.is_empty() {
        for piece in found.drain(..) {
            mentioned.extend(words(&piece.tokens));
            seen.entry(piece.tokens.as_str())
                .or_insert((0, piece.ident.as_deref()))
                .0 += 1;
        }
        (found, private) = private.into_iter().partition(|it| {
            it.name
                .as_deref()
                .is_some_and(|name| mentioned.contains(name))
        });
    }
    seen
}

fn pieces(files: &[syn::File]) -> Vec<Piece> {
    let mut pieces = vec![];
    for file in files {
        let mut file = file.clone();
        Outline { copied: false }.visit_file_mut(&mut file);
        for attr in &file.attrs {
            pieces.push(Piece {
                tokens: tokens(attr),
                name: None,
                ident: None,
                public: true,
            });
        }
        collect("", file.items, &mut pieces);
    }
    pieces
}

fn collect(path: &str, items: Vec<syn::Item>, pieces: &mut Vec<Piece>) {
    for item in items {
        let (name, public) = match &item {
            syn::Item::Fn(it) if by_name(&it.attrs) => (Some(&it.sig.ident), is_public(&it.vis)),
            syn::Item::Const(it) if plain(&it.attrs) && it.ident != "_" => {
                (Some(&it.ident), is_public(&it.vis))
            }
            _ => (None, true),
        };
        let name = name.map(|it| it.to_string());
        let ident = match &item {
            syn::Item::Struct(it) => Some(it.ident.to_string()),
            syn::Item::Enum(it) => Some(it.ident.to_string()),
            syn::Item::Type(it) => Some(it.ident.to_string()),
            syn::Item::Static(it) => Some(it.ident.to_string()),
            syn::Item::Mod(it) => Some(it.ident.to_string()),
            _ => name.clone(),
        };
        match item {
            syn::Item::Use(it) => {
                let attrs: String = it.attrs.iter().map(tokens).collect();
                let start = format!("{path}{attrs} {} use ", tokens(&it.vis));
                imports(&start, None, &it.tree, is_public(&it.vis), pieces);
            }
            syn::Item::Mod(it) if it.content.is_some() && plain(&it.attrs) => {
                let path = format!("{path}{} mod {} :: ", tokens(&it.vis), it.ident);
                collect(&path, it.content.unwrap().1, pieces);
            }
            syn::Item::Impl(it) if plain(&it.attrs) => {
                let mut header = it.clone();
                header.items.clear();
                let header = format!("{path}{}", tokens(&header));
                for item in it.items {
                    let (name, public) = match &item {
                        syn::ImplItem::Fn(method)
                            if it.trait_.is_none() && by_name(&method.attrs) =>
                        {
                            (Some(method.sig.ident.to_string()), is_public(&method.vis))
                        }
                        _ => (None, true),
                    };
                    pieces.push(Piece {
                        tokens: format!("{header} {}", tokens(&item)),
                        ident: name.clone(),
                        name,
                        public,
                    });
                }
                if it.trait_.is_some() {
                    pieces.push(Piece {
                        tokens: header,
                        name: None,
                        ident: None,
                        public: true,
                    });
                }
            }
            item => pieces.push(Piece {
                tokens: format!("{path}{}", tokens(&item)),
                name,
                ident,
                public,
            }),
        }
    }
}

/// One piece for each name a `use` brings in.
fn imports(
    path: &str,
    parent: Option<&syn::Ident>,
    tree: &syn::UseTree,
    public: bool,
    pieces: &mut Vec<Piece>,
) {
    let name = match tree {
        syn::UseTree::Path(it) => {
            let path = format!("{path}{} :: ", it.ident);
            return imports(&path, Some(&it.ident), &it.tree, public, pieces);
        }
        syn::UseTree::Group(it) => {
            for tree in &it.items {
                imports(path, parent, tree, public, pieces);
            }
            return;
        }
        syn::UseTree::Name(it) if it.ident == "self" => parent,
        syn::UseTree::Name(it) => Some(&it.ident),
        // A trait without a name still brings its methods in, and nobody knows what a glob brings in.
        syn::UseTree::Rename(it) => Some(&it.rename).filter(|name| *name != "_"),
        syn::UseTree::Glob(_) => None,
    };
    let name = name.map(|it| it.to_string());
    pieces.push(Piece {
        tokens: format!("{path}{}", tokens(tree)),
        ident: name.clone(),
        name,
        public,
    });
}

fn tokens(it: &impl ToTokens) -> String {
    it.to_token_stream().to_string()
}

/// The identifiers in some code, those inside its string literals included: `format!` reads names there.
pub(crate) fn words(tokens: &str) -> impl Iterator<Item = &str> {
    tokens
        .split(|it: char| !it.is_alphanumeric() && it != '_')
        .filter(|word| !word.is_empty())
}

fn is_public(vis: &syn::Visibility) -> bool {
    matches!(vis, syn::Visibility::Public(_))
}

/// Whether only calls by name reach the function.
fn by_name(attrs: &[syn::Attribute]) -> bool {
    let exported = attrs.iter().any(|attr| {
        ["no_mangle", "export_name", "unsafe"]
            .iter()
            .any(|it| attr.path().is_ident(it))
    });
    !exported && plain_or_inline(attrs)
}

fn plain_or_inline(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .all(|attr| attr.path().is_ident("inline") || plain(std::slice::from_ref(attr)))
}

struct Outline {
    /// Inside something whose functions are copied into other crates, or that a macro rewrites.
    copied: bool,
}

impl Outline {
    fn within(&mut self, copied: bool, visit: impl FnOnce(&mut Self)) {
        let outer = self.copied;
        self.copied |= copied;
        visit(self);
        self.copied = outer;
    }

    fn function(&self, attrs: &[syn::Attribute], sig: &syn::Signature, block: &mut syn::Block) {
        if !self.copied && plain(attrs) && stays_home(sig) && self_contained(block) {
            block.stmts.clear();
        }
    }
}

impl VisitMut for Outline {
    fn visit_item_fn_mut(&mut self, item: &mut syn::ItemFn) {
        self.function(&item.attrs, &item.sig, &mut item.block);
    }

    fn visit_impl_item_fn_mut(&mut self, item: &mut syn::ImplItemFn) {
        self.function(&item.attrs, &item.sig, &mut item.block);
    }

    fn visit_item_impl_mut(&mut self, item: &mut syn::ItemImpl) {
        let copied = !plain(&item.attrs) || generic(&item.generics);
        self.within(copied, |it| syn::visit_mut::visit_item_impl_mut(it, item));
    }

    fn visit_item_mod_mut(&mut self, item: &mut syn::ItemMod) {
        self.within(!plain(&item.attrs), |it| {
            syn::visit_mut::visit_item_mod_mut(it, item)
        });
    }

    // A default method is compiled where the trait is implemented.
    fn visit_item_trait_mut(&mut self, _: &mut syn::ItemTrait) {}
}

fn generic(generics: &syn::Generics) -> bool {
    generics
        .params
        .iter()
        .any(|param| !matches!(param, syn::GenericParam::Lifetime(_)))
}

/// Whether every attribute is one that leaves the body to rustc and doesn't ask for it to be copied.
fn plain(attrs: &[syn::Attribute]) -> bool {
    const PLAIN: &[&str] = &[
        "allow",
        "cfg",
        "cold",
        "deny",
        "doc",
        "expect",
        "export_name",
        "forbid",
        "must_use",
        "no_mangle",
        "target_feature",
        "track_caller",
        "unsafe",
        "warn",
    ];
    attrs.iter().all(|attr| {
        let path = attr.path();
        PLAIN.iter().any(|name| path.is_ident(name))
            || path.segments.first().is_some_and(|it| it.ident == "clippy")
            || (path.is_ident("inline")
                && attr
                    .parse_args::<syn::Ident>()
                    .is_ok_and(|how| how == "never"))
    })
}

fn stays_home(sig: &syn::Signature) -> bool {
    struct ImplTrait(bool);
    impl Visit<'_> for ImplTrait {
        fn visit_type_impl_trait(&mut self, _: &syn::TypeImplTrait) {
            self.0 = true;
        }
    }
    let mut hidden = ImplTrait(false);
    hidden.visit_signature(sig);
    // An `async` function's body is part of the type it returns.
    !hidden.0 && sig.constness.is_none() && sig.asyncness.is_none() && !generic(&sig.generics)
}

/// Whether the body declares nothing that lives on outside it: a static keeps its value and layout across patches, and
/// an `impl` or macro reaches other code.
fn self_contained(block: &syn::Block) -> bool {
    struct Declares(bool);
    impl Visit<'_> for Declares {
        fn visit_item(&mut self, item: &syn::Item) {
            match item {
                syn::Item::Use(_) | syn::Item::Const(_) | syn::Item::Fn(_) => {
                    syn::visit::visit_item(self, item)
                }
                _ => self.0 = true,
            }
        }
        fn visit_macro(&mut self, mac: &syn::Macro) {
            self.0 |= mac
                .path
                .segments
                .last()
                .is_some_and(|it| it.ident == "thread_local");
        }
    }
    let mut declares = Declares(false);
    declares.visit_block(block);
    !declares.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn added(names: &[&str]) -> Reach {
        Reach::Additions(Additions {
            names: names.iter().map(|it| it.to_string()).collect(),
            nameless: names.is_empty(),
        })
    }

    fn edit(old: &str, new: &str) -> Reach {
        reach(
            &[syn::parse_file(old).unwrap()],
            &[syn::parse_file(new).unwrap()],
            |name| name != "unused",
        )
    }

    fn body_only(from: &str, to: &str, code: &str) -> bool {
        assert!(code.contains(from), "{code}");
        edit(code, &code.replace(from, to)) == Reach::Home
    }

    #[test]
    fn private_code_stays_home() {
        for (old, new) in [
            (
                "pub fn a() -> u8 { b() } fn b() -> u8 { 1 }",
                "pub fn a() -> u8 { b(2) } fn b(x: u8) -> u8 { x }",
            ),
            (
                "pub fn a() -> u8 { 1 }",
                "pub fn a() -> u8 { b() } fn b() -> u8 { 1 }",
            ),
            (
                "const A: f32 = 1.; pub fn a() -> f32 { A }",
                "const A: f32 = 2.; pub fn a() -> f32 { A }",
            ),
            (
                "pub(crate) const A: f32 = 1.;",
                "pub(crate) const A: f32 = 2.;",
            ),
            (
                "const A: f32 = 1.; const B: f32 = A;",
                "const A: f32 = 2.; const B: f32 = A;",
            ),
            (
                "use x::A; pub fn a() { A::b() }",
                "use x::{A, C}; pub fn a() { C::b() }",
            ),
            (
                "impl Foo { pub fn a(&self) {} }",
                "impl Foo { pub fn a(&self) { self.b() } fn b(&self) {} }",
            ),
            ("pub fn a() {} pub fn b() {}", "pub fn b() {} pub fn a() {}"),
            (
                "pub fn a() -> u8 { b(1) } fn b<T>(t: T) -> u8 { 1 }",
                "pub fn a() -> u8 { b(1) } fn b<T>(t: T) -> u8 { 2 }",
            ),
        ] {
            assert_eq!(edit(old, new), Reach::Home, "{old}");
        }
    }

    #[test]
    fn public_code_nobody_mentions_is_as_good_as_private() {
        for (old, new, reach) in [
            (
                "pub fn unused() { a() }",
                "pub fn unused() { b() }",
                Reach::Home,
            ),
            (
                "pub fn unused() {}",
                "pub fn unused(x: u8) {}",
                added(&["unused"]),
            ),
            (
                "pub const unused: u8 = 1;",
                "pub const unused: u8 = 2;",
                added(&["unused"]),
            ),
            (
                "pub use a::{b, unused};",
                "pub use a::{b};",
                added(&["unused"]),
            ),
            (
                "impl A { pub fn unused() {} }",
                "impl A {}",
                added(&["unused"]),
            ),
            ("pub use a::{b};", "pub use a::{b, c};", added(&["c"])),
            ("pub use a::A;", "pub use b::A;", Reach::Interface),
            ("use Tr as _;", "", Reach::Interface),
            (
                "pub struct unused(u8);",
                "pub struct unused(u16);",
                Reach::Interface,
            ),
            (
                "#[inline] pub fn b() { unused(1) } pub fn unused(x: u8) {}",
                "#[inline] pub fn b() { unused(1) } pub fn unused(x: u16) {}",
                Reach::Interface,
            ),
        ] {
            assert_eq!(edit(old, new), reach, "{old} -> {new}");
        }
    }

    #[test]
    fn private_code_dependents_copy_does_not() {
        for (old, new) in [
            (
                "const A: usize = 1; pub struct B([u8; A]);",
                "const A: usize = 2; pub struct B([u8; A]);",
            ),
            (
                "const A: u8 = 1; const B: u8 = A; pub const C: u8 = B;",
                "const A: u8 = 2; const B: u8 = A; pub const C: u8 = B;",
            ),
            (
                "const A: u8 = 1; pub fn a<T>(t: T) -> u8 { A }",
                "const A: u8 = 2; pub fn a<T>(t: T) -> u8 { A }",
            ),
            (
                "const A: u8 = 1; pub fn a<T>() -> String { format!(\"{A}\") }",
                "const A: u8 = 2; pub fn a<T>() -> String { format!(\"{A}\") }",
            ),
            (
                "fn b(x: u8) {} #[inline] pub fn a() { b(1) }",
                "fn b(x: u16) {} #[inline] pub fn a() { b(1) }",
            ),
            (
                "fn b<T>(t: T) {} impl<T> Foo<T> { pub fn a(t: T) { b(t) } }",
                "fn b<T>(t: T) { c() } impl<T> Foo<T> { pub fn a(t: T) { b(t) } }",
            ),
            ("use x::A; pub struct B(A);", "use y::A; pub struct B(A);"),
            ("use x::*; pub struct B(A);", "use y::*; pub struct B(A);"),
            (
                "struct A(u8); pub struct B(A);",
                "struct A(u16); pub struct B(A);",
            ),
            ("static A: u8 = 1;", "static A: u16 = 1;"),
            ("#[no_mangle] fn a() {}", "#[no_mangle] fn a(x: u8) {}"),
        ] {
            assert_eq!(edit(old, new), Reach::Interface, "{old}");
        }
    }

    #[test]
    fn new_public_code_is_an_addition() {
        for (old, new, reach) in [
            ("", "pub fn a() {}", added(&["a"])),
            (
                "struct A;",
                "struct A; impl Clone for A { fn clone(&self) -> A { A } }",
                added(&[]),
            ),
            (
                "impl A { pub fn a() {} }",
                "impl A { pub fn a() {} pub fn b() {} }",
                added(&["b"]),
            ),
            (
                "struct A;",
                "struct A; impl Drop for A { fn drop(&mut self) {} }",
                Reach::Interface,
            ),
            ("pub fn a() {}", "", Reach::Interface),
            ("pub fn a() {}", "pub fn a(x: u8) {}", Reach::Interface),
            (
                "pub const A: u8 = 1;",
                "pub const A: u8 = 2;",
                Reach::Interface,
            ),
        ] {
            assert_eq!(edit(old, new), reach, "{old} -> {new}");
        }
    }

    #[test]
    fn ordinary_bodies_stay_home() {
        for code in [
            "fn a() -> u8 { 1 }",
            "#[inline(never)] pub fn a(x: &str) -> u8 { 1 }",
            "/// Doc.\n#[must_use]\npub(crate) fn a<'a>(x: &'a u8) -> u8 { let f = |y: u8| y + 1; f(0) }",
            "impl Foo { fn a(&mut self) -> u8 { 1 } }",
            "impl Drop for Foo<u8> { fn drop(&mut self) { b(1) } }",
            "mod inner { impl<'a> Foo<'a> { pub fn a(&self) -> u8 { const K: u8 = 1; K } } }",
        ] {
            assert!(body_only("1", "2", code), "{code}");
        }
    }

    #[test]
    fn copied_bodies_do_not() {
        for code in [
            "pub fn a<T>(x: T) -> u8 { 1 }",
            "pub fn a<const N: usize>() -> u8 { 1 }",
            "pub fn a(x: impl Fn()) -> u8 { 1 }",
            "pub fn a(x: &impl Fn()) -> u8 { 1 }",
            "pub fn a() -> impl Fn() -> u8 { || 1 }",
            "pub fn a() -> Option<Box<impl Fn() -> u8>> { b(1) }",
            "pub async fn a() -> u8 { 1 }",
            "pub const fn a() -> u8 { 1 }",
            "#[inline] pub fn a() -> u8 { 1 }",
            "#[inline(always)] pub fn a() -> u8 { 1 }",
            "#[cfg_attr(all(), inline)] pub fn a() -> u8 { 1 }",
            "#[rexc::export] pub fn a() -> u8 { 1 }",
            "impl<T> Foo<T> { pub fn a(&self) -> u8 { 1 } }",
            "#[rexc::module] impl Foo { fn a(&self) -> u8 { 1 } }",
            "#[rexc::module] mod b { fn a() -> u8 { 1 } }",
            "trait Foo { fn a(&self) -> u8 { 1 } }",
            "pub const A: u8 = 1;",
            "static A: u8 = 1;",
            "struct A([u8; 1]);",
            "macro_rules! a { () => { 1 } }",
            "pub fn a() { static B: u8 = 1; }",
            "pub fn a() { thread_local! { static B: u8 = 1 } }",
            "pub fn a() { impl Foo { fn b() -> u8 { 1 } } }",
        ] {
            assert!(!body_only("1", "2", code), "{code}");
        }
    }

    #[test]
    fn a_new_signature_shows() {
        assert!(!body_only("u8", "u16", "pub fn a() -> u8 { 1 }"));
        assert!(!body_only("fn a", "pub fn a", "fn a() -> u8 { 1 }"));
        assert!(!body_only("pub fn b() {}", "", "fn a() {} pub fn b() {}"));
    }
}
