//! #1019: a `script` run's bounds and its parks — the instruction budget,
//! the memory limit, serialized nested calls, a compat-module write parking
//! its card mid-script, and the wall clock paused
//! while it waits.

use std::borrow::Cow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{InMsg, OutEvent, Permission, SessionId};
use entanglement_runtime::attendance::Attendance;
use entanglement_runtime::capability::Capability;
use entanglement_runtime::script::ScriptLimits;
use entanglement_runtime::tool_binding::{ScriptArg, ScriptBinding};
use entanglement_runtime::{Tool, ToolRegistry};

use crate::attended_mode::{approve, card};
use crate::script_bindings::{output, run_allowed, script_call, spawn, table, FetchDoc, WriteFile};
use crate::unattended_mode::{collect, done_text};

#[tokio::test]
async fn the_instruction_budget_ends_a_runaway_loop() {
    let limits = ScriptLimits {
        instructions: 50_000,
        ..ScriptLimits::default()
    };
    let out = run_allowed(
        serde_json::json!({"script": "let i = 0; loop { i += 1; }"}),
        limits,
    )
    .await;
    assert!(
        out.contains("script exceeded its instruction budget (50000 instructions)"),
        "{out}"
    );
}

#[tokio::test]
async fn the_memory_limit_ends_a_growing_value() {
    let limits = ScriptLimits {
        memory: 1024 * 1024,
        ..ScriptLimits::default()
    };
    let out = run_allowed(
        serde_json::json!({"script": r#"let v = []; loop { v.push("xxxxxxxxxxxxxxxxxxxxxxxx"); }"#}),
        limits,
    )
    .await;
    assert!(out.contains("script exceeded its memory limit"), "{out}");
}

/// `time::sleep` counts against the wall clock.
#[tokio::test]
async fn sleeping_past_the_timeout_ends_the_run() {
    let out = run_allowed(
        serde_json::json!({
            "script": "time::sleep(time::Duration::from_secs(5)).await; 1",
            "timeout": 1
        }),
        ScriptLimits::default(),
    )
    .await;
    assert!(out.contains("exceeded the 1s time limit"), "{out}");
}

/// Bound at `quick::go()`: answers at once. `unbounded` exempts it from the
/// script's budget, as a self-bounding command is.
struct Quick {
    unbounded: bool,
}

#[async_trait]
impl Tool for Quick {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("quick")
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Exec]
    }
    fn script_unbounded(&self) -> bool {
        self.unbounded
    }
    async fn run(&self, _input: &str) -> anyhow::Result<String> {
        tokio::time::sleep(Duration::from_millis(1)).await;
        Ok("ok".into())
    }
    fn script_bindings(&self) -> &'static [ScriptBinding] {
        &[ScriptBinding {
            path: "quick::go",
            params: &[],
            json: false,
            budget_key: None,
            doc: "quick::go()",
        }]
    }
}

/// #1019: a script that keeps calling quick bindings never lets the
/// deadline arm win on its own — the clock is checked before each call, so
/// the run still ends at its timeout, not at its instruction budget.
#[tokio::test]
async fn a_loop_of_quick_calls_still_times_out() {
    for unbounded in [false, true] {
        let mut reg = ToolRegistry::new();
        reg.register(Quick { unbounded });
        // Errors ignored: a bounded call cut near the deadline must not
        // end the loop before the clock does.
        let input = serde_json::json!({
            "script": "loop { let _ = quick::go().await; }",
            "timeout": 1
        });
        let holly = spawn(
            reg,
            table(Permission::Allow, &[]),
            vec![script_call("r1", input), done_text()],
            ScriptLimits::default(),
            Attendance::new(),
        );
        let sid = SessionId::new("s1");
        let sub = holly.subscribe();
        let started = std::time::Instant::now();
        holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
        let out = output(&collect(sub, &sid).await).unwrap_or_default();
        assert!(
            out.contains("exceeded the 1s time limit"),
            "unbounded={unbounded}: {out}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "unbounded={unbounded}"
        );
    }
}

