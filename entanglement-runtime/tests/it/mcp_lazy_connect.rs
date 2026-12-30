//! Lazy MCP connect end-to-end through a session's scope (ADR-0226, #941):
//! nothing connects at startup; `list_mcp` lists a scope's server without
//! connecting it; `mcp_tools` connects it and reads its catalog; a direct
//! `mcp(...)` on a server never read connects it at dispatch and is still
//! graded — by the tool's own capability; a `disabled` server is unknown; a
//! failed connect is a distinguishable error. Drives a real engine + executor
//! against a real local streamable-HTTP MCP server — the tool does *not*
//! exist in the registry when the model calls it.
//!
//! The fake server is the `axum` dev-dependency.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::net::TcpListener;

use entanglement_core::{
    stream_from_response, Agent, AgentCatalog, EngineConfig, Holly, InMsg, Llm, LlmRequest,
    LlmResponse, LlmStream, OutEvent, Permission, PermissionProfile, SessionId, ToolCall,
};
use entanglement_runtime::mcp::{McpScope, McpScopes, McpServerConfig};
use entanglement_runtime::policy::{
    GrantStore, InMemoryGrantStore, ModeResolver, PermissionResolver,
};
use entanglement_runtime::tool_advertising::surface::{tool_spec_resolver, SurfaceSources};
use entanglement_runtime::tool_advertising::AdvertisingState;
use entanglement_runtime::tool_runner::{DiscoverySurface, ToolExecutor};
use entanglement_runtime::{Tool, ToolRegistry};

fn test_http_client() -> entanglement_core::HttpClient {
    // Mirrors `mcp_http.rs`: never write real shared endpoint state from tests.
    entanglement_core::HttpClient::with_shared_state(
        entanglement_core::SharedStateLocation::Disabled,
        entanglement_core::RetryConfig::default(),
    )
    .unwrap()
}

/// A minimal streamable-HTTP MCP server advertising one `ping` tool (one
/// required `msg` string) whose call always answers `"pong"`.
async fn ping_mcp(Json(req): Json<Value>) -> Response {
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let id = req.get("id").cloned();
    match method {
        "initialize" => Json(json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "protocolVersion": "2025-03-26", "serverInfo": { "name": "test" } }
        }))
        .into_response(),
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "tools/list" => Json(json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "tools": [
                { "name": "ping", "description": "pong it", "inputSchema": {
                    "type": "object",
                    "properties": { "msg": { "type": "string" } },
                    "required": ["msg"]
                } }
            ] }
        }))
        .into_response(),
        "tools/call" => Json(json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "content": [ { "type": "text", "text": "pong" } ] }
        }))
        .into_response(),
        _ => (StatusCode::BAD_REQUEST, "unknown method").into_response(),
    }
}

async fn spawn_ping_server() -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().route("/mcp", post(ping_mcp));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://127.0.0.1:{port}/mcp")
}

/// An LLM that replays scripted responses in order, then plain text.
struct ScriptedLlm {
    responses: Mutex<Vec<LlmResponse>>,
}
impl ScriptedLlm {
    fn new(mut responses: Vec<LlmResponse>) -> Self {
        responses.reverse();
        Self {
            responses: Mutex::new(responses),
        }
    }
}
#[async_trait]
impl Llm for ScriptedLlm {
    async fn stream(&mut self, _req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let resp = self
            .responses
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| LlmResponse {
                text: "done".into(),
                tool_calls: vec![],
                ..Default::default()
            });
        Ok(stream_from_response(resp))
    }
}

fn tool_call_response(id: &str, name: &str, input: &str) -> LlmResponse {
    LlmResponse {
        text: "".into(),
        tool_calls: vec![ToolCall {
            id: id.into(),
            name: name.into(),
            input: input.into(),
            provider_meta: None,
        }],
        ..Default::default()
    }
}

fn done_response() -> LlmResponse {
    LlmResponse {
        text: "ok".into(),
        tool_calls: vec![],
        ..Default::default()
    }
}

/// A single-mode table named `"build"` (matching `DEFAULT_MODE`) with the
/// given `default` grade and no rules: `Ask` proves the ladder still runs
/// after a lazy connect; `Allow` keeps the other scenarios to one round-trip.
fn mode_table_with_default(default: Permission) -> Arc<entanglement_runtime::mode::ModeTable> {
    let mode = entanglement_runtime::mode::Mode {
        name: "build".to_string(),
        default,
        rules: entanglement_runtime::mode::Rules::default(),
        limits: entanglement_runtime::mode::Limits::default(),
    };
    Arc::new(
        entanglement_runtime::mode::ModeTable::new(vec![mode]).expect("single-mode table is valid"),
    )
}

