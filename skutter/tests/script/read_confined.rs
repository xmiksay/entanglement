//! #1048 (ADR-0273): a script launched read-graded (no card, in a mode that
//! read-grades scripts) stays **read-confined** for its whole run. After the
//! session moves to `build` — a `propose_plan` approval or a plain mode
//! switch — its next write and exec are refused (it never passed `build`'s
//! launch card), while a read still runs.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, EngineConfig, Holly, InMsg, Llm, LlmRequest, LlmResponse, LlmStream,
    MessageRole, OutEvent, Permission, PermissionProfile, SessionId, ToolCall,
};
use entanglement_runtime::mode::{Limits, Mode, ModeTable, Rules};
use entanglement_runtime::policy::{InMemoryGrantStore, ModeResolver};
use entanglement_runtime::tool_names::{POLL_TOOL, PROPOSE_PLAN_TOOL, SCRIPT_TOOL};
use entanglement_runtime::tool_runner::ToolExecutor;
use serde_json::json;
use skutter::host::{host_tools_with, BashTool, HostToolOptions};

use super::background_follow::{any, no_card, until};
use super::background_follow_mode::{gate, wait_for_file, wait_on};
use super::script_live_authority::{fold_mode, Modes};
use super::TempDir;

/// `research` and `plan` read-grade a launch (a class `write` deny) and let
/// `bash` run; `build` cards a launch and allows everything else — so a
/// confined run's write or exec there would run unless it is refused.
fn table() -> Arc<ModeTable> {
    let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let mode = |name: &str, deny: &[&str], prompt: &[&str]| Mode {
        name: name.to_string(),
        default: Permission::Allow,
        rules: Rules::from_lists(&list(deny), &[], &list(prompt)),
        limits: Limits::default(),
    };
    let modes = vec![
        mode("research", &["write", "plan"], &[]),
        mode("plan", &["write"], &[]),
        mode("build", &[], &["script"]),
    ];
    Arc::new(ModeTable::new(modes).expect("valid table"))
}

/// A fresh `go` launches the script in the background, `plan` proposes a
/// plan, `wait <handle>` polls the script to its end; every other round
/// answers.
struct Model {
    script: String,
}

#[async_trait]
impl Llm for Model {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let fresh = req
            .messages
            .iter()
            .rposition(|m| m.role == MessageRole::User && !m.text().starts_with("[mode: "))
            .filter(|&i| {
                !req.messages[i..]
                    .iter()
                    .any(|m| m.role == MessageRole::Tool)
            })
            .map(|i| req.messages[i].text());
        let call = |name: &str, input: serde_json::Value| ToolCall {
            id: "t1".into(),
            name: name.into(),
            input: input.to_string(),
            provider_meta: None,
        };
        let next = match fresh.as_deref() {
            Some("go") => Some(call(
                SCRIPT_TOOL,
                json!({"script": self.script, "background": true}),
            )),
            Some("plan") => Some(call(PROPOSE_PLAN_TOOL, json!({"content": "# Plan\n"}))),
            Some(text) => text
                .strip_prefix("wait ")
                .map(|handle| call(POLL_TOOL, json!({"handle": handle, "timeout_secs": 0}))),
            None => None,
        };
        Ok(stream_from_response(LlmResponse {
            text: if next.is_some() { "" } else { "ok" }.into(),
            tool_calls: next.into_iter().collect(),
            ..Default::default()
        }))
    }
}

fn engine(root: &Path, script: String) -> (Holly, Modes) {
    let agents = skutter::agents::built_in_registry().expect("built-in agents must parse");
    let holly = Holly::spawn(EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(Model {
                script: script.clone(),
            }) as Box<dyn Llm>
        }),
        agents: agents.clone(),
        ..EngineConfig::default()
    });
    let base = PermissionProfile::new(Permission::Allow);
    let mut tools = host_tools_with(root.to_path_buf(), HostToolOptions::default());
    tools.register(BashTool::new(root.to_path_buf()));
    let tools = tools.shared();
    let modes: Modes = Arc::default();
    let resolver = Arc::new(ModeResolver::new(
        modes.clone(),
        table(),
        tools.clone(),
        base.clone(),
        Some(root.to_path_buf()),
    ));
    let _executor = ToolExecutor::builder(&holly, tools)
        .agents(agents)
        .base(base)
        .perm_modes(modes.clone())
        .resolver(resolver)
        .grants(Arc::new(InMemoryGrantStore::new()))
        .mode_table(table())
        .root(root.to_path_buf())
        .spawn();
    (holly, modes)
}

