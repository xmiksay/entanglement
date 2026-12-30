//! #1045: one `SessionPolicy` snapshot per session. An MCP server added or
//! removed mid-session by a refresh: the new one is listed and callable on
//! the next call, the removed one is refused cleanly, the earlier results
//! and the advertised surface and system prompt stay exactly as they were,
//! and the change is a persisted `PolicyChanged` — emitted only when the
//! fingerprint moved. The shared harness lives here; the limits, tenant and
//! consistency suites are `session_policy_limits`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use entanglement_core::{
    content_text, stream_from_response, InMsg, Llm, LlmRequest, LlmResponse, LlmStream, Message,
    MessageRole, OutEvent, SessionId, ToolCall,
};
use entanglement_runtime::mcp::{McpScope, McpScopes, McpServerConfig};
use entanglement_runtime::persistence::RecordSink;
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::session_policy::{PolicyContext, SessionPolicy, SessionPolicyResolver};
use entanglement_runtime::session_store::{LogPayload, LogRecord};
use entanglement_runtime::{Engine, ToolRegistry};
use serde_json::{json, Value};
use tokio::net::TcpListener;

/// One scripted call: `(request id, tool, input)`.
pub type Step = (&'static str, &'static str, String);

/// One request as the model saw it.
#[derive(Clone)]
pub struct Seen {
    pub system: String,
    pub tools: Vec<(String, Value)>,
    pub messages: Vec<Message>,
}

/// Each prompt's calls, one per round (read off the request itself, as in
/// `engine_builder_skills`), recording every request per session.
#[derive(Clone)]
pub struct Scripted {
    turns: Arc<Vec<(&'static str, Vec<Step>)>>,
    pub seen: Arc<Mutex<HashMap<String, Vec<Seen>>>>,
}

impl Scripted {
    pub fn new(turns: Vec<(&'static str, Vec<Step>)>) -> Self {
        Self {
            turns: Arc::new(turns),
            seen: Arc::default(),
        }
    }

    fn next(&self, req: &LlmRequest<'_>) -> Option<Step> {
        let is_prompt = |m: &Message| {
            m.role == MessageRole::User
                && self
                    .turns
                    .iter()
                    .any(|(p, _)| content_text(&m.content) == *p)
        };
        let at = req.messages.iter().rposition(is_prompt)?;
        let prompt = content_text(&req.messages[at].content);
        let round = req.messages[at..]
            .iter()
            .filter(|m| m.role == MessageRole::Tool)
            .count();
        let (_, steps) = self.turns.iter().find(|(p, _)| *p == prompt)?;
        steps.get(round).cloned()
    }

    /// `session`'s requests so far.
    pub fn requests(&self, session: &str) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap()
            .get(session)
            .cloned()
            .unwrap_or_default()
    }
}

#[async_trait]
impl Llm for Scripted {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let seen = Seen {
            system: req.system.to_string(),
            tools: req
                .tools
                .iter()
                .map(|t| (t.name.clone(), t.schema.clone()))
                .collect(),
            messages: req.messages.to_vec(),
        };
        let key = req.cache_key.unwrap_or_default().to_string();
        self.seen.lock().unwrap().entry(key).or_default().push(seen);
        let resp = match self.next(&req) {
            Some((id, name, input)) => LlmResponse {
                tool_calls: vec![ToolCall {
                    id: id.into(),
                    name: name.into(),
                    input,
                    provider_meta: None,
                }],
                ..Default::default()
            },
            None => LlmResponse {
                text: "done".into(),
                ..Default::default()
            },
        };
        Ok(stream_from_response(resp))
    }
}

struct AllowAll;

#[async_trait]
impl PermissionResolver for AllowAll {
    async fn resolve(&self, _ctx: &ResolveCtx<'_>, _tool: &str, _input: &str) -> Grade {
        Grade::Allow
    }
}

