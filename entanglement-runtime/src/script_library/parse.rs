//! A library source's check (#1020; the `lib.rn` rule of ADR-0227, Rune
//! since #1019): it must parse, stay inside the nesting and size bounds,
//! and hold only `fn` definitions — any other item (a `use`, a `const`, a
//! nested `mod`, a macro call) refuses the whole source, never part of it.
//! Only `pub fn`s are callable from a script; a private `fn` is a helper.
//! The result names no library: one parsed source serves every library
//! that shares it ([`super::cache`]).

use rune::ast::{self, Spanned};
use rune::SourceId;

/// One public function of a checked source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedFn {
    pub name: String,
    /// The parameter list as written, without its parentheses.
    pub params: String,
    pub is_async: bool,
    /// The `///`/`/** */` doc comment, leaders stripped; empty when none.
    pub doc: String,
}

/// A checked library source: its public functions, name-sorted, and its
/// text.
#[derive(Debug)]
pub(crate) struct Parsed {
    pub functions: Vec<ParsedFn>,
    pub source: std::sync::Arc<str>,
    /// The names it uses as a path root ([`crate::script::paths`]): what
    /// it may call of another library, read once per source.
    pub roots: std::collections::BTreeSet<String>,
}

impl Parsed {
    /// Each public function's call signature under library `lib`:
    /// `<lib>::<fn>(<params>)`, with a trailing `.await` for an `async fn`.
    pub fn signatures(&self, lib: &str) -> Vec<(String, &str)> {
        self.functions
            .iter()
            .map(|f| {
                let suffix = if f.is_async { ".await" } else { "" };
                (
                    format!("{lib}::{}({}){suffix}", f.name, f.params),
                    f.doc.as_str(),
                )
            })
            .collect()
    }
}

/// Check `source`. `Err` names why it was refused.
pub(crate) fn parse(source: &str) -> Result<Parsed, String> {
    parse_at(source).map_err(|(why, _)| why)
}

/// [`parse`], its refusal with the byte range it points at, when it points
/// at one — what a check reports (#1042).
pub(crate) fn parse_at(source: &str) -> Result<Parsed, (String, Option<std::ops::Range<usize>>)> {
    // Before the parser: a source Rune cannot parse safely never reaches it.
    crate::script::nesting::check(source).map_err(|why| (why, None))?;
    let file = rune::parse::parse_all::<ast::File>(source, SourceId::empty(), false)
        .map_err(|e| (format!("does not parse: {e}"), Some(e.span().range())))?;
    let docs = super::docs::fn_docs(source);
    let mut functions = Vec::new();
    for (item, _) in &file.items {
        let ast::Item::Fn(f) = item else {
            return Err((
                "only `fn` definitions are allowed — any other item rejects the whole library"
                    .to_string(),
                Some(item.span().range()),
            ));
        };
        if !matches!(f.visibility, ast::Visibility::Public(_)) {
            continue;
        }
        let name = text(source, f.name.span()).to_string();
        let params = text(source, f.args.span())
            .trim()
            .trim_start_matches('(')
            .trim_end_matches(')')
            .trim()
            .to_string();
        let arity = params.split(',').filter(|p| !p.trim().is_empty()).count();
        let doc = docs
            .iter()
            .find(|d| d.name == name && d.arity.is_none_or(|n| n == arity))
            .map(|d| d.doc.clone())
            .unwrap_or_default();
        functions.push(ParsedFn {
            name,
            params,
            is_async: f.async_token.is_some(),
            doc,
        });
    }
    functions.sort_by(|a, b| a.name.cmp(&b.name).then(a.params.cmp(&b.params)));
    Ok(Parsed {
        functions,
        source: source.into(),
        roots: crate::script::paths::path_roots(source),
    })
}

/// The source text a span covers ("" when out of range — never panics on a
/// span the parser produced over this very text).
fn text(source: &str, span: rune::ast::Span) -> &str {
    source.get(span.range()).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signatures(lib: &str, source: &str) -> Vec<String> {
        parse(source)
            .unwrap()
            .signatures(lib)
            .into_iter()
            .map(|(s, _)| s)
            .collect()
    }

    #[test]
    fn a_fn_only_source_lists_its_public_signatures() {
        assert_eq!(
            signatures(
                "git_tools",
                "pub fn changed(dir) { dir }\nfn helper() { 1 }\npub async fn count() { helper() }",
            ),
            vec!["git_tools::changed(dir)", "git_tools::count().await"]
        );
    }

    /// ADR-0228: both doc-comment forms reach the listing, leaders stripped;
    /// a plain `//` comment is not a doc comment.
    #[test]
    fn doc_comments_of_both_forms_are_captured() {
        let parsed = parse(
            "/// Count lines.\n/// Returns an int.\npub fn count(text) { 1 }\n\
             /**\n * Greet someone.\n * Politely.\n */\npub fn greet(name) { name }\n\
             // not a doc\npub fn plain() { 1 }",
        )
        .unwrap();
        let sigs = parsed.signatures("s");
        let doc = |sig: &str| sigs.iter().find(|(s, _)| s == sig).unwrap().1;
        assert_eq!(doc("s::count(text)"), "Count lines.\nReturns an int.");
        assert_eq!(doc("s::greet(name)"), "Greet someone.\nPolitely.");
        assert_eq!(doc("s::plain()"), "");
    }

    /// A file-header block comment is an ordinary comment — the source
    /// still loads.
    #[test]
    fn a_header_comment_does_not_reject_the_source() {
        let parsed = parse("/* Helpers for s. */\n\n/// Hi.\npub fn hi() { 1 }").unwrap();
        assert_eq!(parsed.functions[0].doc, "Hi.");
    }

    /// #1019: a library must be fn-only — a top-level statement does not
    /// even parse, and every non-`fn` item is refused.
    #[test]
    fn anything_but_fn_items_rejects_the_whole_source() {
        let err = parse("pub fn ok() { 1 }\nlet leak = 1;").unwrap_err();
        assert!(err.contains("does not parse"), "{err}");
        for item in [
            "use std::string;",
            "const X = 1;",
            "mod inner { pub fn f() { 1 } }",
            "struct S;",
            "enum E { A }",
            "impl S { fn f() {} }",
        ] {
            let err = parse(&format!("pub fn ok() {{ 1 }}\n{item}")).unwrap_err();
            assert!(err.contains("only `fn` definitions"), "{item}: {err}");
        }
    }

    #[test]
    fn a_syntax_error_is_reported_not_panicked() {
        assert!(parse("fn broken( {").is_err());
    }

    /// #1019: a source too deep for Rune's recursive parser, or too long,
    /// is refused before it is parsed.
    #[test]
    fn a_deeply_nested_or_oversized_source_is_refused_before_parsing() {
        let deep = format!(
            "pub fn f() {{ {}1{} }}",
            "[".repeat(100_000),
            "]".repeat(100_000)
        );
        assert!(parse(&deep).unwrap_err().contains("deeper than"));
        let long = format!("pub fn f() {{ 1 }}\n{}", "// pad\n".repeat(50_000));
        assert!(parse(&long).unwrap_err().contains("-byte cap"));
    }
}
