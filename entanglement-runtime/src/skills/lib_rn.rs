//! A skill's `lib.rn` (ADR-0227, Rune since #1019): the file beside
//! `SKILL.md` that extends what a script can call. Parsed once at skill
//! discovery — any layer, foreign skill dirs included (`root_dir` is
//! pre-resolved by both parsers) — and compiled into every `script` run as
//! the module `skill::<skill>`, so `skill::git::changed_files()` calls it.
//! Live-reloaded with the skill registry, since a reload re-runs discovery.
//!
//! Only `fn` definitions are allowed: any other item (a `use`, a `const`, a
//! nested `mod`, a macro call) is refused, so a lib is a plain function
//! library — rejected whole (with a warning), never partially loaded. Only
//! `pub fn`s are callable from a script; a private `fn` is a helper.

use std::fmt;

use rune::ast::{self, Spanned};
use rune::SourceId;

/// The `lib.rn` file name.
pub const LIB_FILE: &str = "lib.rn";

/// One public function of a lib, as `load_skill` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibFn {
    /// `skill::<skill>::<fn>(<params>)`, with a trailing `.await` for an
    /// `async fn`.
    pub signature: String,
    /// The function's `///`/`/** */` doc comment, comment leaders stripped;
    /// empty when it has none.
    pub doc: String,
}

/// One skill's checked library.
#[derive(Clone)]
pub struct SkillLib {
    /// Every public function, signature-sorted — what `load_skill` lists.
    pub functions: Vec<LibFn>,
    /// The lib's text: compiled into each run as `skill::<skill>`, and
    /// scanned by a launch for the MCP servers it calls, to connect them
    /// (#941).
    pub(crate) source: std::sync::Arc<str>,
}

impl fmt::Debug for SkillLib {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SkillLib")
            .field("functions", &self.functions)
            .finish_non_exhaustive()
    }
}

// Two libs are the same when they expose the same functions.
impl PartialEq for SkillLib {
    fn eq(&self, other: &Self) -> bool {
        self.functions == other.functions
    }
}
impl Eq for SkillLib {}

/// The namespace segment a skill's lib registers under.
pub fn namespace(skill: &str) -> String {
    format!("skill::{}", crate::script_ident::script_ident(skill))
}

/// Check `source` as a lib for `skill`. `Err` names why it was refused.
pub fn compile(skill: &str, source: &str) -> Result<SkillLib, String> {
    // Before the parser: a lib Rune cannot parse safely never reaches it.
    crate::script::nesting::check(source)?;
    let file = rune::parse::parse_all::<ast::File>(source, SourceId::empty(), false)
        .map_err(|e| format!("does not parse: {e}"))?;
    let ns = namespace(skill);
    let docs = super::lib_docs::fn_docs(source);
    let mut functions = Vec::new();
    for (item, _) in &file.items {
        let ast::Item::Fn(f) = item else {
            return Err(
                "only `fn` definitions are allowed — any other item rejects the whole lib"
                    .to_string(),
            );
        };
        if !matches!(f.visibility, ast::Visibility::Public(_)) {
            continue;
        }
        let name = text(source, f.name.span());
        let params = text(source, f.args.span());
        let params = params
            .trim()
            .trim_start_matches('(')
            .trim_end_matches(')')
            .trim();
        let arity = params.split(',').filter(|p| !p.trim().is_empty()).count();
        let suffix = if f.async_token.is_some() {
            ".await"
        } else {
            ""
        };
        functions.push(LibFn {
            signature: format!("{ns}::{name}({params}){suffix}"),
            doc: docs
                .iter()
                .find(|d| d.name == name && d.arity.is_none_or(|n| n == arity))
                .map(|d| d.doc.clone())
                .unwrap_or_default(),
        });
    }
    functions.sort_by(|a, b| a.signature.cmp(&b.signature));
    Ok(SkillLib {
        functions,
        source: source.into(),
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

    fn signatures(lib: &SkillLib) -> Vec<&str> {
        lib.functions.iter().map(|f| f.signature.as_str()).collect()
    }

    #[test]
    fn a_fn_only_lib_lists_its_public_signatures() {
        let lib = compile(
            "git-tools",
            "pub fn changed(dir) { dir }\nfn helper() { 1 }\npub async fn count() { helper() }",
        )
        .unwrap();
        assert_eq!(
            signatures(&lib),
            vec![
                "skill::git_tools::changed(dir)",
                "skill::git_tools::count().await"
            ]
        );
    }

    /// ADR-0228: both doc-comment forms reach the listing, leaders stripped;
    /// a plain `//` comment is not a doc comment.
    #[test]
    fn doc_comments_of_both_forms_are_captured() {
        let lib = compile(
            "s",
            "/// Count lines.\n/// Returns an int.\npub fn count(text) { 1 }\n\
             /**\n * Greet someone.\n * Politely.\n */\npub fn greet(name) { name }\n\
             // not a doc\npub fn plain() { 1 }",
        )
        .unwrap();
        let doc = |sig: &str| {
            lib.functions
                .iter()
                .find(|f| f.signature == sig)
                .map(|f| f.doc.clone())
                .unwrap()
        };
        assert_eq!(
            doc("skill::s::count(text)"),
            "Count lines.\nReturns an int."
        );
        assert_eq!(doc("skill::s::greet(name)"), "Greet someone.\nPolitely.");
        assert_eq!(doc("skill::s::plain()"), "");
    }

    /// A file-header block comment is an ordinary comment — the lib still
    /// loads.
    #[test]
    fn a_header_comment_does_not_reject_the_lib() {
        let lib = compile("s", "/* Helpers for s. */\n\n/// Hi.\npub fn hi() { 1 }").unwrap();
        assert_eq!(lib.functions[0].doc, "Hi.");
    }

    /// #1019: `lib.rn` must be fn-only — a top-level statement does not even
    /// parse as a lib, and every non-`fn` item is refused.
    #[test]
    fn anything_but_fn_items_rejects_the_whole_lib() {
        let err = compile("x", "pub fn ok() { 1 }\nlet leak = 1;").unwrap_err();
        assert!(err.contains("does not parse"), "{err}");
        for item in [
            "use std::string;",
            "const X = 1;",
            "mod inner { pub fn f() { 1 } }",
            "struct S;",
            "enum E { A }",
            "impl S { fn f() {} }",
        ] {
            let err = compile("x", &format!("pub fn ok() {{ 1 }}\n{item}")).unwrap_err();
            assert!(err.contains("only `fn` definitions"), "{item}: {err}");
        }
    }

    #[test]
    fn a_syntax_error_is_reported_not_panicked() {
        assert!(compile("x", "fn broken( {").is_err());
    }

    /// #1019: a lib too deep for Rune's recursive parser, or too long, is
    /// refused before it is parsed.
    #[test]
    fn a_deeply_nested_or_oversized_lib_is_refused_before_parsing() {
        let deep = format!(
            "pub fn f() {{ {}1{} }}",
            "[".repeat(100_000),
            "]".repeat(100_000)
        );
        assert!(compile("x", &deep).unwrap_err().contains("deeper than"));
        let long = format!("pub fn f() {{ 1 }}\n{}", "// pad\n".repeat(50_000));
        assert!(compile("x", &long).unwrap_err().contains("-byte cap"));
    }
}
