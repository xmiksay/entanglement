//! #933/#1019: the library's `script` engine binds no file or process
//! function of its own — a script reaches a registered tool only when that
//! tool declares `Tool::script_bindings`, at the binding's module path, and
//! then through the same dispatch seam. Shared harness for `script_runs`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, EngineConfig, Holly, InMsg, Llm, LlmRequest, LlmResponse, LlmStream,
    OutEvent, Permission, PermissionProfile, SessionId, ToolCall,
};
use entanglement_runtime::attendance::Attendance;
use entanglement_runtime::capability::Capability;
use entanglement_runtime::mode::{Limits, Mode, ModeTable, Rules};
use entanglement_runtime::policy::{InMemoryGrantStore, ModeResolver};
use entanglement_runtime::script::ScriptLimits;
use entanglement_runtime::script_ops::ScriptRegistry;
use entanglement_runtime::tool_binding::{ScriptArg, ScriptBinding};
use entanglement_runtime::tool_names::SCRIPT_TOOL;
use entanglement_runtime::tool_runner::{ToolExecutor, ToolExecutorBuilder};
use entanglement_runtime::tools::{ArgKind, PermissionScope};
use entanglement_runtime::{Tool, ToolRegistry};

use crate::mode_support::perm_modes;
use crate::unattended_mode::{collect, done_text, EchoBash};

/// Bound at `docs::fetch(path)`.
pub(crate) struct FetchDoc;

#[async_trait]
impl Tool for FetchDoc {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("fetch")
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Read]
    }
    async fn run(&self, input: &str) -> anyhow::Result<String> {
        Ok(format!("doc for {input}"))
    }
    fn script_bindings(&self) -> &'static [ScriptBinding] {
        &[ScriptBinding {
            path: "docs::fetch",
            params: &[("path", ScriptArg::Str)],
            json: false,
            budget_key: None,
            doc: "docs::fetch(path) -> the doc",
        }]
    }
}

/// The compat shape (#1019): bound at `fs::write(path, contents)`, records
/// every write it performs.
#[derive(Default, Clone)]
pub(crate) struct WriteFile(pub Arc<Mutex<Vec<String>>>);

#[async_trait]
impl Tool for WriteFile {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("write")
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Write]
    }
    fn permission_scope(&self) -> PermissionScope {
        PermissionScope::arg(ArgKind::Path)
    }
    fn permission_arg(&self, input: &str) -> Option<String> {
        entanglement_runtime::path_grading::str_arg(input, "path")
    }
    async fn run(&self, input: &str) -> anyhow::Result<String> {
        self.0.lock().unwrap().push(input.to_string());
        Ok("wrote".into())
    }
    fn script_bindings(&self) -> &'static [ScriptBinding] {
        &[ScriptBinding {
            path: "fs::write",
            params: &[("path", ScriptArg::Str), ("contents", ScriptArg::Str)],
            json: false,
            budget_key: None,
            doc: "fs::write(path, contents).await -> Ok(())",
        }]
    }
}

/// One `script` call.
pub(crate) fn script_call(id: &str, input: serde_json::Value) -> LlmResponse {
    LlmResponse {
        tool_calls: vec![ToolCall {
            id: id.into(),
            name: SCRIPT_TOOL.into(),
            input: input.to_string(),
            provider_meta: None,
        }],
        ..Default::default()
    }
}

/// One mode, `build`: `default` for everything but `allow`.
pub(crate) fn table(default: Permission, allow: &[&str]) -> Arc<ModeTable> {
    let allow: Vec<String> = allow.iter().map(|s| s.to_string()).collect();
    let mode = Mode {
        name: "build".to_string(),
        default,
        rules: Rules::from_lists(&[], &allow, &[]),
        limits: Limits::default(),
    };
    Arc::new(ModeTable::new(vec![mode]).expect("single-mode table is valid"))
}

struct Scripted(Mutex<Vec<LlmResponse>>);

#[async_trait]
impl Llm for Scripted {
    async fn stream(&mut self, _req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let next = self.0.lock().unwrap().pop().unwrap_or_else(done_text);
        Ok(stream_from_response(next))
    }
}

/// The real executor over `reg` and `table`, with `limits`, replaying
/// `calls`.
pub(crate) fn spawn(
    reg: ToolRegistry,
    table: Arc<ModeTable>,
    calls: Vec<LlmResponse>,
    limits: ScriptLimits,
    attendance: Attendance,
) -> Holly {
    spawn_with_scripts(reg, table, calls, limits, attendance, ScriptRegistry::new())
}

/// [`spawn`] whose background scripts register in `scripts`.
pub(crate) fn spawn_with_scripts(
    reg: ToolRegistry,
    table: Arc<ModeTable>,
    calls: Vec<LlmResponse>,
    limits: ScriptLimits,
    attendance: Attendance,
    scripts: ScriptRegistry,
) -> Holly {
    build(reg, table, calls, limits, attendance, scripts, |b| b)
}

/// [`spawn`] with the `http` tool (and module) over a default gate.
pub(crate) fn spawn_with_http(
    reg: ToolRegistry,
    table: Arc<ModeTable>,
    calls: Vec<LlmResponse>,
) -> Holly {
    let gate = Arc::new(entanglement_runtime::http_gate::HttpGate::default());
    let (limits, attendance) = (ScriptLimits::default(), Attendance::new());
    build(
        reg,
        table,
        calls,
        limits,
        attendance,
        ScriptRegistry::new(),
        |b| b.http_gate(gate),
    )
}

