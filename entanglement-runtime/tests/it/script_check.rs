//! #1042: the engine handle's script check and test run, against a live
//! session's configuration — its tool bindings and policy libraries —
//! through the real executor. A test run is read-only and its reads are
//! graded, its prints come back, and nothing of it reaches the session's
//! log or its live events. Read-only, asks, cancellation and the policy
//! snapshot: `script_test_run`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{OutEvent, SessionId};
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::script::{ScriptTest, Severity, SourceKind};
use entanglement_runtime::script_library::ScriptLibrary;
use entanglement_runtime::session_policy::{PolicyContext, SessionPolicy};
use entanglement_runtime::{Engine, ToolRegistry};
use serde_json::json;

use crate::script_bindings::{FetchDoc, WriteFile};
use crate::session_policy::{turn, Recorded, Scripted};

/// Allows `fetch`, asks for everything else, recording each graded name.
#[derive(Clone, Default)]
struct AskWrites(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl PermissionResolver for AskWrites {
    async fn resolve(&self, _ctx: &ResolveCtx<'_>, tool: &str, _input: &str) -> Grade {
        self.0.lock().unwrap().push(tool.to_string());
        if tool == "fetch" {
            Grade::Allow
        } else {
            Grade::Ask(None)
        }
    }
}

struct Rig {
    engine: Engine,
    graded: AskWrites,
    writes: WriteFile,
    records: Recorded,
}

fn rig(script: bool) -> Rig {
    let (graded, writes, records) = (
        AskWrites::default(),
        WriteFile::default(),
        Recorded::default(),
    );
    let mut tools = ToolRegistry::new();
    tools.register(FetchDoc);
    tools.register(writes.clone());
    let scripted = Scripted::new(vec![("go", Vec::new())]);
    let mut builder = Engine::builder(
        Arc::new(move || Box::new(scripted.clone()) as Box<dyn entanglement_core::Llm>),
        tools.shared(),
        Arc::new(graded.clone()),
        Arc::new(records.clone()),
    )
    .script(script);
    if script {
        builder = builder.session_policy(Arc::new(|_: &PolicyContext| SessionPolicy {
            script_libraries: vec![ScriptLibrary::new(
                "pages",
                "pub async fn length(path) { docs::fetch(path).await?.len() }",
            )],
            ..SessionPolicy::default()
        }));
    }
    Rig {
        engine: builder.build().expect("a valid config"),
        graded,
        writes,
        records,
    }
}

#[tokio::test]
async fn check_reports_against_the_sessions_bindings_and_libraries() {
    let rig = rig(true);
    let sid = SessionId::new("t:1");
    turn(&rig.engine, &sid, "go").await;
    let check = |source: &'static str, kind: SourceKind| {
        let engine = &rig.engine;
        let sid = sid.clone();
        async move { engine.check_script(&sid, source, kind).await.unwrap() }
    };
    let found = check(
        "let a = docs::fetch(\"/x\").await?;\npages::length(\"/y\").await",
        SourceKind::Script,
    )
    .await;
    assert!(found.is_empty(), "{found:#?}");
    let found = check("let a = 1;\ndocs::nope(a).await", SourceKind::Script).await;
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].severity, Severity::Error);
    assert!(found[0].message.contains("docs::nope"), "{found:#?}");
    assert_eq!(found[0].span.as_ref().map(|s| s.line), Some(2));
    // A library: compiled as a run that calls it would, fn-only.
    let lib = SourceKind::Library("site".into());
    let found = check(
        "pub async fn total() { pages::length(\"/a\").await? + 1 }",
        lib.clone(),
    )
    .await;
    assert!(found.is_empty(), "{found:#?}");
    let found = check("pub fn f() { 1 }\nlet x = 2;", lib).await;
    assert_eq!(found[0].severity, Severity::Error, "{found:#?}");
    // Any id: one that is not live gets its policy as a fresh session.
    let found = rig
        .engine
        .check_script(
            &SessionId::new("t:other"),
            "pages::length(\"/z\")",
            SourceKind::Script,
        )
        .await
        .unwrap();
    assert!(found.is_empty(), "{found:#?}");
    rig.engine.shutdown().await;
}

#[tokio::test]
async fn a_test_run_is_graded_captures_prints_and_leaves_no_trace() {
    let rig = rig(true);
    let sid = SessionId::new("t:1");
    turn(&rig.engine, &sid, "go").await;
    // Let the tap write the turn, then count what it wrote.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let logged = rig.records.0.lock().unwrap().len();
    let mut events = rig.engine.holly().subscribe();

    let ran = rig
        .engine
        .test_script(
            &sid,
            ScriptTest {
                source: "println!(\"n={}\", args.n);\ndbg!(#{a: 1});\n\
                         pages::length(\"/x\").await"
                    .into(),
                args: json!({"n": 3}).as_object().unwrap().clone(),
                timeout: None,
            },
        )
        .await
        .unwrap();
    let want = r#"doc for {"path":"/x"}"#.len();
    assert_eq!(ran.outcome, Ok(json!(want)));
    assert_eq!(ran.output, "n=3\n{\"a\":1}\n");
    assert!(!ran.output_truncated);
    assert!(rig.graded.0.lock().unwrap().iter().any(|t| t == "fetch"));

    // A test run is read-only: a write is refused before grading, whatever
    // the mode, and never runs.
    let ran = rig
        .engine
        .test_script(
            &sid,
            ScriptTest {
                source: "fs::write(\"a.txt\", \"x\").await?; 1".into(),
                ..ScriptTest::default()
            },
        )
        .await
        .unwrap();
    let failed = ran.outcome.unwrap_err();
    assert_eq!(failed.code, "denied");
    assert!(failed.message.contains("read-only"), "{failed:?}");
    assert!(rig.writes.0.lock().unwrap().is_empty());
    assert!(!rig.graded.0.lock().unwrap().iter().any(|t| t == "write"));

    // Failures carry their code.
    let compile = |source: &str| ScriptTest {
        source: source.into(),
        ..ScriptTest::default()
    };
    let ran = rig
        .engine
        .test_script(&sid, compile("let = 1"))
        .await
        .unwrap();
    assert_eq!(ran.outcome.unwrap_err().code, "compile");
    let ran = rig
        .engine
        .test_script(&sid, compile("Err(\"boom\")?; 1"))
        .await
        .unwrap();
    assert_eq!(ran.outcome.unwrap_err().message, "boom");

    // Nothing reached the session: no card, no nested-call report, no record.
    tokio::time::sleep(Duration::from_millis(200)).await;
    while let Ok(ev) = events.try_recv() {
        assert!(
            !matches!(
                ev,
                OutEvent::ToolRequest { .. }
                    | OutEvent::NestedCall { .. }
                    | OutEvent::FileChange { .. }
                    | OutEvent::ToolOutput { .. }
            ),
            "a test run leaked {ev:?}"
        );
    }
    assert_eq!(rig.records.0.lock().unwrap().len(), logged);
    rig.engine.shutdown().await;
}

#[tokio::test]
async fn with_script_off_both_are_refused() {
    let rig = rig(false);
    let sid = SessionId::new("t:1");
    let err = rig
        .engine
        .check_script(&sid, "1", SourceKind::Script)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("script tool is off"), "{err}");
    let err = rig
        .engine
        .test_script(&sid, ScriptTest::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("script tool is off"), "{err}");
    rig.engine.shutdown().await;
}
