//! The embedder's `request_mode` knobs through `Engine::builder` (#999,
//! ADR-0267): `.request_mode(false)` leaves the tool off the advertised
//! surface and refuses a call with a tool error, never a card; a custom
//! `.mode_ladder(..)` decides what widens and what the schema offers.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, InMsg, Llm, LlmRequest, LlmResponse, LlmStream, OutEvent, SessionId,
    ToolCall, ToolSpec,
};
use entanglement_runtime::persistence::RecordSink;
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::session_store::LogRecord;
use entanglement_runtime::tool_names::REQUEST_MODE_TOOL;
use entanglement_runtime::{Engine, EngineBuilder, ToolRegistry};

/// Calls `request_mode` for `target` once, then answers; keeps every
/// round's advertised specs.
struct Requester {
    target: &'static str,
    round: usize,
    seen: Arc<Mutex<Vec<Vec<ToolSpec>>>>,
}

#[async_trait]
impl Llm for Requester {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        self.seen.lock().unwrap().push(req.tools.to_vec());
        self.round += 1;
        let resp = match self.round {
            1 => LlmResponse {
                tool_calls: vec![ToolCall {
                    id: "r1".into(),
                    name: REQUEST_MODE_TOOL.into(),
                    input: serde_json::json!({"mode": self.target, "reason": "need it"})
                        .to_string(),
                    provider_meta: None,
                }],
                ..Default::default()
            },
            _ => LlmResponse {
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

struct NoSink;

impl RecordSink for NoSink {
    fn append(&self, _root: &SessionId, _record: &LogRecord) -> anyhow::Result<()> {
        Ok(())
    }
}

type Seen = Arc<Mutex<Vec<Vec<ToolSpec>>>>;

fn builder(target: &'static str) -> (EngineBuilder, Seen) {
    let seen: Seen = Arc::default();
    let rounds = seen.clone();
    let builder = Engine::builder(
        Arc::new(move || {
            Box::new(Requester {
                target,
                round: 0,
                seen: rounds.clone(),
            }) as Box<dyn Llm>
        }),
        ToolRegistry::new().shared(),
        Arc::new(AllowAll),
        Arc::new(NoSink),
    );
    (builder, seen)
}

/// What one `request_mode` call from `mode` came to.
struct Run {
    /// The first round's `request_mode` spec, if advertised.
    spec: Option<ToolSpec>,
    parked: bool,
    /// The call's `ToolOutput`, if it got one before the card or `Done`.
    output: Option<(String, bool)>,
}

/// Set `mode`, prompt, and collect until the call parks a card or the turn
/// ends.
async fn run(builder: EngineBuilder, seen: Seen, mode: &str) -> Run {
    let engine = builder.build().expect("valid config");
    let sid = SessionId::new("s1");
    let mut events = engine.holly().subscribe();
    engine
        .holly()
        .send(InMsg::SetMode {
            session: sid.clone(),
            mode: mode.into(),
        })
        .await
        .unwrap();
    let mut prompted = false;
    let mut parked = false;
    let mut output = None;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("turn never settled")
            .expect("outbox closed");
        match ev {
            OutEvent::ModeChanged { session, mode: m } if session == sid && m == mode => {
                if !prompted {
                    prompted = true;
                    engine
                        .holly()
                        .send(InMsg::prompt(sid.clone(), "go"))
                        .await
                        .unwrap();
                }
            }
            OutEvent::ToolRequest { tool, .. } if tool == REQUEST_MODE_TOOL => {
                parked = true;
                break;
            }
            OutEvent::ToolOutput {
                tool,
                output: out,
                is_error,
                ..
            } if tool == REQUEST_MODE_TOOL => output = Some((out, is_error)),
            OutEvent::Done { session, .. } if session == sid => break,
            _ => {}
        }
    }
    let spec = seen.lock().unwrap()[0]
        .iter()
        .find(|s| s.name == REQUEST_MODE_TOOL)
        .cloned();
    engine.shutdown().await;
    Run {
        spec,
        parked,
        output,
    }
}

/// Default: advertised with the built-in targets, and a widening parks.
#[tokio::test]
async fn request_mode_is_served_by_default() {
    let (b, seen) = builder("build");
    let got = run(b, seen, "research").await;
    let spec = got.spec.expect("advertised by default");
    assert_eq!(
        spec.schema["properties"]["mode"]["enum"],
        serde_json::json!(["plan", "build"])
    );
    assert!(got.parked, "research -> build parks a card");
}

/// Off: not advertised, and a call is a plain tool error — no card.
#[tokio::test]
async fn request_mode_off_is_unadvertised_and_refused_without_a_card() {
    let (b, seen) = builder("build");
    let got = run(b.request_mode(false), seen, "research").await;
    assert!(got.spec.is_none(), "not advertised when off");
    assert!(!got.parked, "never parks when off");
    let (out, is_error) = got.output.expect("the call gets a result");
    assert!(is_error, "{out}");
    assert!(out.contains("not available"), "{out}");
}

/// A custom ladder ranks `plan` above `build`: `build` -> `plan` narrows on
/// the built-in ladder but widens here, so it parks.
#[tokio::test]
async fn a_custom_ladder_decides_what_widens() {
    let ladder = ["research", "build", "plan", "auto"]
        .map(String::from)
        .to_vec();
    let (b, seen) = builder("plan");
    let got = run(b.mode_ladder(ladder.clone()), seen, "build").await;
    assert!(got.parked, "build -> plan widens on this ladder");
    let spec = got.spec.expect("advertised");
    assert_eq!(
        spec.schema["properties"]["mode"]["enum"],
        serde_json::json!(["build", "plan"]),
        "the schema offers this ladder's targets"
    );

    // And the built-in widening `plan` -> `build` narrows here: refused.
    let (b, seen) = builder("build");
    let got = run(b.mode_ladder(ladder), seen, "plan").await;
    assert!(!got.parked, "plan -> build narrows on this ladder");
    let (out, is_error) = got.output.expect("refused with a result");
    assert!(is_error && out.contains("does not widen"), "{out}");
}
