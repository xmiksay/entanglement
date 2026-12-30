use super::*;
use crate::script::Severity;

fn script(source: &str, config: &ScriptCheckConfig) -> Vec<Diagnostic> {
    check(source, &SourceKind::Script, config)
}

fn library(name: &str, source: &str, config: &ScriptCheckConfig) -> Vec<Diagnostic> {
    check(source, &SourceKind::Library(name.into()), config)
}

fn with_functions(paths: &[&str]) -> ScriptCheckConfig {
    ScriptCheckConfig {
        functions: paths.iter().map(|p| p.to_string()).collect(),
        ..Default::default()
    }
}

/// The one error's message and `(line, column)`.
fn only_error(found: &[Diagnostic]) -> (&str, Option<(usize, usize)>) {
    let errors: Vec<_> = found
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{found:#?}");
    let d = errors[0];
    (&d.message, d.span.as_ref().map(|s| (s.line, s.column)))
}

#[test]
fn a_clean_script_has_no_diagnostics() {
    let found = script(
        "let n = args.len();\nlet t = json::to_string(#{ n })?;\nprintln!(\"{t}\");\ndbg!(n);\nt",
        &ScriptCheckConfig::default(),
    );
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn a_syntax_error_points_at_its_line_and_column() {
    let found = script("let a = 1;\nlet b = ;\na", &ScriptCheckConfig::default());
    let (_, at) = only_error(&found);
    assert_eq!(at, Some((2, 9)), "{found:#?}");
}

#[test]
fn an_unknown_function_or_module_is_an_error_at_its_call() {
    let found = script(
        "let x = 1;\n  kb::search(x).await",
        &ScriptCheckConfig::default(),
    );
    let (message, at) = only_error(&found);
    assert!(message.contains("kb::search"), "{message}");
    assert_eq!(at.map(|a| a.0), Some(2));
    let found = script("json::nope(1)", &ScriptCheckConfig::default());
    assert!(only_error(&found).0.contains("json::nope"), "{found:#?}");
}

#[test]
fn configured_functions_and_modules_resolve() {
    let config = ScriptCheckConfig {
        http: true,
        process: true,
        ..with_functions(&["kb::search", "kb::page::read", "mcp::gh::search_issues"])
    };
    let source = "let a = kb::search(\"x\", 2).await?;\n\
                  let b = kb::page::read(#{}).await?;\n\
                  let c = mcp::gh::search_issues(#{ q: \"x\" }).await?;\n\
                  let r = http::get(\"https://example.com\").await?;\n\
                  let o = process::Command::new(\"ls\").output().await?;\n\
                  [a, b, c]";
    let found = script(source, &config);
    assert!(found.is_empty(), "{found:#?}");
    // Without them, the first is reported: Rune stops at a compile's
    // first error.
    let found = script(source, &ScriptCheckConfig::default());
    let (message, at) = only_error(&found);
    assert_eq!(message, "Missing item kb::search");
    assert_eq!(at, Some((1, 9)));
}

#[test]
fn an_oversized_or_too_deep_source_has_no_span() {
    let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
    let found = script(&deep, &ScriptCheckConfig::default());
    let (message, at) = only_error(&found);
    assert!(message.contains("deeper than"), "{message}");
    assert_eq!(at, None);
}

#[test]
fn a_script_calls_the_configured_libraries() {
    let config = ScriptCheckConfig {
        libraries: vec![ScriptLibrary::new("pages", "pub fn count(x) { x + 1 }")],
        ..Default::default()
    };
    assert!(script("pages::count(1)", &config).is_empty());
    let found = script("pages::nope(1)", &config);
    assert!(only_error(&found).0.contains("pages::nope"), "{found:#?}");
}

/// A broken library is left out of every run: a warning, and the script
/// that calls it does not compile.
#[test]
fn a_broken_configured_library_is_a_warning() {
    let config = ScriptCheckConfig {
        libraries: vec![ScriptLibrary::new(
            "pages",
            "pub fn count(x) { x }\nlet y = 1;",
        )],
        ..Default::default()
    };
    let found = script("pages::count(1)", &config);
    assert!(
        found
            .iter()
            .any(|d| d.severity == Severity::Warning && d.message.contains("`pages`")),
        "{found:#?}"
    );
    assert!(only_error(&found).0.contains("pages::count"), "{found:#?}");
}

#[test]
fn a_library_must_be_fn_only_and_points_at_the_offending_item() {
    let found = library(
        "pages",
        "pub fn count(x) { x }\nconst X = 1;",
        &ScriptCheckConfig::default(),
    );
    let (message, at) = only_error(&found);
    assert!(message.contains("only `fn` definitions"), "{message}");
    assert_eq!(at, Some((2, 1)));
    let found = library(
        "pages",
        "pub fn count(x) {\n  x +\n}",
        &ScriptCheckConfig::default(),
    );
    assert_eq!(only_error(&found).1.map(|a| a.0), Some(3), "{found:#?}");
}

#[test]
fn a_library_name_is_checked() {
    let found = library("Pages", "pub fn f() { 1 }", &ScriptCheckConfig::default());
    assert!(only_error(&found).0.contains("lowercase"), "{found:#?}");
    let found = library("json", "pub fn f() { 1 }", &ScriptCheckConfig::default());
    assert!(only_error(&found).0.contains("built-in"), "{found:#?}");
}

/// A library's body is compiled as a run would: what it calls must exist,
/// and an error points into the library's own source.
#[test]
fn a_library_body_is_compiled_against_the_configuration() {
    let config = ScriptCheckConfig {
        libraries: vec![ScriptLibrary::new("util", "pub fn twice(x) { x * 2 }")],
        ..with_functions(&["kb::search"])
    };
    let good = "/// Doc.\npub async fn find(q) {\n  util::twice(kb::search(q).await?)\n}";
    assert!(library("pages", good, &config).is_empty());
    let bad = "pub fn find(q) {\n  helper(q)\n}\nfn helper(q) {\n  kb::nope(q)\n}";
    let found = library("pages", bad, &config);
    let (message, at) = only_error(&found);
    assert!(message.contains("kb::nope"), "{message}");
    assert_eq!(at.map(|a| a.0), Some(5));
}

/// The checked source replaces a same-named configured library, broken or
/// not, rather than being reported against it.
#[test]
fn the_checked_library_replaces_its_configured_namesake() {
    let config = ScriptCheckConfig {
        libraries: vec![ScriptLibrary::new("pages", "let broken")],
        ..Default::default()
    };
    let found = library("pages", "pub fn f() { 1 }", &config);
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn a_library_named_like_a_binding_is_left_out() {
    let found = library("kb", "pub fn f() { 1 }", &with_functions(&["kb::search"]));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].severity, Severity::Warning);
    assert!(found[0].message.contains("left out"), "{found:#?}");
}

/// Like a launch: a later configured library of a name replaces an
/// earlier one, so only the one a run keeps is checked.
#[test]
fn a_later_same_named_library_replaces_the_earlier() {
    let broken_then_good = ScriptCheckConfig {
        libraries: vec![
            ScriptLibrary::new("pages", "let broken"),
            ScriptLibrary::new("pages", "pub fn count(x) { x + 1 }"),
        ],
        ..Default::default()
    };
    let found = script("pages::count(1)", &broken_then_good);
    assert!(found.is_empty(), "{found:#?}");
    let good_then_broken = ScriptCheckConfig {
        libraries: vec![
            ScriptLibrary::new("pages", "pub fn count(x) { x + 1 }"),
            ScriptLibrary::new("pages", "let broken"),
        ],
        ..Default::default()
    };
    let found = script("pages::count(1)", &good_then_broken);
    let warnings = found
        .iter()
        .filter(|d| d.severity == Severity::Warning)
        .count();
    assert_eq!(warnings, 1, "{found:#?}");
    assert!(only_error(&found).0.contains("pages::count"), "{found:#?}");
}

/// A configured library whose name a function owns is left out of every
/// run — said once, as the engine path says it.
#[test]
fn a_configured_library_named_like_a_binding_is_a_warning() {
    let config = ScriptCheckConfig {
        libraries: vec![ScriptLibrary::new("kb", "pub fn f() { 1 }")],
        ..with_functions(&["kb::search"])
    };
    let found = script("1", &config);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].severity, Severity::Warning);
    assert!(found[0].message.contains("owns `kb::`"), "{found:#?}");
}

/// A library note is reported once, not in the error text and again as a
/// warning.
#[test]
fn a_library_note_is_reported_once() {
    let config = ScriptCheckConfig {
        libraries: vec![ScriptLibrary::new("pages", "pub fn count(x) { x }")],
        ..Default::default()
    };
    let found = script("fn pages() { 1 }\npages::count(1)", &config);
    let notes = found
        .iter()
        .filter(|d| d.message.contains("script library `pages` was left out"))
        .count();
    assert_eq!(notes, 1, "{found:#?}");
}