fn profiles() -> AgentCatalog {
    let mut profiles = AgentCatalog::default();
    profiles.insert(Agent {
        name: "mcptest".into(),
        description: String::new(),
        system_prompt: String::new(),
        model: None,
        provider: None,
        default_mode: None,
        disallowed_tools: Vec::new(),
    });
    profiles
}

/// Also registers a plain `bash` tool so `unknown_tool_message`'s
/// Levenshtein hint has something to (not) match against.
struct EchoBash;
#[async_trait]
impl Tool for EchoBash {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("bash")
    }
    async fn run(&self, input: &str) -> anyhow::Result<String> {
        Ok(format!("ran: {input}"))
    }
}

/// One scope holding `servers` for every session — what a single-user head
/// wires.
fn shared_scope(servers: HashMap<String, McpServerConfig>) -> Arc<McpScopes> {
    McpScopes::new(
        Arc::new(move |_| {
            Some(McpScope {
                key: "local".into(),
                servers: servers.clone(),
                token_store: None,
            })
        }),
        test_http_client(),
        Vec::new(),
    )
}

/// Wire a full engine (the production `tool_spec_resolver`, so core unwraps
/// `mcp` calls) + `ToolExecutor::builder` around `scopes` — the whole point
/// is that nothing is connected when the model starts — then run each
/// prompt on a fresh session and return its events.
async fn run_turns(
    scripted: Vec<LlmResponse>,
    scopes: Arc<McpScopes>,
    mode_table: Arc<entanglement_runtime::mode::ModeTable>,
    prompts: &[&str],
) -> Vec<Vec<OutEvent>> {
    let mut reg = ToolRegistry::new();
    reg.register(EchoBash);
    let shared_tools = reg.shared();
    let advertising = Arc::new(AdvertisingState::new());
    let agents = profiles();
    let cfg = EngineConfig {
        llm_factory: Arc::new(move || Box::new(ScriptedLlm::new(scripted.clone())) as Box<dyn Llm>),
        agents: agents.clone(),
        tool_spec_resolver: Some(tool_spec_resolver(SurfaceSources {
            tools: shared_tools.clone(),
            advertising: advertising.clone(),
            agent_specs: Vec::new(),
            request_mode: Some(entanglement_runtime::request_mode::ServedRequestMode::builtin()),
            script: true,
        })),
        ..EngineConfig::default()
    };
    let holly = Holly::spawn(cfg);
    let perm_modes = crate::mode_support::perm_modes();
    let resolver: Arc<dyn PermissionResolver> = Arc::new(ModeResolver::new(
        perm_modes.clone(),
        mode_table.clone(),
        shared_tools.clone(),
        PermissionProfile::new(Permission::Allow),
        None,
    ));
    let grants: Arc<dyn GrantStore> = Arc::new(InMemoryGrantStore::new());
    let _executor = ToolExecutor::builder(&holly, shared_tools)
        .agents(agents)
        .base(PermissionProfile::new(Permission::Allow))
        .perm_modes(perm_modes)
        .resolver(resolver)
        .grants(grants)
        .mode_table(mode_table)
        .mcp_scopes(scopes)
        .discovery(DiscoverySurface {
            advertising,
            ..Default::default()
        })
        .spawn();
    let sid = SessionId::new("s1");
    holly
        .send(InMsg::Spawn {
            session: sid.clone(),
            parent: None,
            predecessor: None,
            agent: "mcptest".into(),
            prompt: String::new(),
            user: None,
            model: None,
            mode: None,
            workdir: None,
        })
        .await
        .unwrap();
    let mut turns = Vec::new();
    for prompt in prompts {
        let sub = holly.subscribe();
        holly
            .send(InMsg::prompt(sid.clone(), *prompt))
            .await
            .unwrap();
        turns.push(collect(sub, &sid).await);
    }
    turns
}

async fn collect(
    mut sub: tokio::sync::broadcast::Receiver<OutEvent>,
    sid: &SessionId,
) -> Vec<OutEvent> {
    let mut out = Vec::new();
    // A connect-failure path retries through the shared endpoint pool's
    // default backoff (5 attempts, ~200ms doubling — several real seconds)
    // before it gives up, so this stays generous rather than tuned tight.
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(20), sub.recv()).await {
        if ev.session() == Some(sid) {
            let done = matches!(ev, OutEvent::Done { .. });
            out.push(ev);
            if done {
                break;
            }
        }
    }
    out
}

fn mcp_entry(url: &str, disabled: bool) -> McpServerConfig {
    McpServerConfig {
        command: None,
        args: vec![],
        env: HashMap::new(),
        url: Some(url.to_string()),
        headers: HashMap::new(),
        disabled,
        capabilities: HashMap::new(),
        oauth: None,
        description: Some("a test ping server".into()),
    }
}

