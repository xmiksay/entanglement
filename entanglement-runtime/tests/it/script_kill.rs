//! #1019: a background script's `kill` drops the run at once, but never a
//! tracked file write half-done — the write finishes on its own task and
//! records its `FileChange` (ADR-0212).

use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::protocol::FileChangeKind;
use entanglement_core::{InMsg, OutEvent, Permission, SessionId};
use entanglement_runtime::attendance::Attendance;
use entanglement_runtime::capability::Capability;
use entanglement_runtime::script::ScriptLimits;
use entanglement_runtime::script_ops::ScriptRegistry;
use entanglement_runtime::tool_binding::{ScriptArg, ScriptBinding};
use entanglement_runtime::{Tool, ToolRegistry};
use tokio::sync::Notify;

use crate::script_bindings::{script_call, spawn_with_scripts, table};
use crate::unattended_mode::done_text;

/// A write that takes a while: signals its start, then writes and records.
#[derive(Clone, Default)]
struct SlowWrite {
    started: Arc<Notify>,
    wrote: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Tool for SlowWrite {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("write")
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Write]
    }
    fn script_unbounded(&self) -> bool {
        true
    }
    async fn run(&self, input: &str) -> anyhow::Result<String> {
        self.started.notify_one();
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.wrote.lock().unwrap().push(input.to_string());
        entanglement_runtime::file_change::record("out.txt".into(), FileChangeKind::Create, b"x");
        Ok("wrote".into())
    }
    fn script_bindings(&self) -> &'static [ScriptBinding] {
        &[ScriptBinding {
            path: "fs::write",
            params: &[("path", ScriptArg::Str), ("content", ScriptArg::Str)],
            json: false,
            budget_key: None,
            doc: "fs::write(path, content)",
        }]
    }
}

#[tokio::test]
async fn a_kill_lets_an_in_flight_write_finish_and_record() {
    let write = SlowWrite::default();
    let mut reg = ToolRegistry::new();
    reg.register(write.clone());
    let scripts = ScriptRegistry::new();
    let input = serde_json::json!({
        "script": r#"fs::write("out.txt", "x").await?; print("after"); "done""#,
        "background": true
    });
    let holly = spawn_with_scripts(
        reg,
        table(Permission::Allow, &[]),
        vec![script_call("r1", input), done_text()],
        ScriptLimits::default(),
        Attendance::new(),
        scripts.clone(),
    );
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), write.started.notified())
        .await
        .expect("the write never started");
    let handle = scripts
        .snapshot_ops(Some(&sid))
        .pop()
        .expect("the background script is listed")
        .handle;
    scripts.poll(&handle, &sid, true, 0).await.expect("kill");
    // The run ends stopped, without waiting for the write…
    let end = scripts.poll(&handle, &sid, false, 2).await.expect("poll");
    assert!(!end.running && end.stopped, "the kill did not stop the run");
    let text = String::from_utf8_lossy(&end.output).to_string();
    assert!(!text.contains("after"), "the script ran on: {text}");
    // …and the write still lands, with its FileChange.
    let mut changed = false;
    while !changed {
        match tokio::time::timeout(Duration::from_secs(3), sub.recv()).await {
            Ok(Ok(OutEvent::FileChange { path, .. })) => changed = path == "out.txt",
            Ok(Ok(_)) => {}
            other => panic!("no FileChange for the write: {other:?}"),
        }
    }
    assert_eq!(write.wrote.lock().unwrap().len(), 1);
}

/// The foreground twin: a `Stop` aborts the run's task mid-write, and the
/// write still finishes and records — it runs on a task of its own.
#[tokio::test]
async fn a_stop_lets_an_in_flight_write_finish_and_record() {
    let write = SlowWrite::default();
    let mut reg = ToolRegistry::new();
    reg.register(write.clone());
    let input = serde_json::json!({
        "script": r#"fs::write("out.txt", "x").await?; "done""#
    });
    let holly = spawn_with_scripts(
        reg,
        table(Permission::Allow, &[]),
        vec![script_call("r1", input), done_text()],
        ScriptLimits::default(),
        Attendance::new(),
        ScriptRegistry::new(),
    );
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), write.started.notified())
        .await
        .expect("the write never started");
    holly
        .send(InMsg::Stop {
            session: sid.clone(),
        })
        .await
        .unwrap();
    let mut changed = false;
    while !changed {
        match tokio::time::timeout(Duration::from_secs(3), sub.recv()).await {
            Ok(Ok(OutEvent::FileChange { path, .. })) => changed = path == "out.txt",
            Ok(Ok(_)) => {}
            other => panic!("no FileChange for the write: {other:?}"),
        }
    }
    assert_eq!(write.wrote.lock().unwrap().len(), 1);
}
