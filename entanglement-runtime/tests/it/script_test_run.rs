//! #1042: an embedder's test run is read-only — a write or exec is refused
//! `denied` and never runs, a read that would ask is refused, a read that
//! is allowed runs — fails closed against an id that is not live, is
//! cancelled by the session's `Stop` and by dropping its future, and never
//! re-resolves or announces the session's policy (ADR-0270).

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{InMsg, OutEvent, SessionId};
use entanglement_runtime::capability::Capability;
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::script::{ScriptTest, SourceKind};
use entanglement_runtime::session_policy::{PolicyContext, SessionPolicy};
use entanglement_runtime::tool_binding::{ScriptArg, ScriptBinding};
use entanglement_runtime::{Engine, Tool, ToolRegistry};

use crate::script_bindings::{FetchDoc, WriteFile};
use crate::session_policy::{turn, Recorded, Scripted};

/// A read the resolver asks for, bound at `docs::lookup(path)`.
struct Lookup;

#[async_trait]
impl Tool for Lookup {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("lookup")
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Read]
    }
    async fn run(&self, _input: &str) -> anyhow::Result<String> {
        panic!("a test run never runs an asked call");
    }
    fn script_bindings(&self) -> &'static [ScriptBinding] {
        &[ScriptBinding {
            path: "docs::lookup",
            params: &[("path", ScriptArg::Str)],
            json: false,
            budget_key: None,
            doc: "docs::lookup(path)",
        }]
    }
}

/// An allowed read that takes its time, bound at `docs::slow(path)`:
/// `started` once it runs, `finished` if it ever ends, `dropped` when its
/// future is dropped unfinished.
#[derive(Clone, Default)]
struct Slow {
    started: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

struct OnDrop(Arc<AtomicBool>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl Tool for Slow {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("slow")
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Read]
    }
    async fn run(&self, _input: &str) -> anyhow::Result<String> {
        let guard = OnDrop(self.dropped.clone());
        self.started.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(20)).await;
        std::mem::forget(guard);
        self.finished.store(true, Ordering::SeqCst);
        Ok("late".into())
    }
    fn script_bindings(&self) -> &'static [ScriptBinding] {
        &[ScriptBinding {
            path: "docs::slow",
            params: &[("path", ScriptArg::Str)],
            json: false,
            budget_key: None,
            doc: "docs::slow(path)",
        }]
    }
}