/// [`spawn_with_scripts`] with `configure` applied last to the executor
/// builder — e.g. `|b| b.script(false)`.
pub(crate) fn build(
    reg: ToolRegistry,
    table: Arc<ModeTable>,
    calls: Vec<LlmResponse>,
    limits: ScriptLimits,
    attendance: Attendance,
    scripts: ScriptRegistry,
    configure: impl FnOnce(ToolExecutorBuilder) -> ToolExecutorBuilder,
) -> Holly {
    let profiles = crate::agents();
    let calls = Arc::new(calls);
    let cfg = EngineConfig {
        llm_factory: Arc::new(move || {
            let mut calls = (*calls).clone();
            calls.reverse();
            Box::new(Scripted(Mutex::new(calls))) as Box<dyn Llm>
        }),
        agents: profiles.clone(),
        ..EngineConfig::default()
    };
    let holly = Holly::spawn(cfg);
    let tools = reg.shared();
    let modes = perm_modes();
    let resolver = Arc::new(ModeResolver::new(
        modes.clone(),
        table.clone(),
        tools.clone(),
        PermissionProfile::new(Permission::Allow),
        None,
    ));
    let builder = ToolExecutor::builder(&holly, tools)
        .agents(profiles)
        .base(PermissionProfile::new(Permission::Allow))
        .active(Arc::new(Mutex::new(HashMap::new())))
        .perm_modes(modes)
        .resolver(resolver)
        .grants(Arc::new(InMemoryGrantStore::new()))
        .mode_table(table)
        .attendance(attendance)
        .script_limits(limits)
        .scripts(scripts);
    let _executor = configure(builder).spawn();
    holly
}

/// The output of the `script` call `r1`.
pub(crate) fn output(events: &[OutEvent]) -> Option<String> {
    events.iter().find_map(|e| match e {
        OutEvent::ToolOutput {
            request_id, output, ..
        } if request_id == "r1" => Some(output.clone()),
        _ => None,
    })
}

/// Run `input` as one allowed `script` call against a library-only
/// executor — a registered `bash` with no binding, and `fetch` — and return
/// the call's output.
pub(crate) async fn run_allowed(input: serde_json::Value, limits: ScriptLimits) -> String {
    let mut reg = ToolRegistry::new();
    reg.register(EchoBash);
    reg.register(FetchDoc);
    let holly = spawn(
        reg,
        table(Permission::Allow, &[]),
        vec![script_call("r1", input.clone()), done_text()],
        limits,
        Attendance::new(),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let events = collect(sub, &sid).await;
    output(&events).unwrap_or_else(|| panic!("no script output for {input}: {events:?}"))
}

async fn run_script(script: &str) -> String {
    run_allowed(
        serde_json::json!({ "script": script }),
        ScriptLimits::default(),
    )
    .await
}

/// #1019: the flat global functions are gone and nothing binds an ambient
/// `fs`/`process` module — each is a compile error naming the missing item.
#[tokio::test]
async fn a_library_only_script_cannot_touch_files_or_spawn_processes() {
    for script in [
        r#"read("Cargo.toml")"#,
        r#"write("x.txt", "y")"#,
        r#"bash("echo hi")"#,
        r#"http("GET", "https://a.io")"#,
        r#"fs::read_to_string("Cargo.toml").await"#,
        r#"process::Command::new("ls")"#,
    ] {
        let out = run_script(script).await;
        assert!(out.contains("Missing item"), "{script}: {out}");
        assert!(!out.contains("ran: "), "{script} reached bash: {out}");
    }
}

#[tokio::test]
async fn a_tool_binding_is_callable_at_its_module_path() {
    let out = run_script(r#"docs::fetch("a.md").await?"#).await;
    assert!(out.contains("doc for") && out.contains("a.md"), "{out}");
    assert!(out.starts_with("=> "), "{out}");
}

/// An unknown name gets the binding reference, which lists the binding.
#[tokio::test]
async fn an_unknown_name_gets_the_binding_reference() {
    let out = run_script(r#"docs::fetch_all("a.md").await?"#).await;
    assert!(out.contains("Available script functions"), "{out}");
    assert!(out.contains("docs::fetch(path)"), "{out}");
}

/// #1019: the old tool name is no route of the executor — a `rhai` call is
/// an unknown tool, never a script run.
#[tokio::test]
async fn the_old_tool_name_is_not_a_script() {
    let holly = spawn(
        ToolRegistry::new(),
        table(Permission::Allow, &[]),
        vec![
            LlmResponse {
                tool_calls: vec![ToolCall {
                    id: "r1".into(),
                    name: "rhai".into(),
                    input: r#"{"script":"40 + 2"}"#.into(),
                    provider_meta: None,
                }],
                ..Default::default()
            },
            done_text(),
        ],
        ScriptLimits::default(),
        Attendance::new(),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let events = collect(sub, &sid).await;
    let out = output(&events).unwrap_or_default();
    assert!(!out.contains("42"), "{out}");
}
