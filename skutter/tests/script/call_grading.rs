//! Per-call grading in a script (ADR-0249): an envelope tool with
//! `call_grading`, reached through its own script binding
//! (`app::invoke(target, #{…})`), is graded per call as the target.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use entanglement_core::{
    EngineConfig, Holly, LlmResponse, Permission, PermissionProfile, SessionId, ToolCall,
};
use entanglement_runtime::capability::Capability;
use entanglement_runtime::mode::{Limits, Mode, ModeTable, Rules};
use entanglement_runtime::policy::{
    Grade, GrantStore, InMemoryGrantStore, ModeResolver, PermissionResolver, ResolveCtx,
};
use entanglement_runtime::tool_binding::{ScriptArg, ScriptBinding};
use entanglement_runtime::tool_names::SCRIPT_TOOL;
use entanglement_runtime::tool_runner::ToolExecutor;
use entanglement_runtime::tools::{CallGrading, Tool};
use skutter::host::host_tools;

use super::{collect, collect_auto_approving, script_output, ScriptedLlm, TempDir};

// -- The envelope tool: dispatches by target, grades per call ----------------

struct InvokeTool {
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Tool for InvokeTool {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("invoke")
    }
    fn description(&self) -> &str {
        "dispatch to a host function"
    }
    fn script_bindings(&self) -> &'static [ScriptBinding] {
        const INVOKE: &[ScriptBinding] = &[ScriptBinding {
            path: "app::invoke",
            params: &[("tool", ScriptArg::Str), ("args", ScriptArg::Map)],
            json: false,
            budget_key: None,
            doc: "app::invoke(target, #{args}).await",
        }];
        INVOKE
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Write]
    }
    fn call_grading(&self, input: &str) -> Option<CallGrading> {
        let v: serde_json::Value = serde_json::from_str(input).ok()?;
        let target = v.get("tool")?.as_str()?;
        let caps: &'static [Capability] = if target.starts_with("read") {
            &[Capability::Read]
        } else {
            &[Capability::Write]
        };
        Some(CallGrading {
            name: target.to_string(),
            capabilities: caps,
        })
    }
    async fn run(&self, input: &str) -> anyhow::Result<String> {
        self.calls.lock().unwrap().push(input.to_string());
        let v: serde_json::Value = serde_json::from_str(input)?;
        let target = v["tool"].as_str().unwrap_or("?");
        Ok(format!("invoked:{target}"))
    }
}

// -- Helpers -----------------------------------------------------------------

fn ask_write_table() -> Arc<ModeTable> {
    let allow = vec!["read".to_string()];
    let prompt = vec!["write".to_string()];
    let mode = Mode {
        name: "build".to_string(),
        default: Permission::Allow,
        rules: Rules::from_lists(&[], &allow, &prompt),
        limits: Limits::default(),
    };
    Arc::new(ModeTable::new(vec![mode]).expect("valid"))
}

fn spawn_script(
    script: &str,
    root: &std::path::Path,
    calls: Arc<Mutex<Vec<String>>>,
    mode_table: Arc<ModeTable>,
    resolver: Option<Arc<dyn PermissionResolver>>,
) -> Holly {
    let input = serde_json::json!({ "script": script }).to_string();
    let scripted = Arc::new(vec![
        LlmResponse {
            tool_calls: vec![ToolCall {
                id: "t1".into(),
                name: SCRIPT_TOOL.into(),
                input,
                provider_meta: None,
            }],
            ..Default::default()
        },
        LlmResponse {
            text: "ok".into(),
            ..Default::default()
        },
    ]);
    let agents = skutter::agents::built_in_registry().expect("built-in agents parse");
    let holly = Holly::spawn(EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(ScriptedLlm::new((*scripted).clone())) as Box<dyn entanglement_core::Llm>
        }),
        agents: agents.clone(),
        ..EngineConfig::default()
    });
    super::answer_launch_cards(&holly);
    let mut tools = host_tools(root.to_path_buf());
    tools.register(InvokeTool { calls });
    let shared = tools.shared();
    let modes: Arc<Mutex<HashMap<SessionId, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let base = PermissionProfile::new(Permission::Allow);
    let resolver = resolver.unwrap_or_else(|| {
        Arc::new(ModeResolver::new(
            modes.clone(),
            mode_table.clone(),
            shared.clone(),
            base.clone(),
            None,
        ))
    });
    let grants: Arc<dyn GrantStore> = Arc::new(InMemoryGrantStore::new());
    let _exec = ToolExecutor::builder(&holly, shared)
        .agents(agents)
        .base(base)
        .perm_modes(modes)
        .resolver(resolver)
        .grants(grants)
        .mode_table(mode_table)
        .spawn();
    holly
}

