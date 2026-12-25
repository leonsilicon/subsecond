//! Whether an edit changes the shape of something the running program may hold.
//!
//! A patch replaces code, never data. A value made before it keeps the layout it was made with, so code compiled for
//! another layout would read the wrong bytes. Such an edit needs the program started again.

use quote::ToTokens;
use std::collections::HashMap;

/// The names of the types, statics and traits whose shape differs between two versions of the same files, and of the
/// constants for which `sizes_types` says that an array's length depends on them.
///
/// Something new is no problem, as nothing of it exists yet; nor is something gone, as only its own code still uses it.
/// The shapes of closures aren't looked at: one that was stored brings its own code along.
pub(crate) fn changed_shapes(
    old: &[syn::File],
    new: &[syn::File],
    sizes_types: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut changed = vec![];
    let (mut gone, mut added) = (HashMap::new(), HashMap::new());
    for (old, new) in old.iter().zip(new) {
        let (old, mut new) = (shapes(old), shapes(new));
        for (key, was) in old {
            match new.remove(&key) {
                Some(is) if is == was => {}
                Some(is) => changed.push((key, was, is)),
                None => _ = gone.insert(key, was),
            }
        }
        added.extend(new);
    }
    // Moved to another file.
    for (key, was) in gone {
        if let Some(is) = added.remove(&key).filter(|is| *is != was) {
            changed.push((key, was, is));
        }
    }
    let mut names: Vec<String> = changed
        .into_iter()
        .filter(|((kind, name), ..)| {
            *kind != Kind::Constant || sizes_types(name.rsplit("::").next().unwrap())
        })
        .map(|((_, name), ..)| name)
        .collect();
    names.sort();
    names
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Type,
    Static,
    Trait,
    Constant,
}

/// What decides the layout of each item, by its kind and its name with the modules around it.
fn shapes(file: &syn::File) -> HashMap<(Kind, String), String> {
    let mut shapes = HashMap::new();
    collect("", &file.items, &mut shapes);
    shapes
}

fn collect(path: &str, items: &[syn::Item], shapes: &mut HashMap<(Kind, String), String>) {
    let mut add = |kind: Kind, name: &syn::Ident, shape: &str| {
        // An item and its variant for another platform share a name.
        let all: &mut String = shapes.entry((kind, format!("{path}{name}"))).or_default();
        all.push_str(shape);
    };
    let mut modules = vec![];
    for item in items {
        match item {
            syn::Item::Struct(it) => {
                let fields = fields(&it.fields);
                add(
                    Kind::Type,
                    &it.ident,
                    &format!("{}{}{fields}", attrs(&it.attrs), tokens(&it.generics)),
                );
            }
            syn::Item::Union(it) => {
                let fields = fields(&syn::Fields::Named(it.fields.clone()));
                add(
                    Kind::Type,
                    &it.ident,
                    &format!("{}{}{fields}", attrs(&it.attrs), tokens(&it.generics)),
                );
            }
            syn::Item::Enum(it) => {
                let mut shape = format!("{}{}", attrs(&it.attrs), tokens(&it.generics));
                for variant in &it.variants {
                    let number = variant.discriminant.as_ref().map(|(_, it)| tokens(it));
                    shape += &format!(
                        "|{}{}{}={number:?}",
                        attrs(&variant.attrs),
                        variant.ident,
                        fields(&variant.fields)
                    );
                }
                add(Kind::Type, &it.ident, &shape);
            }
            syn::Item::Type(it) => add(Kind::Type, &it.ident, &tokens(&it.ty)),
            syn::Item::Static(it) => add(Kind::Static, &it.ident, &tokens(&it.ty)),
            syn::Item::Const(it) => {
                add(
                    Kind::Constant,
                    &it.ident,
                    &format!("{}={}", tokens(&it.ty), tokens(&it.expr)),
                );
            }
            // A `dyn` value finds its methods by their place in the trait.
            syn::Item::Trait(it) => {
                let methods: String = it
                    .items
                    .iter()
                    .filter_map(|it| match it {
                        syn::TraitItem::Fn(it) => Some(format!("{};", tokens(&it.sig))),
                        _ => None,
                    })
                    .collect();
                add(
                    Kind::Trait,
                    &it.ident,
                    &format!("{}{methods}", tokens(&it.supertraits)),
                );
            }
            syn::Item::Macro(it)
                if it
                    .mac
                    .path
                    .segments
                    .last()
                    .is_some_and(|it| it.ident == "thread_local") =>
            {
                for (name, shape) in thread_locals(&it.mac) {
                    add(Kind::Static, &name, &shape);
                }
            }
            syn::Item::Mod(it) => {
                modules.extend(it.content.as_ref().map(|(_, items)| (&it.ident, items)))
            }
            _ => {}
        }
    }
    for (name, items) in modules {
        collect(&format!("{path}{name}::"), items, shapes);
    }
}

/// The names and types in a `thread_local!`.
fn thread_locals(mac: &syn::Macro) -> Vec<(syn::Ident, String)> {
    let parse = |input: syn::parse::ParseStream| {
        let mut found = vec![];
        while !input.is_empty() {
            input.call(syn::Attribute::parse_outer)?;
            input.parse::<syn::Visibility>()?;
            input.parse::<syn::Token![static]>()?;
            let name = input.parse::<syn::Ident>()?;
            input.parse::<syn::Token![:]>()?;
            found.push((name, tokens(&input.parse::<syn::Type>()?)));
            input.parse::<syn::Token![=]>()?;
            if input.peek(syn::Token![const]) && input.peek2(syn::token::Brace) {
                input.parse::<syn::Token![const]>()?;
                input.parse::<syn::Block>()?;
            } else {
                input.parse::<syn::Expr>()?;
            }
            if !input.is_empty() {
                input.parse::<syn::Token![;]>()?;
            }
        }
        Ok(found)
    };
    mac.parse_body_with(parse).unwrap_or_default()
}

