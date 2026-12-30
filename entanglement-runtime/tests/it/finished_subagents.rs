//! What a sub-agent becomes once its parent collected its answer (#1026),
//! end to end through `Engine::builder`: kept live by default, hibernated
//! (and resumed with its context by `agent_send`), or closed (`agent_send`
//! refuses, `poll` still answers); a child with work still running under it
//! is kept.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    content_text, stream_from_response, InMsg, Llm, LlmRequest, LlmResponse, LlmStream, Message,
    MessageRole, OutEvent, SessionId, SessionLoader, ToolCall, UnknownSession,
};
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::session_store::pair_records;
use entanglement_runtime::subagent::FinishedSubagent;
use entanglement_runtime::{Engine, ToolRegistry};
use tokio::sync::broadcast::Receiver;
use tokio::sync::Semaphore;

use crate::resume_child_by_id::{RootSink, Rows};

const WAIT: Duration = Duration::from_secs(10);

/// Every model request, by the session that sent it.
type Requests = Arc<Mutex<Vec<(String, Vec<Message>)>>>;

fn call(name: &str, input: serde_json::Value) -> LlmStream {
    stream_from_response(LlmResponse {
        tool_calls: vec![ToolCall {
            id: format!("{name}-1"),
            name: name.into(),
            input: input.to_string(),
            provider_meta: None,
        }],
        ..Default::default()
    })
}

fn text(t: &str) -> LlmStream {
    stream_from_response(LlmResponse {
        text: t.into(),
        ..Default::default()
    })
}

/// The last real user message — skipping the per-round notices.
fn last_user(messages: &[Message]) -> String {
    messages
        .iter()
        .rev()
        .find(|m| m.role == MessageRole::User && !m.text().starts_with('['))
        .map(|m| m.text())
        .unwrap_or_default()
}

/// Scripted by the last user message. The root (`root-*` ids) spawns,
/// polls and sends; a child answers `ack <prompt>`, except `fan-out` (it
/// launches a background grandchild, then says `launched`) and
/// `slow-grand` (it waits for a `gate` permit first).
struct Tree {
    requests: Requests,
    gate: Arc<Semaphore>,
}

#[async_trait]
impl Llm for Tree {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let who = req.cache_key.unwrap_or_default().to_string();
        let user = last_user(req.messages);
        self.requests
            .lock()
            .unwrap()
            .push((who.clone(), req.messages.to_vec()));
        let answered = req.messages.last().map(|m| m.role) == Some(MessageRole::Tool);
        if who.starts_with("root-") {
            if answered {
                return Ok(text("root done"));
            }
            let mut words = user.split_whitespace();
            return Ok(match (words.next(), words.next()) {
                (Some("spawn"), _) => call("agent", serde_json::json!({"prompt": "k1"})),
                (Some("spawn-bg"), _) => call(
                    "agent",
                    serde_json::json!({"prompt": "k1", "background": true}),
                ),
                (Some("spawn-busy"), _) => call("agent", serde_json::json!({"prompt": "fan-out"})),
                (Some("send"), Some(h)) => call(
                    "agent_send",
                    serde_json::json!({"agent_id": h, "prompt": "k2"}),
                ),
                (Some("poll"), Some(h)) => {
                    call("poll", serde_json::json!({"handle": h, "timeout_secs": 5}))
                }
                _ => text("root idle"),
            });
        }
        if answered {
            return Ok(text("launched"));
        }
        Ok(match user.as_str() {
            "fan-out" => call(
                "agent",
                serde_json::json!({"prompt": "slow-grand", "background": true}),
            ),
            "slow-grand" => {
                self.gate.acquire().await?.forget();
                text("grand done")
            }
            other => text(&format!("ack {other}")),
        })
    }
}

struct AllowAll;

#[async_trait]
impl PermissionResolver for AllowAll {
    async fn resolve(&self, _ctx: &ResolveCtx<'_>, _tool: &str, _input: &str) -> Grade {
        Grade::Allow
    }
}

/// The documented loader over what the sink holds right now: the whole log
/// of the root the id's records went to, paired.
struct LiveLoader(Rows);

