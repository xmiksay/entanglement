//! #1020: named script libraries through the real executor — a prelude
//! library composing a tool binding (only the binding call is graded), and
//! per-session libraries from the policy snapshot, listed by `list_skills`
//! and re-read after a refresh, forward only.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use entanglement_core::{content_text, MessageRole, SessionId};
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::script_library::{ScriptLibraries, ScriptLibrary};
use entanglement_runtime::session_policy::{PolicyContext, SessionPolicy, SessionPolicyResolver};
use entanglement_runtime::{Engine, ToolRegistry};
use serde_json::json;

use crate::script_bindings::FetchDoc;
use crate::session_policy::{output, turn, Recorded, Scripted, Step};

/// Allows everything, recording each graded tool name.
#[derive(Clone, Default)]
struct Graded(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl PermissionResolver for Graded {
    async fn resolve(&self, _ctx: &ResolveCtx<'_>, tool: &str, _input: &str) -> Grade {
        self.0.lock().unwrap().push(tool.to_string());
        Grade::Allow
    }
}

fn script(id: &'static str, source: &str) -> Step {
    (id, "script", json!({"script": source}).to_string())
}

fn engine(
    scripted: Scripted,
    graded: Graded,
    prelude: ScriptLibraries,
    policy: SessionPolicyResolver,
) -> Engine {
    let mut tools = ToolRegistry::new();
    tools.register(FetchDoc);
    Engine::builder(
        Arc::new(move || Box::new(scripted.clone()) as Box<dyn entanglement_core::Llm>),
        tools.shared(),
        Arc::new(graded),
        Arc::new(Recorded::default()),
    )
    .script_libraries(prelude)
    .session_policy(policy)
    .build()
    .expect("the default config is valid")
}

#[tokio::test]
async fn a_library_composes_a_binding_and_only_the_binding_is_graded() {
    let prelude = ScriptLibraries::new(vec![ScriptLibrary::new(
        "pages",
        "pub async fn page_length(path) { docs::fetch(path).await?.len() }",
    )
    .with_description("page helpers")])
    .unwrap();
    let scripted = Scripted::new(vec![(
        "go",
        vec![
            script("s", r#"pages::page_length("/test").await"#),
            ("l", "list_skills", "{}".into()),
            script("old", r#"skill::pages::page_length("/test").await"#),
        ],
    )]);
    let graded = Graded::default();
    let engine = engine(
        scripted,
        graded.clone(),
        prelude,
        Arc::new(|_: &PolicyContext| SessionPolicy::default()),
    );
    let outs = turn(&engine, &SessionId::new("t:1"), "go").await;
    let (out, is_error) = output(&outs, "s");
    let want = r#"doc for {"path":"/test"}"#.len().to_string();
    assert!(!is_error && out.contains(&want), "{out}");
    let graded = graded.0.lock().unwrap().clone();
    assert!(graded.iter().any(|t| t == "fetch"), "{graded:?}");
    assert!(
        graded.iter().all(|t| t == "fetch" || t == "script"),
        "the library call itself is never graded: {graded:?}"
    );
    let (listed, _) = output(&outs, "l");
    assert!(
        listed.contains("pages — page helpers")
            && listed.contains("pages::page_length(path).await"),
        "{listed}"
    );
    // The removed 0.8 namespace: refused, with the way to its successor.
    let (old, is_error) = output(&outs, "old");
    assert!(
        is_error && old.contains("`skill::<skill>::<fn>` namespace is gone"),
        "{old}"
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn per_session_libraries_come_from_the_policy_and_a_refresh_is_forward_only() {
    let version = Arc::new(Mutex::new("v1"));
    let policy: SessionPolicyResolver = {
        let version = version.clone();
        Arc::new(move |ctx: &PolicyContext| {
            let tenant = ctx.session.to_string();
            let tenant = tenant.split(':').next().unwrap_or_default().to_string();
            let tag = format!("{tenant}-{}", version.lock().unwrap());
            SessionPolicy {
                script_libraries: vec![ScriptLibrary::new(
                    "tag",
                    format!(r#"pub fn who() {{ "{tag}" }}"#),
                )],
                ..SessionPolicy::default()
            }
        })
    };
    // The prelude's `tag` is replaced by each session's own.
    let prelude = ScriptLibraries::new(vec![
        ScriptLibrary::new("tag", r#"pub fn who() { "prelude" }"#),
        ScriptLibrary::new("num", "pub fn dbl(n) { n * 2 }"),
    ])
    .unwrap();
    let scripted = Scripted::new(vec![("go", vec![script("s", "[tag::who(), num::dbl(2)]")])]);
    let engine = engine(scripted.clone(), Graded::default(), prelude, policy);
    let (a, b) = (SessionId::new("a:1"), SessionId::new("b:1"));
    let who = |outs: &Vec<(String, String, bool)>| output(outs, "s").0.to_string();
    assert!(who(&turn(&engine, &a, "go").await).contains(r#"["a-v1",4]"#));
    assert!(who(&turn(&engine, &b, "go").await).contains(r#"["b-v1",4]"#));

    *version.lock().unwrap() = "v2";
    // Unmarked, the snapshot stands.
    assert!(who(&turn(&engine, &a, "go").await).contains("a-v1"));
    assert!(engine.policies().refresh(&a));
    assert!(who(&turn(&engine, &a, "go").await).contains("a-v2"));
    assert!(who(&turn(&engine, &b, "go").await).contains("b-v1"));
    // Forward only: the earlier results stay in the history as they were.
    let last = scripted.requests(&a.to_string()).pop().expect("a request");
    let tool_texts: Vec<String> = last
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::Tool)
        .map(|m| content_text(&m.content))
        .collect();
    assert!(
        tool_texts.iter().any(|t| t.contains("a-v1")),
        "{tool_texts:?}"
    );
    engine.shutdown().await;
}
