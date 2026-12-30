//! #1019: a `script` run's bounds and its parks — the instruction budget,
//! the memory limit, serialized nested calls, a compat-module write parking
//! its card mid-script, `Stop` during that park, and the wall clock paused
//! while it waits.

use std::borrow::Cow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{InMsg, OutEvent, Permission, SessionId};
use entanglement_runtime::attendance::Attendance;
use entanglement_runtime::capability::Capability;
use entanglement_runtime::host_ns::{ScriptArg, ScriptBinding};
use entanglement_runtime::script::ScriptLimits;
use entanglement_runtime::{Tool, ToolRegistry};

use crate::attended_mode::{approve, card};
use crate::script_bindings::{output, run_allowed, script_call, spawn, table, FetchDoc, WriteFile};
use crate::unattended_mode::{collect, collect_for, done_text};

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
    let write = WriteFile::default();
    let mut reg = ToolRegistry::new();
    reg.register(FetchDoc);
    reg.register(write.clone());
    let mut input = serde_json::json!({ "script": WRITE_SCRIPT });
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

/// #1019: a `Stop` while the write's card waits drops the whole run — the
/// write never happens and the script owes no output.
#[tokio::test]
async fn stop_during_a_parked_approval_drops_the_run() {
    let (write, holly) = writer(None);
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    card(&mut sub, &sid).await;
    let after = holly.subscribe();
    holly
        .send(InMsg::Stop {
            session: sid.clone(),
        })
        .await
        .unwrap();
    let events = collect_for(after, &sid, Duration::from_millis(500)).await;
    assert!(
        output(&events).is_none_or(|o| !o.contains("=> ")),
        "{events:?}"
    );
    assert!(
        write.0.lock().unwrap().is_empty(),
        "the write ran after Stop"
    );
}

/// #1019: time parked on a card does not count — a park longer than the
/// whole timeout still lets the script finish.
#[tokio::test]
async fn the_clock_is_paused_while_a_card_waits() {
    let (write, holly) = writer(Some(1));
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
