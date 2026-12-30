//! #941: a script's `mcp::<server>` namespaces exist once the server is
//! connected. The launch connects the servers a script — or a skill lib it
//! calls — names; one it cannot reach gets the `mcp_tools` hint; a reconnect
//! mid-run is cut at the script's budget, and a later call connects again.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use entanglement_core::{LlmResponse, OutEvent, Permission, ToolCall};
use entanglement_runtime::mcp::{McpScopes, McpServerConfig};
use entanglement_runtime::skills::{lib_rn, SkillMeta, SkillRegistry};
use entanglement_runtime::tool_names::SCRIPT_TOOL;
use serde_json::{json, Value};

use super::unified_harness::{run, Setup};
use super::TempDir;

/// A streamable-HTTP MCP server with one `ping` tool answering `pong`.
#[derive(Default)]
struct Stub {
    inits: AtomicUsize,
    calls: AtomicUsize,
    /// The `initialize` (0-based) that sits far past any script budget.
    slow_init: Option<usize>,
    /// Evicted on the first `tools/call`, so the next call reconnects —
    /// filled by the harness when shared as `Setup::scopes`.
    evict_from: Arc<OnceLock<Arc<McpScopes>>>,
}

async fn handle(State(stub): State<Arc<Stub>>, Json(req): Json<Value>) -> Response {
    let id = req.get("id").cloned();
    match req.get("method").and_then(Value::as_str).unwrap_or("") {
        "initialize" => {
            if Some(stub.inits.fetch_add(1, Ordering::SeqCst)) == stub.slow_init {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            Json(json!({"jsonrpc": "2.0", "id": id, "result": {
                "protocolVersion": "2025-03-26", "serverInfo": {"name": "stub"}}}))
            .into_response()
        }
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "tools/list" => Json(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
            {"name": "ping", "description": "pong", "inputSchema": {"type": "object"}}]}}))
        .into_response(),
        "tools/call" => {
            if stub.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                if let Some(scopes) = stub.evict_from.get() {
                    scopes.evict_scope("local");
                }
            }
            Json(json!({"jsonrpc": "2.0", "id": id, "result": {
                "content": [{"type": "text", "text": "pong"}]}}))
            .into_response()
        }
        _ => (StatusCode::BAD_REQUEST, "unknown").into_response(),
    }
}

/// Serve `stub`, returning its MCP URL.
async fn serve(stub: Arc<Stub>) -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let app = Router::new().route("/mcp", post(handle)).with_state(stub);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    url
}

fn http_server(url: &str) -> McpServerConfig {
    serde_yaml::from_str(&format!("url: {url}")).unwrap()
}

/// An allow-all setup whose one scope holds `srv` at `url`.
fn setup(url: &str) -> Setup {
    let mut setup = Setup::mode(Permission::Allow, &[], 0);
    setup.mcp = HashMap::from([("slow-srv".to_string(), http_server(url))]);
    setup
}

/// Every `script` result's text, in order.
fn script_outputs(events: &[OutEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            OutEvent::ToolOutput { tool, output, .. } if tool == SCRIPT_TOOL => {
                Some(output.clone())
            }
            _ => None,
        })
        .collect()
}

async fn run_bounded(script: &str, name: &str, setup: Setup) -> Vec<OutEvent> {
    let dir = TempDir::new(name);
    tokio::time::timeout(Duration::from_secs(60), run(script, &dir.path, setup))
        .await
        .expect("the session finishes")
}

/// A skill lib wrapping `mcp::slow_srv::ping` works in a fresh process: the
/// launch follows the script's `skill::` call into the lib and connects the
/// server it names.
#[tokio::test]
async fn a_skill_lib_reaches_an_unconnected_server() {
    let url = serve(Arc::default()).await;
    let mut setup = setup(&url);
    let mut skills = SkillRegistry::default();
    skills.insert(SkillMeta {
        name: "net-tools".into(),
        description: "d".into(),
        root_dir: None,
        body: String::new(),
        lib: Some(
            lib_rn::compile(
                "net-tools",
                "pub async fn ping() { mcp::slow_srv::ping(#{}).await }",
            )
            .unwrap(),
        ),
    });
    setup.skills = skills;
    let events = run_bounded("skill::net_tools::ping().await?", "mcp-launch-skill", setup).await;
    let out = script_outputs(&events);
    assert_eq!(out.len(), 1, "{events:?}");
    assert!(out[0].contains("pong"), "{out:?}");
}

/// A server the launch cannot connect leaves no `mcp::` module; the script's
/// error names `mcp_tools` for that server instead of a bare "not found".
#[tokio::test]
async fn an_unreachable_server_gets_the_mcp_tools_hint() {
    let mut setup = setup("http://127.0.0.1:1/mcp");
    // The endpoint pool retries a refused connect; a short budget cuts the
    // launch's connect at half of it, leaving the script time to report.
    setup.timeout = 4;
    let events = run_bounded("mcp::slow_srv::ping()", "mcp-launch-hint", setup).await;
    let out = script_outputs(&events);
    assert_eq!(out.len(), 1, "{events:?}");
    assert!(out[0].contains("script error"), "{out:?}");
    assert!(
        out[0].contains(r#"mcp_tools {"name": "slow-srv"}"#),
        "{out:?}"
    );
}

/// A server dropped mid-run reconnects on the next call; a reconnect slower
/// than the script's remaining budget is cut with a catchable error, and the
/// model's own call afterwards connects it again.
#[tokio::test]
async fn a_reconnect_is_cut_at_the_script_budget_and_a_later_call_reconnects() {
    let stub = Arc::new(Stub {
        slow_init: Some(1),
        ..Stub::default()
    });
    let url = serve(stub.clone()).await;
    let mut setup = setup(&url);
    // Connected before the session, outside the budget: the first call runs
    // at once, evicts the scope (the stub), and the second one reconnects.
    setup.prewarm = true;
    setup.scopes = stub.evict_from.clone();
    setup.timeout = 5;
    setup.follow_up = vec![LlmResponse {
        tool_calls: vec![ToolCall {
            id: "t2".into(),
            // The unwrapped name core hands the runtime for an `mcp`
            // envelope call (this harness wires no surface resolver).
            name: "mcp__slow-srv__ping".into(),
            input: "{}".into(),
            provider_meta: None,
        }],
        ..Default::default()
    }];
    let script = r#"
        let a = mcp::slow_srv::ping(#{}).await?;
        let b = match mcp::slow_srv::ping(#{}).await { Ok(_) => "not cut", Err(e) => `caught: ${e}` };
        `${a}|${b}`
    "#;
    let events = run_bounded(script, "mcp-launch-cut", setup).await;
    let out = script_outputs(&events);
    assert_eq!(out.len(), 1, "{events:?}");
    assert!(out[0].contains("pong|caught: "), "{out:?}");
    assert!(
        out[0].contains("`slow-srv` was still connecting when the script's time budget ran out"),
        "{out:?}"
    );
    let model_out = events
        .iter()
        .find_map(|e| match e {
            OutEvent::ToolOutput {
                request_id,
                output,
                is_error,
                ..
            } if request_id == "t2" => Some((output.clone(), *is_error)),
            _ => None,
        })
        .expect("the model's mcp result");
    assert_eq!(model_out, ("pong".to_string(), false), "{events:?}");
    assert_eq!(
        stub.inits.load(Ordering::SeqCst),
        3,
        "connect, cut, reconnect"
    );
}