/// Every log record the persistence tap hands over.
#[derive(Clone, Default)]
pub struct Recorded(pub Arc<Mutex<Vec<LogRecord>>>);

impl RecordSink for Recorded {
    fn append(&self, _root: &SessionId, record: &LogRecord) -> anyhow::Result<()> {
        self.0.lock().unwrap().push(record.clone());
        Ok(())
    }
}

impl Recorded {
    /// The fingerprints of `session`'s persisted `PolicyChanged` records.
    pub fn policy_changes(&self, session: &SessionId) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|r| match &r.payload {
                LogPayload::Out(OutEvent::PolicyChanged {
                    session: s,
                    fingerprint,
                    ..
                }) if s == session => Some(fingerprint.clone()),
                _ => None,
            })
            .collect()
    }
}

/// An engine over `script` whose sessions resolve through `policy`.
pub fn engine(
    script: Scripted,
    policy: SessionPolicyResolver,
    sink: Recorded,
    scopes: Option<Arc<McpScopes>>,
) -> Engine {
    let mut builder = Engine::builder(
        Arc::new(move || Box::new(script.clone()) as Box<dyn Llm>),
        ToolRegistry::new().shared(),
        Arc::new(AllowAll),
        Arc::new(sink),
    )
    .session_policy(policy);
    if let Some(scopes) = scopes {
        builder = builder.mcp_scopes(scopes);
    }
    builder.build().expect("the default config is valid")
}

pub type Outputs = Vec<(String, String, bool)>;

/// One `prompt` on `sid`; its `ToolOutput`s by request id, with `is_error`.
pub async fn turn(engine: &Engine, sid: &SessionId, prompt: &str) -> Outputs {
    let mut events = engine.holly().subscribe();
    engine
        .holly()
        .send(InMsg::prompt(sid.clone(), prompt))
        .await
        .unwrap();
    let mut outputs = Vec::new();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("turn never finished")
            .expect("outbox closed");
        match ev {
            OutEvent::ToolOutput {
                session,
                request_id,
                output,
                is_error,
                ..
            } if &session == sid => outputs.push((request_id, output, is_error)),
            OutEvent::Done { session, .. } if &session == sid => return outputs,
            _ => {}
        }
    }
}

pub fn output<'a>(outs: &'a Outputs, id: &str) -> (&'a str, bool) {
    outs.iter()
        .find(|(rid, ..)| rid == id)
        .map(|(_, out, err)| (out.as_str(), *err))
        .unwrap_or_else(|| panic!("no output for {id}: {outs:?}"))
}

/// The `PolicyChanged` events (session, fingerprint) broadcast within
/// `window`.
pub async fn changes_within(
    events: &mut tokio::sync::broadcast::Receiver<OutEvent>,
    window: Duration,
) -> Vec<(SessionId, String)> {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + window;
    while let Ok(Ok(ev)) = tokio::time::timeout_at(deadline, events.recv()).await {
        if let OutEvent::PolicyChanged {
            session,
            fingerprint,
            ..
        } = ev
        {
            seen.push((session, fingerprint));
        }
    }
    seen
}

/// A streamable-HTTP MCP server with one argument-free `ping` tool.
async fn ping(Json(req): Json<Value>) -> Response {
    let id = req.get("id").cloned();
    let result = match req.get("method").and_then(Value::as_str).unwrap_or("") {
        "initialize" => {
            json!({ "protocolVersion": "2025-03-26", "serverInfo": { "name": "test" } })
        }
        "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
        "tools/list" => json!({ "tools": [{
            "name": "ping", "description": "answers pong",
            "inputSchema": { "type": "object", "properties": {} }
        }] }),
        "tools/call" => json!({ "content": [{ "type": "text", "text": "pong" }] }),
        _ => return (StatusCode::BAD_REQUEST, "unknown method").into_response(),
    };
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

async fn spawn_ping_server() -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().route("/mcp", post(ping));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://127.0.0.1:{port}/mcp")
}