/// Allows `fetch` and `slow`, asks for everything else; records each
/// graded name.
#[derive(Clone, Default)]
struct Graded(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl PermissionResolver for Graded {
    async fn resolve(&self, _ctx: &ResolveCtx<'_>, tool: &str, _input: &str) -> Grade {
        self.0.lock().unwrap().push(tool.to_string());
        match tool {
            "fetch" | "slow" => Grade::Allow,
            _ => Grade::Ask(None),
        }
    }
}

struct Rig {
    engine: Engine,
    graded: Graded,
    writes: WriteFile,
    slow: Slow,
    /// How often the session policy resolver ran.
    resolved: Arc<AtomicUsize>,
}

fn rig() -> Rig {
    let (graded, writes, slow) = (Graded::default(), WriteFile::default(), Slow::default());
    let mut tools = ToolRegistry::new();
    tools.register(FetchDoc);
    tools.register(writes.clone());
    tools.register(Lookup);
    tools.register(slow.clone());
    let scripted = Scripted::new(vec![("go", Vec::new()), ("again", Vec::new())]);
    let resolved = Arc::new(AtomicUsize::new(0));
    let count = resolved.clone();
    let engine = Engine::builder(
        Arc::new(move || Box::new(scripted.clone()) as Box<dyn entanglement_core::Llm>),
        tools.shared(),
        Arc::new(graded.clone()),
        Arc::new(Recorded::default()),
    )
    .session_policy(Arc::new(move |_: &PolicyContext| {
        count.fetch_add(1, Ordering::SeqCst);
        SessionPolicy::default()
    }))
    .build()
    .expect("a valid config");
    Rig {
        engine,
        graded,
        writes,
        slow,
        resolved,
    }
}

fn source(source: &str) -> ScriptTest {
    ScriptTest {
        source: source.into(),
        ..ScriptTest::default()
    }
}

#[tokio::test]
async fn a_test_run_is_read_only() {
    let rig = rig();
    let sid = SessionId::new("t:1");
    turn(&rig.engine, &sid, "go").await;
    let run = |src: &'static str| {
        let (engine, sid) = (&rig.engine, sid.clone());
        async move { engine.test_script(&sid, source(src)).await.unwrap() }
    };
    // A write is refused `denied` before grading, and never runs.
    let failed = run("fs::write(\"a.txt\", \"x\").await?; 1")
        .await
        .outcome
        .unwrap_err();
    assert_eq!(failed.code, "denied");
    assert!(failed.message.contains("read-only"), "{failed:?}");
    assert!(rig.writes.0.lock().unwrap().is_empty());
    assert!(!rig.graded.0.lock().unwrap().iter().any(|t| t == "write"));
    // A read that would ask is graded, then refused: no card.
    let failed = run("docs::lookup(\"/x\").await?; 1")
        .await
        .outcome
        .unwrap_err();
    assert_eq!(failed.code, "denied");
    assert!(failed.message.contains("never asks"), "{failed:?}");
    assert!(rig.graded.0.lock().unwrap().iter().any(|t| t == "lookup"));
    // An allowed read runs.
    let ran = run("docs::fetch(\"/x\").await").await;
    assert_eq!(
        ran.outcome,
        Ok(serde_json::json!(r#"doc for {"path":"/x"}"#))
    );
    rig.engine.shutdown().await;
}

#[tokio::test]
async fn an_id_that_is_not_live_runs_no_graded_call() {
    let rig = rig();
    let ran = rig
        .engine
        .test_script(
            &SessionId::new("t:none"),
            source("docs::fetch(\"/x\").await"),
        )
        .await
        .unwrap();
    let failed = ran.outcome.unwrap_err();
    assert_eq!(failed.code, "denied");
    assert!(failed.message.contains("not live"), "{failed:?}");
    assert!(rig.graded.0.lock().unwrap().is_empty(), "never graded");
    // A pure script still runs.
    let ran = rig
        .engine
        .test_script(&SessionId::new("t:none"), source("1 + 1"))
        .await
        .unwrap();
    assert_eq!(ran.outcome, Ok(serde_json::json!(2)));
    rig.engine.shutdown().await;
}

async fn until(flag: &AtomicBool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !flag.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("never happened");
}

#[tokio::test]
async fn a_live_stop_cancels_a_test_run() {
    let rig = rig();
    let sid = SessionId::new("t:1");
    turn(&rig.engine, &sid, "go").await;
    let run = rig
        .engine
        .test_script(&sid, source("docs::slow(\"/x\").await"));
    let stop = async {
        until(&rig.slow.started).await;
        rig.engine
            .holly()
            .send(InMsg::Stop {
                session: sid.clone(),
            })
            .await
            .unwrap();
    };
    let (answer, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, stop) })
            .await
            .expect("a Stop ends the test run");
    assert!(answer.is_err(), "cancelled: {answer:?}");
    until(&rig.slow.dropped).await;
    assert!(!rig.slow.finished.load(Ordering::SeqCst));
    rig.engine.shutdown().await;
}

#[tokio::test]
async fn dropping_the_future_aborts_the_run() {
    let rig = rig();
    let sid = SessionId::new("t:1");
    turn(&rig.engine, &sid, "go").await;
    let test = rig
        .engine
        .test_script(&sid, source("docs::slow(\"/x\").await"));
    let cut = tokio::time::timeout(Duration::from_millis(300), test).await;
    assert!(cut.is_err(), "still running at the cut");
    assert!(rig.slow.started.load(Ordering::SeqCst));
    until(&rig.slow.dropped).await;
    assert!(!rig.slow.finished.load(Ordering::SeqCst));
    rig.engine.shutdown().await;
}

/// A probe is neither a round nor a call of the session: a stale snapshot
/// stays stale, unannounced, until the session's next round.
#[tokio::test]
async fn a_probe_never_re_resolves_the_policy() {
    let rig = rig();
    let sid = SessionId::new("t:1");
    turn(&rig.engine, &sid, "go").await;
    let before = rig.resolved.load(Ordering::SeqCst);
    assert!(rig.engine.policies().refresh(&sid));
    let mut events = rig.engine.holly().subscribe();
    let found = rig
        .engine
        .check_script(&sid, "docs::fetch(\"/x\")", SourceKind::Script)
        .await
        .unwrap();
    assert!(found.is_empty(), "{found:#?}");
    let ran = rig
        .engine
        .test_script(&sid, source("docs::fetch(\"/x\").await"))
        .await
        .unwrap();
    assert!(ran.outcome.is_ok(), "{ran:?}");
    assert_eq!(rig.resolved.load(Ordering::SeqCst), before, "no re-resolve");
    while let Ok(ev) = events.try_recv() {
        assert!(
            !matches!(ev, OutEvent::PolicyChanged { .. }),
            "a probe announced {ev:?}"
        );
    }
    // The session's next round re-resolves it.
    turn(&rig.engine, &sid, "again").await;
    assert!(rig.resolved.load(Ordering::SeqCst) > before);
    rig.engine.shutdown().await;
}