fn fields(fields: &syn::Fields) -> String {
    fields
        .iter()
        .map(|it| {
            let name = it
                .ident
                .as_ref()
                .map(|it| it.to_string())
                .unwrap_or_default();
            format!("({}{name}:{})", attrs(&it.attrs), tokens(&it.ty))
        })
        .collect()
}

/// The attributes that can change a layout: not the documentation, the lints, or what is derived.
fn attrs(attrs: &[syn::Attribute]) -> String {
    let kept = |it: &&syn::Attribute| {
        ![
            "doc",
            "derive",
            "allow",
            "expect",
            "warn",
            "deny",
            "must_use",
            "deprecated",
            "serde",
            "default",
        ]
        .iter()
        .any(|name| it.path().is_ident(name))
    };
    attrs.iter().filter(kept).map(tokens).collect()
}

/// Whether the code has an array whose length mentions the name.
pub(crate) fn sizes_an_array(code: &str, name: &str) -> bool {
    code.match_indices(name).any(|(at, _)| {
        let word = |it: char| it.is_alphanumeric() || it == '_';
        let (before, after) = (&code[..at], &code[at + name.len()..]);
        if before.ends_with(word) || after.starts_with(word) {
            return false;
        }
        // `[T; …NAME`, with nothing closed in between.
        before.rfind(';').is_some_and(|end| {
            !before[end..].contains([']', '}', '{', '=']) && ends_in_an_open_array(&before[..end])
        })
    })
}

/// Whether the code ends inside a `[` that it hasn't closed, with no statement in between.
fn ends_in_an_open_array(code: &str) -> bool {
    let mut closed = 0;
    for it in code.chars().rev() {
        match it {
            ']' => closed += 1,
            '[' if closed == 0 => return true,
            '[' => closed -= 1,
            '{' | '}' => return false,
            ';' if closed == 0 => return false,
            _ => {}
        }
    }
    false
}

fn tokens(it: &impl ToTokens) -> String {
    it.to_token_stream().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(old: &str, new: &str) -> Vec<String> {
        let parse = |code| vec![syn::parse_file(code).unwrap()];
        changed_shapes(&parse(old), &parse(new), |name| sizes_an_array(new, name))
    }

    #[test]
    fn an_edit_that_keeps_every_shape_needs_no_restart() {
        for (old, new) in [
            ("fn a() { 1; }", "fn a() { 2; }"),
            (
                "struct A { x: u8 }",
                "/// Now documented.\n#[derive(Debug)] pub struct A { pub x: u8 }",
            ),
            ("struct A { x: u8 }", "struct A { x: u8 } struct B { a: A }"),
            ("struct A { x: u8 } struct B;", "struct A { x: u8 }"),
            ("static A: u8 = 1;", "static A: u8 = 2;"),
            ("const N: usize = 1;", "const N: usize = 2;"),
            (
                "const N: usize = 1; fn a() { let b = [1]; N; }",
                "const N: usize = 2; fn a() { let b = [1]; N; }",
            ),
            (
                "trait T { fn a(&self) { 1; } }",
                "trait T { fn a(&self) { 2; } }",
            ),
            (
                "thread_local! { static A: u8 = const { 1 }; }",
                "thread_local! { static A: u8 = const { 2 }; }",
            ),
        ] {
            assert_eq!(changed(old, new), Vec::<String>::new(), "{old} -> {new}");
        }
    }

    #[test]
    fn an_edit_that_changes_a_shape_names_it() {
        for (old, new, name) in [
            ("struct A { x: u8 }", "struct A { x: u16 }", "A"),
            ("struct A { x: u8 }", "struct A { x: u8, y: u8 }", "A"),
            ("struct A(u8, u16);", "struct A(u16, u8);", "A"),
            ("struct A(u8);", "#[repr(align(8))] struct A(u8);", "A"),
            ("enum A { B }", "enum A { B, C }", "A"),
            ("enum A { B = 1 }", "enum A { B = 2 }", "A"),
            ("type A = u8;", "type A = u16;", "A"),
            (
                "mod m { struct A { x: u8 } }",
                "mod m { struct A { x: u16 } }",
                "m::A",
            ),
            ("static A: u8 = 1;", "static A: u16 = 1;", "A"),
            (
                "thread_local! { static A: u8 = 1; }",
                "thread_local! { static A: u16 = 1; }",
                "A",
            ),
            (
                "trait T { fn a(&self); }",
                "trait T { fn b(&self); fn a(&self); }",
                "T",
            ),
            (
                "const N: usize = 1; struct A { x: [[u8; 2]; N] }",
                "const N: usize = 2; struct A { x: [[u8; 2]; N] }",
                "N",
            ),
            (
                "const N: usize = 1; struct A { x: [u8; N] }",
                "const N: usize = 2; struct A { x: [u8; N] }",
                "N",
            ),
        ] {
            assert_eq!(changed(old, new), [name], "{old} -> {new}");
        }
    }

    #[test]
    fn a_type_that_moved_and_changed_is_found() {
        let parse = |code: [&str; 2]| code.map(|code| syn::parse_file(code).unwrap());
        let (old, new) = (parse(["struct A(u8);", ""]), parse(["", "struct A(u16);"]));
        assert_eq!(changed_shapes(&old, &new, |_| false), ["A"]);
        assert!(changed_shapes(&old, &parse(["", "struct A(u8);"]), |_| false).is_empty());
    }
}