fn test_http_client() -> entanglement_core::HttpClient {
    // Never write real shared endpoint state from tests.
    entanglement_core::HttpClient::with_shared_state(
        entanglement_core::SharedStateLocation::Disabled,
        entanglement_core::RetryConfig::default(),
    )
    .unwrap()
}

fn http_server(url: &str) -> McpServerConfig {
    serde_json::from_value(json!({ "url": url })).expect("a url-only server parses")
}

fn call_ping(id: &'static str, server: &str) -> Step {
    (
        id,
        "mcp",
        json!({"server": server, "tool": "ping", "args": {}}).to_string(),
    )
}

#[tokio::test]
async fn a_refresh_adds_and_removes_an_mcp_server_going_forward_only() {
    let url = spawn_ping_server().await;
    let servers = Arc::new(Mutex::new(vec!["kb"]));
    let policy: SessionPolicyResolver = {
        let servers = servers.clone();
        Arc::new(move |_: &PolicyContext| SessionPolicy {
            mcp: Some(McpScope {
                key: "t".into(),
                servers: servers
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|s| (s.to_string(), http_server(&url)))
                    .collect(),
                token_store: None,
            }),
            ..SessionPolicy::default()
        })
    };
    let script = Scripted::new(vec![
        (
            "one",
            vec![("l1", "list_mcp", "{}".into()), call_ping("p1", "kb")],
        ),
        (
            "two",
            vec![
                ("l2", "list_mcp", "{}".into()),
                call_ping("p2", "gh"),
                call_ping("p3", "kb"),
            ],
        ),
    ]);
    let sink = Recorded::default();
    // A session policy makes the scopes only the connection cache.
    let scopes = McpScopes::new(Arc::new(|_| None), test_http_client(), Vec::new());
    let engine = engine(script.clone(), policy, sink.clone(), Some(scopes));
    let sid = SessionId::new("t:1");

    let one = turn(&engine, &sid, "one").await;
    let (listed, _) = output(&one, "l1");
    assert!(
        listed.contains("\n  kb") && !listed.contains("\n  gh"),
        "{listed}"
    );
    assert_eq!(output(&one, "p1"), ("pong", false));

    *servers.lock().unwrap() = vec!["gh"];
    let mut events = engine.holly().subscribe();
    assert!(engine.policies().refresh(&sid));
    assert!(
        !engine.policies().refresh(&sid),
        "unchanged: no second change"
    );
    let changes = changes_within(&mut events, Duration::from_millis(300)).await;
    let now = engine.policies().snapshot(&sid).fingerprint.clone();
    assert_eq!(changes, vec![(sid.clone(), now.clone())], "one event, ours");

    let two = turn(&engine, &sid, "two").await;
    let (listed, _) = output(&two, "l2");
    assert!(
        listed.contains("\n  gh") && !listed.contains("\n  kb"),
        "{listed}"
    );
    assert_eq!(
        output(&two, "p2"),
        ("pong", false),
        "the added one is callable"
    );
    let (refused, is_error) = output(&two, "p3");
    assert!(
        is_error && refused.contains("no MCP server named `kb`"),
        "the removed one is refused cleanly: {refused}"
    );

    let requests = script.requests("t:1");
    let (first_of_one, last_of_one) = (&requests[0], &requests[2]);
    let first_of_two = &requests[3];
    assert_eq!(
        first_of_two.system, first_of_one.system,
        "same system prompt"
    );
    assert_eq!(
        first_of_two.tools, first_of_one.tools,
        "same advertised surface"
    );
    assert_eq!(
        first_of_two.messages[..last_of_one.messages.len()],
        last_of_one.messages[..],
        "history, the kb call's result included, is never rewritten"
    );
    assert!(crate::eventually(|| sink.policy_changes(&sid) == vec![now.clone()]).await);
    engine.shutdown().await;
}