fn one(name: &str, cfg: McpServerConfig) -> Arc<McpScopes> {
    shared_scope(HashMap::from([(name.to_string(), cfg)]))
}

/// Every `(request_id, output, is_error)` in `events`, in order.
fn outputs(events: &[OutEvent]) -> Vec<(String, String, bool)> {
    events
        .iter()
        .filter_map(|e| match e {
            OutEvent::ToolOutput {
                request_id,
                output,
                is_error,
                ..
            } => Some((request_id.clone(), output.clone(), *is_error)),
            _ => None,
        })
        .collect()
}

/// `list_mcp` lists without connecting, `mcp_tools` connects and delivers the
/// schema + call line, and a second `list_mcp` shows it connected with its
/// tool.
#[tokio::test]
async fn list_never_connects_and_mcp_tools_connects() {
    let url = spawn_ping_server().await;
    let scopes = one("testsrv", mcp_entry(&url, false));
    let scripted = vec![
        tool_call_response("l1", "list_mcp", "{}"),
        tool_call_response("t1", "mcp_tools", r#"{"name":"testsrv"}"#),
        tool_call_response("l2", "list_mcp", "{}"),
        done_response(),
    ];
    let turns = run_turns(
        scripted,
        scopes,
        mode_table_with_default(Permission::Allow),
        &["go"],
    )
    .await;
    let out = outputs(&turns[0]);
    assert_eq!(out.len(), 3, "{out:#?}");
    let (_, first_list, _) = &out[0];
    assert!(
        first_list.contains("testsrv — a test ping server [available]"),
        "{first_list}"
    );
    let (_, tools, is_error) = &out[1];
    assert!(!is_error, "{tools}");
    assert!(tools.contains("- ping: pong it"), "{tools}");
    assert!(tools.contains(r#""required":["msg"]"#), "{tools}");
    assert!(
        tools.contains(
            r#"call as: mcp {"server": "testsrv", "tool": "ping", "args": {"msg":"example"}}"#
        ),
        "{tools}"
    );
    let (_, second_list, _) = &out[2];
    assert!(
        second_list.contains("[connected]\n    tools: ping"),
        "{second_list}"
    );
}

/// A direct `mcp(...)` on a server never read with `mcp_tools` connects at
/// dispatch — and the ladder still runs (`Ask` still prompts): a lazy
/// connect restores registration, it grants nothing.
#[tokio::test]
async fn a_direct_mcp_call_connects_at_dispatch_and_is_still_graded() {
    let url = spawn_ping_server().await;
    let scopes = one("testsrv", mcp_entry(&url, false));
    let scripted = vec![
        tool_call_response(
            "t1",
            "mcp",
            r#"{"server":"testsrv","tool":"ping","args":{"msg":"hi"}}"#,
        ),
        done_response(),
    ];
    let mut reg = ToolRegistry::new();
    reg.register(EchoBash);
    let shared_tools = reg.shared();
    let advertising = Arc::new(AdvertisingState::new());
    let agents = profiles();
    let holly = Holly::spawn(EngineConfig {
        llm_factory: Arc::new(move || Box::new(ScriptedLlm::new(scripted.clone())) as Box<dyn Llm>),
        agents: agents.clone(),
        tool_spec_resolver: Some(tool_spec_resolver(SurfaceSources {
            tools: shared_tools.clone(),
            advertising: advertising.clone(),
            agent_specs: Vec::new(),
            request_mode: Some(entanglement_runtime::request_mode::ServedRequestMode::builtin()),
            script: true,
        })),
        ..EngineConfig::default()
    });
    let mode_table = mode_table_with_default(Permission::Ask);
    let perm_modes = crate::mode_support::perm_modes();
    let resolver: Arc<dyn PermissionResolver> = Arc::new(ModeResolver::new(
        perm_modes.clone(),
        mode_table.clone(),
        shared_tools.clone(),
        PermissionProfile::new(Permission::Allow),
        None,
    ));
    let _executor = ToolExecutor::builder(&holly, shared_tools)
        .agents(agents)
        .base(PermissionProfile::new(Permission::Allow))
        .perm_modes(perm_modes)
        .resolver(resolver)
        .grants(Arc::new(InMemoryGrantStore::new()) as Arc<dyn GrantStore>)
        .mode_table(mode_table)
        .mcp_scopes(scopes)
        .discovery(DiscoverySurface {
            advertising,
            ..Default::default()
        })
        .spawn();
    let sid = SessionId::new("s1");
    holly
        .send(InMsg::Spawn {
            session: sid.clone(),
            parent: None,
            predecessor: None,
            agent: "mcptest".into(),
            prompt: String::new(),
            user: None,
            model: None,
            mode: None,
            workdir: None,
        })
        .await
        .unwrap();
    let mut watch = holly.subscribe();
    let sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let mut asked = false;
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), watch.recv()).await {
        if matches!(&ev, OutEvent::ToolRequest { tool, .. } if tool == "mcp__testsrv__ping") {
            asked = true;
            break;
        }
    }
    assert!(asked, "the lazily connected tool must still go through Ask");
    holly
        .send(InMsg::Approve {
            session: sid.clone(),
            request_id: "t1".into(),
            scope: entanglement_core::ApprovalScope::Once,
            mode: None,
            run_all: false,
        })
        .await
        .unwrap();
    let events = collect(sub, &sid).await;
    let out = outputs(&events);
    assert_eq!(
        out.first().map(|o| o.1.as_str()),
        Some("pong"),
        "{events:?}"
    );
}

/// A scope's MCP tool is graded by its own capability (the server's
/// `capabilities:` hint, else the fail-safe `write`), though it never sits in
/// the shared registry a resolver reads: under a mode that denies by default
/// and allows only `read`, the `read`-annotated tool runs and an unannotated
/// one is refused.
#[tokio::test]
async fn a_scoped_mcp_tool_is_graded_by_its_own_capability() {
    let url = spawn_ping_server().await;
    let mut readable = mcp_entry(&url, false);
    readable.capabilities = HashMap::from([("ping".to_string(), "read".to_string())]);
    let servers = HashMap::from([
        ("readsrv".to_string(), readable),
        ("writesrv".to_string(), mcp_entry(&url, false)),
    ]);
    let mode = entanglement_runtime::mode::Mode {
        name: "build".to_string(),
        default: Permission::Deny,
        rules: entanglement_runtime::mode::Rules::from_lists(&[], &["read".to_string()], &[]),
        limits: entanglement_runtime::mode::Limits::default(),
    };
    let table = Arc::new(entanglement_runtime::mode::ModeTable::new(vec![mode]).unwrap());
    let scripted = vec![
        tool_call_response(
            "r1",
            "mcp",
            r#"{"server":"readsrv","tool":"ping","args":{"msg":"a"}}"#,
        ),
        tool_call_response(
            "w1",
            "mcp",
            r#"{"server":"writesrv","tool":"ping","args":{"msg":"b"}}"#,
        ),
        done_response(),
    ];
    let turns = run_turns(scripted, shared_scope(servers), table, &["go"]).await;
    let out = outputs(&turns[0]);
    assert_eq!(out.len(), 2, "{out:#?}");
    assert_eq!((out[0].1.as_str(), out[0].2), ("pong", false), "{out:#?}");
    assert!(out[1].2, "the write-graded tool must be refused: {out:#?}");
    assert_ne!(out[1].1, "pong", "{out:#?}");
}

/// A `disabled` server is never listed or connected: to the model it is no
/// server at all, for both `mcp_tools` and a direct call.
#[tokio::test]
async fn a_disabled_server_is_unknown() {
    let scopes = one("offsrv", mcp_entry("http://127.0.0.1:1/mcp", true));
    let scripted = vec![
        tool_call_response("t1", "mcp_tools", r#"{"name":"offsrv"}"#),
        tool_call_response("t2", "mcp", r#"{"server":"offsrv","tool":"anything"}"#),
        done_response(),
    ];
    let turns = run_turns(
        scripted,
        scopes,
        mode_table_with_default(Permission::Allow),
        &["go"],
    )
    .await;
    let out = outputs(&turns[0]);
    assert_eq!(out.len(), 2, "{out:#?}");
    for (id, output, is_error) in out {
        assert!(is_error, "{id}: {output}");
        assert!(
            output.contains("no MCP server named `offsrv`"),
            "{id}: {output}"
        );
    }
}

/// A connect failure is a distinguishable tool error, never "unknown tool",
/// and a later call tries again.
#[tokio::test]
async fn a_failed_connect_is_distinguishable() {
    // No listener on this port: the connect fails fast (refused).
    let scopes = one("brokensrv", mcp_entry("http://127.0.0.1:1/mcp", false));
    let scripted = vec![
        tool_call_response("t1", "mcp_tools", r#"{"name":"brokensrv"}"#),
        done_response(),
        tool_call_response("t2", "mcp", r#"{"server":"brokensrv","tool":"y"}"#),
        done_response(),
    ];
    let turns = run_turns(
        scripted,
        scopes,
        mode_table_with_default(Permission::Allow),
        &["go", "go again"],
    )
    .await;
    for turn in &turns {
        let out = outputs(turn);
        assert!(out[0].2, "{out:?}");
        assert!(
            out[0].1.contains("MCP server `brokensrv` connect failed"),
            "{out:?}"
        );
        assert!(!out[0].1.contains("unknown tool"), "{out:?}");
    }
}