// -- Tests -------------------------------------------------------------------

/// A read-graded target runs with no card; a write-graded target is asked.
#[tokio::test]
async fn call_grading_read_target_allowed_write_target_asked() {
    let dir = TempDir::new("call-grade-rw");
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    let holly = spawn_script(
        r#"
        let r = app::invoke("read_page", #{id: 1}).await?;
        let w = app::invoke("write_page", #{id: 2}).await?;
        `${r}|${w}`
        "#,
        &dir.path,
        calls.clone(),
        ask_write_table(),
        None,
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    super::prompt(&holly, &sid, "general").await;
    let events = collect_auto_approving(&holly, sub, &sid).await;
    let out = script_output(&events).expect("script output");
    assert!(out.contains("invoked:read_page"), "read ran: {out}");
    assert!(
        out.contains("invoked:write_page"),
        "write ran after approval: {out}"
    );
    // The read target ran without a card; the write target asked.
    let cards: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            entanglement_core::OutEvent::ToolRequest { tool, input, .. } => {
                Some((tool.clone(), input.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(cards.len(), 1, "only the write target asked: {cards:?}");
    // Carded under the graded target, not the `invoke` envelope (ADR-0249).
    assert_eq!(cards[0].0, "write_page (script)", "{cards:?}");
    assert!(
        cards[0].1.contains("write_page"),
        "the card is for write_page: {:?}",
        cards[0]
    );
}

/// A custom PermissionResolver that denies a specific target name sees the
/// target from call_grading, not the envelope tool name.
#[tokio::test]
async fn custom_resolver_sees_the_target_name() {
    struct DenyTarget;
    #[async_trait::async_trait]
    impl PermissionResolver for DenyTarget {
        async fn resolve(&self, _ctx: &ResolveCtx<'_>, tool: &str, _input: &str) -> Grade {
            if tool == "read_page" {
                Grade::Deny(None)
            } else {
                Grade::Allow
            }
        }
    }
    let dir = TempDir::new("call-grade-resolver");
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    let holly = spawn_script(
        r#"
        match app::invoke("read_page", #{}).await { Ok(r) => r, Err(e) => `denied:${e}` }
        "#,
        &dir.path,
        calls.clone(),
        super::allow_all_table(),
        Some(Arc::new(DenyTarget)),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    super::prompt(&holly, &sid, "general").await;
    let events = collect(sub, &sid).await;
    let out = script_output(&events).expect("script output");
    assert!(
        out.contains("denied:"),
        "the resolver denied read_page: {out}"
    );
    assert!(calls.lock().unwrap().is_empty(), "nothing ran");
}

/// An Always grant after approval is stored under the target name.
#[tokio::test]
async fn always_grant_stored_under_target_name() {
    let dir = TempDir::new("call-grade-grant");
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    let holly = spawn_script(
        r#"app::invoke("write_page", #{id: 1}).await?"#,
        &dir.path,
        calls.clone(),
        ask_write_table(),
        None,
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    super::prompt(&holly, &sid, "general").await;
    let events = collect_auto_approving(&holly, sub, &sid).await;
    let out = script_output(&events).unwrap_or_default();
    assert!(
        out.contains("invoked:write_page"),
        "the call ran after approval: {out}"
    );
}