/// Bound at `slow::tick(n)`: records the most calls in flight at once.
#[derive(Default, Clone)]
struct Slow {
    now: Arc<AtomicUsize>,
    max: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for Slow {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("slow")
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Read]
    }
    async fn run(&self, input: &str) -> anyhow::Result<String> {
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.max.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.now.fetch_sub(1, Ordering::SeqCst);
        Ok(input.to_string())
    }
    fn script_bindings(&self) -> &'static [ScriptBinding] {
        &[ScriptBinding {
            path: "slow::tick",
            params: &[("n", ScriptArg::Int)],
            json: false,
            budget_key: None,
            doc: "slow::tick(n)",
        }]
    }
}

/// Two futures joined still run one nested call at a time.
#[tokio::test]
async fn nested_calls_are_serialized() {
    let slow = Slow::default();
    let mut reg = ToolRegistry::new();
    reg.register(slow.clone());
    let script = "let (a, b) = std::future::join((slow::tick(1), slow::tick(2))).await; [a?, b?]";
    let holly = spawn(
        reg,
        table(Permission::Allow, &[]),
        vec![
            script_call("r1", serde_json::json!({ "script": script })),
            done_text(),
        ],
        ScriptLimits::default(),
        Attendance::new(),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let out = output(&collect(sub, &sid).await).unwrap_or_default();
    assert!(
        out.contains(r#"{\"n\":1}"#) && out.contains(r#"{\"n\":2}"#),
        "{out}"
    );
    assert_eq!(slow.max.load(Ordering::SeqCst), 1, "two calls overlapped");
}

const WRITE_SCRIPT: &str =
    r#"let d = docs::fetch("a").await?; fs::write("out.txt", d).await?; "ok""#;

/// A build-like mode: scripts and reads allowed, a write asks.
fn writer(timeout: Option<u64>) -> (WriteFile, entanglement_core::Holly) {
    writer_running(WRITE_SCRIPT, timeout)
}

/// [`writer`] running `script`.
fn writer_running(script: &str, timeout: Option<u64>) -> (WriteFile, entanglement_core::Holly) {
    let write = WriteFile::default();
    let mut reg = ToolRegistry::new();
    reg.register(FetchDoc);
    reg.register(write.clone());
    let mut input = serde_json::json!({ "script": script });
    if let Some(t) = timeout {
        input["timeout"] = t.into();
    }
    let attendance = Attendance::new();
    // Watched: the card waits for its approver instead of expiring.
    std::mem::forget(attendance.watch_all());
    let holly = spawn(
        reg,
        table(Permission::Ask, &["script", "fetch"]),
        vec![script_call("r1", input), done_text()],
        ScriptLimits::default(),
        attendance,
    );
    (write, holly)
}

/// #1019: a compat-module write parks its own card mid-script, as
/// `write (script)`; approving it lets the script finish.
#[tokio::test]
async fn a_compat_module_write_parks_a_card_mid_script() {
    let (write, holly) = writer(None);
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let mut rid = None;
    while rid.is_none() {
        match tokio::time::timeout(Duration::from_secs(5), sub.recv()).await {
            Ok(Ok(OutEvent::ToolRequest {
                request_id, tool, ..
            })) => {
                assert_eq!(tool, "write (script)");
                rid = Some(request_id);
            }
            Ok(Ok(_)) => {}
            other => panic!("no card: {other:?}"),
        }
    }
    assert!(
        write.0.lock().unwrap().is_empty(),
        "nothing written before approval"
    );
    let after = holly.subscribe();
    holly.send(approve(&sid, &rid.unwrap())).await.unwrap();
    let out = output(&collect(after, &sid).await).unwrap_or_default();
    assert_eq!(out, r#"=> "ok""#);
    assert_eq!(write.0.lock().unwrap().len(), 1);
}

/// #1019: time parked on a card does not count — a park longer than the
/// whole timeout still lets the script finish, with clock left for a
/// sleep after it (unpaused, the clock would be spent: the write cut at
/// its zero budget, or the run timed out before the sleep).
#[tokio::test]
async fn the_clock_is_paused_while_a_card_waits() {
    let script = r#"let d = docs::fetch("a").await?; fs::write("out.txt", d).await?;
        time::sleep(time::Duration::from_millis(300)).await; "ok""#;
    let (write, holly) = writer_running(script, Some(1));
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let rid = card(&mut sub, &sid).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let after = holly.subscribe();
    holly.send(approve(&sid, &rid)).await.unwrap();
    let out = output(&collect(after, &sid).await).unwrap_or_default();
    assert_eq!(out, r#"=> "ok""#);
    assert_eq!(write.0.lock().unwrap().len(), 1);
}

/// Bound at `rec::go()` with a `timeout` budget key: records the budget it
/// was handed.
#[derive(Default, Clone)]
pub(crate) struct Rec(pub(crate) Arc<std::sync::Mutex<Vec<u64>>>);

#[async_trait]
impl Tool for Rec {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("rec")
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Exec]
    }
    fn script_unbounded(&self) -> bool {
        true
    }
    async fn run(&self, input: &str) -> anyhow::Result<String> {
        let v: serde_json::Value = serde_json::from_str(input)?;
        self.0
            .lock()
            .unwrap()
            .push(v["timeout"].as_u64().unwrap_or(0));
        Ok("ok".into())
    }
    fn script_bindings(&self) -> &'static [ScriptBinding] {
        &[ScriptBinding {
            path: "rec::go",
            params: &[],
            json: false,
            budget_key: Some("timeout"),
            doc: "",
        }]
    }
}

/// #1019: a self-bounded call's budget is what is left when it is served,
/// not when the script made the future — awaited after a sleep, it gets
/// the rest of the clock, never the whole of it.
#[tokio::test]
async fn a_budget_key_is_filled_when_the_call_is_served() {
    let rec = Rec::default();
    let mut reg = ToolRegistry::new();
    reg.register(rec.clone());
    let input = serde_json::json!({
        "script": "let f = rec::go(); time::sleep(time::Duration::from_millis(2500)).await; f.await?",
        "timeout": 4
    });
    let holly = spawn(
        reg,
        table(Permission::Allow, &[]),
        vec![script_call("r1", input), done_text()],
        ScriptLimits::default(),
        Attendance::new(),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let out = output(&collect(sub, &sid).await).unwrap_or_default();
    assert_eq!(out, r#"=> "ok""#);
    assert_eq!(*rec.0.lock().unwrap(), [1], "budget at serve time");
}

/// #1019: a run has two outcomes, its value or its error — what it printed
/// is in neither.
#[tokio::test]
async fn prints_never_reach_the_result() {
    let out = run_allowed(
        serde_json::json!({"script": r#"println!("noise"); print("more"); 7"#}),
        ScriptLimits::default(),
    )
    .await;
    assert_eq!(out, "=> 7");
    let out = run_allowed(
        serde_json::json!({"script": r#"println!("noise"); Err("boom")?"#}),
        ScriptLimits::default(),
    )
    .await;
    assert_eq!(out, "script error: boom");
}

/// #1019: a binding future polled once and then dropped (the losing arm of
/// a `select`) has queued its call, but nobody waits on it — the call is
/// never run.
#[tokio::test]
async fn a_dropped_binding_future_never_runs_its_call() {
    let rec = Rec::default();
    let mut reg = ToolRegistry::new();
    reg.register(rec.clone());
    let script = r#"
        let r = select {
            _ = rec::go() => "called",
            _ = async { 1 } => "slept",
        };
        time::sleep(time::Duration::from_millis(200)).await;
        r"#;
    let holly = spawn(
        reg,
        table(Permission::Allow, &[]),
        vec![
            script_call("r1", serde_json::json!({ "script": script })),
            done_text(),
        ],
        ScriptLimits::default(),
        Attendance::new(),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let out = output(&collect(sub, &sid).await).unwrap_or_default();
    assert_eq!(out, r#"=> "slept""#);
    assert!(rec.0.lock().unwrap().is_empty(), "the dropped call ran");
}
