//! Formatting, comments and tests must leave scores comparable.

use proc_macro2::{Delimiter, Group, Spacing, TokenStream, TokenTree};
use quote::ToTokens;
use syn::{Attribute, Item, Meta};

pub(crate) fn scoring_tokens(source: &str) -> syn::Result<String> {
    let file = syn::parse_file(source)?;
    let mut tokens = String::new();
    for item in file.items {
        if !test_only(&item) {
            write(item.to_token_stream(), &mut tokens);
        }
    }
    Ok(tokens)
}

fn test_only(item: &Item) -> bool {
    let attributes: &[Attribute] = match item {
        Item::Const(item) => &item.attrs,
        Item::Enum(item) => &item.attrs,
        Item::ExternCrate(item) => &item.attrs,
        Item::Fn(item) => &item.attrs,
        Item::ForeignMod(item) => &item.attrs,
        Item::Impl(item) => &item.attrs,
        Item::Macro(item) => &item.attrs,
        Item::Mod(item) => &item.attrs,
        Item::Static(item) => &item.attrs,
        Item::Struct(item) => &item.attrs,
        Item::Trait(item) => &item.attrs,
        Item::TraitAlias(item) => &item.attrs,
        Item::Type(item) => &item.attrs,
        Item::Union(item) => &item.attrs,
        Item::Use(item) => &item.attrs,
        _ => return false,
    };
    attributes.iter().any(|attribute| {
        attribute.path().is_ident("test")
            || matches!(&attribute.meta, Meta::List(list)
            if list.path.is_ident("cfg") && list.tokens.to_string() == "test")
    })
}

fn write(stream: TokenStream, tokens: &mut String) {
    let mut trees = stream.into_iter().peekable();
    while let Some(tree) = trees.next() {
        match tree {
            TokenTree::Punct(punct)
                if punct.as_char() == '#'
                    && matches!(trees.peek(), Some(TokenTree::Group(group)) if is_doc(group)) =>
            {
                trees.next();
            }
            TokenTree::Group(group) => {
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace => ("{", "}"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::None => ("", ""),
                };
                tokens.push_str(open);
                write(group.stream(), tokens);
                tokens.push_str(close);
            }
            TokenTree::Punct(punct) => {
                tokens.push(punct.as_char());
                if punct.spacing() == Spacing::Alone {
                    tokens.push(' ');
                }
            }
            TokenTree::Ident(ident) => {
                tokens.push_str(&ident.to_string());
                tokens.push(' ');
            }
            TokenTree::Literal(literal) => {
                tokens.push_str(&literal.to_string());
                tokens.push(' ');
            }
        }
    }
}

fn is_doc(group: &Group) -> bool {
    group.delimiter() == Delimiter::Bracket
        && matches!(group.stream().into_iter().next(), Some(TokenTree::Ident(ident)) if ident == "doc")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fixtures_do_not_change_the_scorer() {
        let fixtures = r#"
            #[cfg(test)] struct Fixture;
            #[cfg(test)] const WORD: &str = "foo";
            #[test] fn example() {}
        "#;
        assert_eq!(
            scoring_tokens(fixtures).unwrap(),
            scoring_tokens("").unwrap()
        );
    }

    #[test]
    fn switching_the_alignment_behind_an_import_changes_the_scorer() {
        let exact = "use scoring::exact as align; fn score() { align() }";
        let merged = exact.replace("exact", "compounds");
        assert_ne!(
            scoring_tokens(exact).unwrap(),
            scoring_tokens(&merged).unwrap()
        );
    }

    #[test]
    fn exported_scorers_affect_other_modules_even_without_local_calls() {
        let exact = "pub(crate) use score::exact as align;";
        let merged = exact.replace("exact", "compounds");
        assert_ne!(
            scoring_tokens(exact).unwrap(),
            scoring_tokens(&merged).unwrap()
        );
    }

    #[test]
    fn trait_imports_can_change_method_dispatch() {
        let original = "use a::Normalize; fn score(s: &str) { s.normalize() }";
        let changed = original.replace("a::", "b::");
        assert_ne!(
            scoring_tokens(original).unwrap(),
            scoring_tokens(&changed).unwrap()
        );
    }

    #[test]
    fn formatting_comments_and_test_imports_leave_scores_comparable() {
        let original = r#"
#[cfg(test)]
use aria_harness::artifact::fingerprint_value;
/// Counts words.
fn count(words: &[&str]) -> usize { words.len() } // all of them
#[cfg(test)]
mod tests { #[test] fn counts() {} }
"#;
        let reworded = r#"
#[cfg(test)]
use aria_testkit::artifact::fingerprint_value;

/// Counts every word.
fn count(words: &[&str]) -> usize {
    words.len()
}

#[cfg(test)]
mod tests {
    #[test]
    fn counts_two() {}
}
"#;
        let changed = original.replace("words.len()", "words.len() + 1");

        let tokens = scoring_tokens(original).unwrap();
        assert_eq!(tokens, scoring_tokens(reworded).unwrap());
        assert_ne!(tokens, scoring_tokens(&changed).unwrap());
    }
}