/// How the session leaves its read-grading mode for `build`.
enum Switch {
    SetMode,
    PlanApproval,
}

/// Launch the confined script in `from`, switch to `build` while it waits,
/// let it go on, and return its final poll.
async fn confined_run(tag: &str, from: &str, switch: Switch) -> (TempDir, String) {
    let dir = TempDir::new(tag);
    std::fs::write(dir.path.join("r.txt"), "readable\n").unwrap();
    let (g1, waiting) = (gate(&dir, "g1"), gate(&dir, "waiting"));
    let script = format!(
        r#"{} let w = match fs::write("w.txt", "x").await {{ Ok(_) => "ran", Err(e) => e.message }};
let b = match host::bash("touch b.txt").await {{ Ok(_) => "ran", Err(e) => e.message }};
let r = host::read("r.txt").await?;
`${{w}}|${{b}}|read:${{r.len() > 0}}`"#,
        wait_on(&g1, Some(&waiting))
    );
    let (holly, modes) = engine(&dir.path, script);
    let s = SessionId::new("s");
    let mut sub = holly.subscribe();
    fold_mode(&holly, &modes, &s, from).await;
    holly.send(InMsg::prompt(s.clone(), "go")).await.unwrap();
    let launched = until(&mut sub, "the launch's handle", no_card, |ev| {
        matches!(ev, OutEvent::ToolOutput { session, tool, .. } if session == &s && tool == SCRIPT_TOOL)
    })
    .await;
    let OutEvent::ToolOutput { output, .. } = launched else {
        unreachable!("matched a ToolOutput")
    };
    let handle = output
        .strip_prefix("[background script ")
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or_else(|| panic!("no handle in {output}"))
        .to_string();
    wait_for_file(&waiting).await;

    match switch {
        Switch::SetMode => fold_mode(&holly, &modes, &s, "build").await,
        Switch::PlanApproval => {
            holly.send(InMsg::prompt(s.clone(), "plan")).await.unwrap();
            let card = until(&mut sub, "the plan card", any, |ev| {
                matches!(ev, OutEvent::ToolRequest { session, tool, .. } if session == &s && tool == PROPOSE_PLAN_TOOL)
            })
            .await;
            let OutEvent::ToolRequest { request_id, .. } = card else {
                unreachable!("matched a ToolRequest")
            };
            holly
                .send(InMsg::Approve {
                    session: s.clone(),
                    request_id,
                    scope: Default::default(),
                    mode: Some("build".into()),
                    run_all: false,
                })
                .await
                .unwrap();
            until(&mut sub, "the plan approval's turn", any, |ev| {
                matches!(ev, OutEvent::ToolOutput { session, tool, .. } if session == &s && tool == PROPOSE_PLAN_TOOL)
            })
            .await;
            // The approval's own `SetMode`, folded by the executor.
            fold_mode(&holly, &modes, &s, "build").await;
        }
    }
    std::fs::write(&g1, "").unwrap();
    holly
        .send(InMsg::prompt(s.clone(), format!("wait {handle}")))
        .await
        .unwrap();
    let polled = until(&mut sub, "the script's final poll", no_card, |ev| {
        matches!(ev, OutEvent::ToolOutput { session, tool, .. } if session == &s && tool == POLL_TOOL)
    })
    .await;
    let OutEvent::ToolOutput { output, .. } = polled else {
        unreachable!("matched a ToolOutput")
    };
    (dir, output)
}

fn assert_confined(dir: &TempDir, out: &str) {
    assert_eq!(
        out.matches("launched in a read-only mode").count(),
        2,
        "the write and the exec are refused: {out}"
    );
    assert!(
        out.contains("relaunch it to act with mode `build`"),
        "{out}"
    );
    assert!(out.contains("read:true"), "a read still runs: {out}");
    assert!(!dir.path.join("w.txt").exists());
    assert!(!dir.path.join("b.txt").exists());
}

#[tokio::test]
async fn a_research_script_stays_read_only_after_a_switch_to_build() {
    let (dir, out) = confined_run("confined-research", "research", Switch::SetMode).await;
    assert_confined(&dir, &out);
}

#[tokio::test]
async fn a_plan_script_stays_read_only_after_the_plan_is_approved_into_build() {
    let (dir, out) = confined_run("confined-plan", "plan", Switch::PlanApproval).await;
    assert_confined(&dir, &out);
}
