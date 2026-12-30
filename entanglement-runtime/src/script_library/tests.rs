//! Resolution: prelude + session, names refused, the parse cache shared.

use std::collections::BTreeSet;

use super::*;

fn names(libs: &[Library]) -> Vec<&str> {
    libs.iter().map(|l| l.name.as_str()).collect()
}

/// #1020: a library name is a lowercase identifier and no built-in module
/// — the old `skill` namespace included — refused when the prelude is
/// built, with a clear error.
#[test]
fn a_colliding_or_malformed_name_is_refused_at_build() {
    for (name, why) in [
        ("http", "built-in script module"),
        ("mcp", "built-in script module"),
        ("fs", "built-in script module"),
        ("process", "built-in script module"),
        ("host", "built-in script module"),
        ("json", "built-in script module"),
        ("skill", "built-in script module"),
        ("println", "built-in script module"),
        ("match", "Rune keyword"),
        ("Pages", "lowercase identifier"),
        ("git-tools", "lowercase identifier"),
        ("2fa", "lowercase identifier"),
        ("", "lowercase identifier"),
    ] {
        let err = ScriptLibraries::new(vec![ScriptLibrary::new(name, "pub fn f() { 1 }")])
            .err()
            .unwrap_or_else(|| panic!("`{name}` was accepted"))
            .to_string();
        assert!(
            err.contains(why) && err.contains(&format!("`{name}`")),
            "{name}: {err}"
        );
    }
    let twice = vec![ScriptLibrary::new("a", "x"), ScriptLibrary::new("a", "y")];
    assert!(ScriptLibraries::new(twice).is_err());
    // A refused replace keeps the old set.
    let prelude = ScriptLibraries::new(vec![ScriptLibrary::new("kb", "pub fn f() { 1 }")]).unwrap();
    assert!(prelude
        .replace(vec![ScriptLibrary::new("json", "x")])
        .is_err());
    assert_eq!(prelude.get()[0].name, "kb");
}

/// The session's libraries add to the prelude, a same-named one replaces
/// the prelude's; a name a binding or host namespace owns is left out, so
/// is a refused source — alone.
#[test]
fn a_session_adds_to_the_prelude_and_bad_entries_drop_alone() {
    let prelude = ScriptLibraries::new(vec![
        ScriptLibrary::new("kb", "pub fn v() { 1 }"),
        ScriptLibrary::new("infra", "pub fn v() { 1 }"),
        ScriptLibrary::new("broken", "let x = 1;"),
    ])
    .unwrap();
    let libs = Libraries::new(prelude);
    let session = [
        ScriptLibrary::new("kb", "pub fn v() { 2 }").with_description("tenant kb"),
        ScriptLibrary::new("pages", "pub fn len(p) { p }"),
        ScriptLibrary::new("Bad", "pub fn v() { 1 }"),
    ];
    let taken: BTreeSet<String> = ["infra".to_string()].into();
    let resolved = libs.resolve(&session, &taken);
    assert_eq!(names(&resolved), ["kb", "pages"]);
    assert_eq!(resolved[0].description.as_deref(), Some("tenant kb"));
    assert!(resolved[0].source().contains("2"));
    assert_eq!(resolved[1].functions()[0].signature, "pages::len(p)");
}

/// #1020: tenants sharing a source check it once — the cache is keyed by
/// the source's hash, not the library's name or session.
#[test]
fn a_shared_source_is_checked_once_across_names_and_sessions() {
    let libs = Libraries::default();
    let source = "pub fn f() { 1 }";
    for tenant in ["a", "b", "c"] {
        let mine = [ScriptLibrary::new(format!("lib_{tenant}"), source)];
        assert_eq!(libs.resolve(&mine, &BTreeSet::new()).len(), 1);
    }
    assert_eq!(libs.cache.parses(), 1);
    libs.resolve(
        &[ScriptLibrary::new("x", "pub fn g() { 2 }")],
        &BTreeSet::new(),
    );
    assert_eq!(libs.cache.parses(), 2);
}

/// `check` is what a head runs at load: name and source.
#[test]
fn check_lists_the_functions_or_says_why_not() {
    let ok = ScriptLibrary::new("pages", "/// Len.\npub async fn len(p) { p }").check();
    assert_eq!(
        ok.unwrap(),
        vec![LibraryFn {
            signature: "pages::len(p).await".into(),
            doc: "Len.".into()
        }]
    );
    assert!(ScriptLibrary::new("pages", "const X = 1;").check().is_err());
    assert!(ScriptLibrary::new("http", "pub fn f() { 1 }")
        .check()
        .is_err());
}

/// A policy answer's badly named library never reaches the snapshot, nor
/// does a name given twice after its first (as the prelude refuses one).
#[test]
fn the_sanitizing_resolver_drops_bad_names_and_repeats() {
    let resolver = sanitizing(Arc::new(|_: &PolicyContext| {
        crate::session_policy::SessionPolicy {
            script_libraries: vec![
                ScriptLibrary::new("mcp", "pub fn f() { 1 }"),
                ScriptLibrary::new("ok", "pub fn f() { 1 }"),
                ScriptLibrary::new("ok", "pub fn f() { 2 }"),
            ],
            ..Default::default()
        }
    }));
    let ctx = PolicyContext {
        session: entanglement_core::SessionId::new("t:1"),
        parent: None,
        agent: String::new(),
        provider: None,
        model: None,
    };
    let kept = resolver(&ctx).script_libraries;
    let names: Vec<&str> = kept.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, ["ok"]);
    assert!(kept[0].source().contains("1"), "the first one stays");
}