#[async_trait]
impl SessionLoader for LiveLoader {
    async fn load(&self, id: &SessionId) -> anyhow::Result<Option<Vec<(Option<InMsg>, OutEvent)>>> {
        let rows = self.0.lock().unwrap().clone();
        let Some((root, _)) = rows.iter().find(|(_, r)| &r.session == id) else {
            return Ok(None);
        };
        let log: Vec<_> = rows
            .iter()
            .filter(|(r, _)| r == root)
            .map(|(_, rec)| rec.clone())
            .collect();
        Ok(Some(pair_records(&log)))
    }
}

struct Harness {
    engine: Engine,
    events: Receiver<OutEvent>,
    requests: Requests,
    gate: Arc<Semaphore>,
    rows: Rows,
}

fn harness(policy: FinishedSubagent) -> Harness {
    let (requests, gate, rows) = (
        Requests::default(),
        Arc::new(Semaphore::new(0)),
        Rows::default(),
    );
    let (r, g) = (requests.clone(), gate.clone());
    let engine = Engine::builder(
        Arc::new(move || {
            Box::new(Tree {
                requests: r.clone(),
                gate: g.clone(),
            }) as Box<dyn Llm>
        }),
        ToolRegistry::new().shared(),
        Arc::new(AllowAll),
        Arc::new(RootSink(rows.clone())),
    )
    .agents(crate::agents())
    .unknown_session(UnknownSession::Resume(Arc::new(LiveLoader(rows.clone()))))
    .finished_subagents(policy)
    .build()
    .expect("engine builds");
    let events = engine.holly().subscribe();
    Harness {
        engine,
        events,
        requests,
        gate,
        rows,
    }
}

impl Harness {
    /// Start `root` explicitly: a lazy prompt would ask the loader, which
    /// has no rows for it yet.
    async fn start(&self, root: &SessionId, text: &str) {
        let spawn = InMsg::Spawn {
            session: root.clone(),
            parent: None,
            predecessor: None,
            agent: "general".into(),
            prompt: text.into(),
            user: None,
            model: None,
            mode: None,
            workdir: None,
        };
        self.engine.holly().send(spawn).await.unwrap();
    }

    async fn prompt(&self, root: &SessionId, text: &str) {
        let holly = self.engine.holly();
        holly.send(InMsg::prompt(root.clone(), text)).await.unwrap();
    }

    /// Wait for the first event `pick` maps to a value.
    async fn until<T>(&mut self, what: &str, mut pick: impl FnMut(&OutEvent) -> Option<T>) -> T {
        let mut seen = Vec::new();
        loop {
            match tokio::time::timeout(WAIT, self.events.recv()).await {
                Ok(Ok(ev)) => {
                    if let Some(v) = pick(&ev) {
                        return v;
                    }
                    seen.push(ev);
                }
                other => panic!("waiting for {what}: {other:?}; saw {seen:#?}"),
            }
        }
    }

    async fn child_of(&mut self, root: &SessionId) -> SessionId {
        self.until("the child's start", |ev| match ev {
            OutEvent::SessionStarted {
                session,
                parent: Some(p),
                ..
            } if p == root => Some(session.clone()),
            _ => None,
        })
        .await
    }

    /// `root`'s `tool` result: `(output, is_error)`.
    async fn output(&mut self, root: &SessionId, tool: &str) -> (String, bool) {
        self.until(tool, |ev| match ev {
            OutEvent::ToolOutput {
                session,
                tool: t,
                output,
                is_error,
                ..
            } if session == root && t == tool => Some((output.clone(), *is_error)),
            _ => None,
        })
        .await
    }

    async fn retired(&mut self, child: &SessionId) -> &'static str {
        self.until("the child's teardown", |ev| match ev {
            OutEvent::SessionHibernated { session, .. } if session == child => Some("hibernated"),
            OutEvent::SessionEnded { session, .. } if session == child => Some("ended"),
            _ => None,
        })
        .await
    }

    /// What `sid` asked the model on the turn prompted `asked`.
    fn context(&self, sid: &SessionId, asked: &str) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        let (_, messages) = requests
            .iter()
            .find(|(who, m)| who == &sid.0 && last_user(m) == asked)
            .unwrap_or_else(|| panic!("{sid} never asked `{asked}`"));
        messages.iter().map(|m| content_text(&m.content)).collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keep_leaves_a_finished_child_live() {
    let mut h = harness(FinishedSubagent::Keep);
    let root = SessionId::new("root-keep");
    h.start(&root, "spawn").await;
    let child = h.child_of(&root).await;
    let (out, _) = h.output(&root, "agent").await;
    assert!(out.contains("ack k1"), "{out}");
    assert!(h.engine.holly().is_live(&child));
    h.engine.shutdown().await;
}

