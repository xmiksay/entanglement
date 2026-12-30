//! #1029: `Engine::builder(..).script(false)` removes the `script` tool
//! entirely — off the advertised surface, a call answered as an unknown
//! tool, and no discovery text naming scripts (a session policy's own
//! libraries are not listed). A script-only builder setting with the tool
//! off is a build error, never a silent no-op.

use std::sync::Arc;

use entanglement_core::{ConfigError, SessionId, ToolSpec};
use entanglement_runtime::binding_set::{BindingCall, BindingFn, BindingSet, BindingSets};
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::script_library::{ScriptLibraries, ScriptLibrary};
use entanglement_runtime::session_policy::{PolicyContext, SessionPolicy, SessionPolicyResolver};
use entanglement_runtime::{Engine, EngineBuilder};
use serde_json::json;

use crate::session_policy::{engine_with, output, turn, Recorded, Scripted};

/// A policy that hands every session a script library.
fn policy() -> SessionPolicyResolver {
    Arc::new(|_: &PolicyContext| SessionPolicy {
        script_libraries: vec![ScriptLibrary::new("tag", r#"pub fn who() { "x" }"#)],
        ..SessionPolicy::default()
    })
}

fn scripted() -> Scripted {
    Scripted::new(vec![(
        "go",
        vec![
            ("s", "script", json!({"script": "1 + 1"}).to_string()),
            ("l", "list_skills", "{}".into()),
        ],
    )])
}

fn surface(engine: &Engine, sid: &SessionId) -> Vec<ToolSpec> {
    engine.advertising().surfaces.lock().unwrap()[sid].clone()
}

#[tokio::test]
async fn script_off_is_unadvertised_unknown_and_undiscoverable() {
    let sid = SessionId::new("t:1");
    let engine = engine_with(scripted(), policy(), Recorded::default(), None, |b| {
        b.script(false)
    });
    let outs = turn(&engine, &sid, "go").await;

    let (out, is_error) = output(&outs, "s");
    assert!(is_error && out.contains("unknown tool: `script`"), "{out}");
    let (listed, _) = output(&outs, "l");
    assert!(!listed.contains("Script libraries"), "{listed}");
    assert!(!listed.contains("tag"), "{listed}");

    // A word, so `description` keys never match.
    let word = regex::Regex::new(r"(?i)\bscript").unwrap();
    let specs = surface(&engine, &sid);
    assert!(specs.iter().any(|s| s.name == "list_skills"), "{specs:?}");
    for spec in &specs {
        assert_ne!(spec.name, "script");
        let text = format!("{} {}", spec.description, spec.schema);
        assert!(!word.is_match(&text), "{}: {text}", spec.name);
    }
    engine.shutdown().await;
}

/// The default is unchanged: advertised, runs, and its libraries list.
#[tokio::test]
async fn script_on_by_default() {
    let sid = SessionId::new("t:1");
    let engine = engine_with(scripted(), policy(), Recorded::default(), None, |b| b);
    let outs = turn(&engine, &sid, "go").await;
    let (out, is_error) = output(&outs, "s");
    assert!(!is_error && out.contains('2'), "{out}");
    let (listed, _) = output(&outs, "l");
    assert!(listed.contains("Script libraries"), "{listed}");
    assert!(surface(&engine, &sid).iter().any(|s| s.name == "script"));
    engine.shutdown().await;
}

fn sets() -> BindingSets {
    let kb = BindingSet::new("kb", "pages")
        .function(BindingFn::new("page", |_: BindingCall| async move { Ok(json!(1)) }).pure());
    BindingSets::new(vec![kb]).unwrap()
}

struct AllowAll;

#[async_trait::async_trait]
impl PermissionResolver for AllowAll {
    async fn resolve(&self, _ctx: &ResolveCtx<'_>, _tool: &str, _input: &str) -> Grade {
        Grade::Allow
    }
}

fn builder() -> EngineBuilder {
    Engine::builder(
        Arc::new(|| Box::new(scripted()) as Box<dyn entanglement_core::Llm>),
        entanglement_runtime::ToolRegistry::new().shared(),
        Arc::new(AllowAll),
        Arc::new(Recorded::default()),
    )
}

#[tokio::test]
async fn a_script_only_setting_with_script_off_is_a_build_error() {
    let libraries =
        ScriptLibraries::new(vec![ScriptLibrary::new("num", "pub fn one() { 1 }")]).unwrap();
    let built = builder()
        .script(false)
        .binding_sets(sets())
        .script_libraries(libraries)
        .build();
    match built {
        Err(ConfigError::Conflicting(why)) => {
            assert!(
                why.contains("binding_sets") && why.contains("script_libraries"),
                "{why}"
            );
        }
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("script off with binding sets must not build"),
    }
    // Each alone builds: the tool off, or the sets with the tool on.
    builder().script(false).build().unwrap().shutdown().await;
    builder()
        .binding_sets(sets())
        .build()
        .unwrap()
        .shutdown()
        .await;
}

/// The default modes preamble follows the knob: off, the system prompt
/// names no script (nor the script-only `http` module); on, it keeps the
/// default bytes. Combined with `request_mode` off, both drop.
#[tokio::test]
async fn the_default_preamble_names_scripts_only_when_served() {
    use crate::request_mode_knobs::{builder as recording, run};
    use entanglement_runtime::mode::describe::{modes_preamble, modes_preamble_with};

    let (b, seen) = recording("build");
    let on = run(b, seen, "research").await.system;
    assert!(on.contains(&modes_preamble()), "{on}");

    let (b, seen) = recording("build");
    let off = run(b.script(false), seen, "research").await.system;
    assert!(off.contains(&modes_preamble_with(true, false)), "{off}");
    let word = regex::Regex::new(r"(?i)\bscript").unwrap();
    assert!(!word.is_match(&off), "{off}");

    let (b, seen) = recording("build");
    let neither = run(b.script(false).request_mode(false), seen, "research")
        .await
        .system;
    assert!(
        neither.contains(&modes_preamble_with(false, false)),
        "{neither}"
    );
}