/// A hibernated child is evicted, then resumed with its whole context by
/// the parent's `agent_send` — and hibernated again once it answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hibernated_child_resumes_on_agent_send() {
    let mut h = harness(FinishedSubagent::Hibernate);
    let root = SessionId::new("root-hib");
    h.start(&root, "spawn").await;
    let child = h.child_of(&root).await;
    assert_eq!(h.retired(&child).await, "hibernated");
    let (out, _) = h.output(&root, "agent").await;
    assert!(out.contains("ack k1"), "{out}");
    assert!(!h.engine.holly().is_live(&child));

    h.prompt(&root, &format!("send {child}")).await;
    // Retired again before the answer is replied.
    assert_eq!(h.retired(&child).await, "hibernated");
    let (out, is_error) = h.output(&root, "agent_send").await;
    assert!(!is_error && out.contains("ack k2"), "{out}");
    let context = h.context(&child, "k2");
    assert!(
        context.iter().any(|t| t == "k1") && context.iter().any(|t| t == "ack k1"),
        "the resumed child kept its first turn: {context:?}"
    );
    h.engine.shutdown().await;
}

/// A closed background child's answer stays pollable; `agent_send` to it
/// fails clearly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_child_stays_pollable_and_refuses_agent_send() {
    let mut h = harness(FinishedSubagent::Close);
    let root = SessionId::new("root-close");
    h.start(&root, "spawn-bg").await;
    let child = h.child_of(&root).await;
    assert_eq!(h.retired(&child).await, "ended");

    h.prompt(&root, &format!("poll {child}")).await;
    let (out, _) = h.output(&root, "poll").await;
    assert!(out.contains("ack k1"), "{out}");

    h.prompt(&root, &format!("send {child}")).await;
    let (out, is_error) = h.output(&root, "agent_send").await;
    assert!(is_error && out.contains("closed"), "{out}");
    h.engine.shutdown().await;
}

/// A child whose background sub-agent still runs is kept when its own
/// answer is collected; the grandchild retires once it answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_with_a_running_sub_agent_is_kept() {
    let mut h = harness(FinishedSubagent::Hibernate);
    let root = SessionId::new("root-busy");
    h.start(&root, "spawn-busy").await;
    let child = h.child_of(&root).await;
    let grand = h.child_of(&child).await;
    let (out, _) = h.output(&root, "agent").await;
    assert!(out.contains("launched"), "{out}");
    // Settled before the reply: kept, since its sub-agent still runs.
    assert!(h.engine.holly().is_live(&child));

    h.gate.add_permits(1);
    assert_eq!(h.retired(&grand).await, "hibernated");
    assert!(h.engine.holly().is_live(&child));
    h.engine.shutdown().await;
}

/// A resume the loader cannot serve is the `agent_send` call's tool error,
/// and the child's last answer stays pollable — not replaced by the refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_resume_keeps_the_last_answer_pollable() {
    let mut h = harness(FinishedSubagent::Hibernate);
    let root = SessionId::new("root-lost");
    h.start(&root, "spawn-bg").await;
    let child = h.child_of(&root).await;
    assert_eq!(h.retired(&child).await, "hibernated");
    // The log is gone: the loader finds nothing for the child.
    h.rows.lock().unwrap().clear();

    h.prompt(&root, &format!("send {child}")).await;
    let (out, is_error) = h.output(&root, "agent_send").await;
    assert!(is_error && out.contains("could not resume"), "{out}");

    h.prompt(&root, &format!("poll {child}")).await;
    let (out, _) = h.output(&root, "poll").await;
    assert!(out.contains("ack k1"), "{out}");
    h.engine.shutdown().await;
}
