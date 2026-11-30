//! `Engine::builder` (#935): four inputs and `.build()` give a working
//! engine — a model round sees the registered tool on its surface, the
//! executor runs the call, the sink receives the log, and `shutdown` drains
//! it.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, AgentCatalog, ConfigError, InMsg, Llm, LlmRequest, LlmResponse,
    LlmStream, OutEvent, SessionId, ToolCall,
};
use entanglement_runtime::persistence::RecordSink;
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::session_store::{LogPayload, LogRecord};
use entanglement_runtime::{Engine, Tool, ToolRegistry};

/// Calls `clock` once, then answers; records each round's advertised names.
struct ClockCaller {
    round: usize,
    seen: Arc<Mutex<Vec<Vec<String>>>>,
}

#[async_trait]
impl Llm for ClockCaller {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let names = req.tools.iter().map(|t| t.name.clone()).collect();
        self.seen.lock().unwrap().push(names);
        self.round += 1;
        let resp = match self.round {
            1 => LlmResponse {
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "clock".into(),
                    input: "{}".into(),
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

struct Clock;

#[async_trait]
impl Tool for Clock {
    fn name(&self) -> Cow<'static, str> {
        "clock".into()
    }
    fn advertised(&self) -> bool {
        true
    }
    async fn run(&self, _input: &str) -> anyhow::Result<String> {
        Ok("12:00".into())
    }
}

struct AllowAll;

#[async_trait]
impl PermissionResolver for AllowAll {
    async fn resolve(&self, _ctx: &ResolveCtx<'_>, _tool: &str, _input: &str) -> Grade {
        Grade::Allow
    }
}

#[derive(Default)]
struct MemorySink(Mutex<Vec<LogRecord>>);

impl RecordSink for MemorySink {
    fn append(&self, _root: &SessionId, record: &LogRecord) -> anyhow::Result<()> {
        self.0.lock().unwrap().push(record.clone());
        Ok(())
    }
}

fn clock_tools() -> entanglement_runtime::SharedRegistry {
    let mut tools = ToolRegistry::new();
    tools.register(Clock);
    tools.shared()
}

#[tokio::test]
async fn four_inputs_build_a_working_engine() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let rounds = seen.clone();
    let sink = Arc::new(MemorySink::default());

    let engine = Engine::builder(
        Arc::new(move || {
            Box::new(ClockCaller {
                round: 0,
                seen: rounds.clone(),
            }) as Box<dyn Llm>
        }),
        clock_tools(),
        Arc::new(AllowAll),
        sink.clone(),
    )
    .build()
    .expect("the default config is valid");

    let sid = SessionId::new("s1");
    let mut events = engine.holly().subscribe();
    engine
        .holly()
        .send(InMsg::prompt(sid.clone(), "what time is it"))
        .await
        .unwrap();
    let mut output = None;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("turn never finished")
            .expect("outbox closed");
        match ev {
            OutEvent::ToolOutput {
                output: out,
                is_error,
                ..
            } => output = Some((out, is_error)),
            OutEvent::Done { session, .. } if session == sid => break,
            _ => {}
        }
    }
    assert_eq!(output, Some(("12:00".to_string(), false)));

    let rounds = seen.lock().unwrap().clone();
    assert_eq!(rounds.len(), 2, "one tool round, one answer round");
    assert!(rounds[0].contains(&"clock".to_string()), "{rounds:?}");
    assert!(rounds[0].contains(&"agent".to_string()), "{rounds:?}");
    assert_eq!(
        rounds[0], rounds[1],
        "the surface is snapshotted per session"
    );
    assert_eq!(
        engine.advertising().advertised_names(&sid).as_deref(),
        Some(&rounds[0][..]),
        "the handle shares the resolver's snapshot"
    );

    engine.shutdown().await;
    let logged = sink.0.lock().unwrap();
    assert!(
        logged.iter().any(|r| matches!(
            &r.payload,
            LogPayload::Out(OutEvent::Done { session, .. }) if session == &sid
        )),
        "shutdown drains the tap into the sink"
    );
}

#[tokio::test]
async fn a_catalog_without_general_is_refused() {
    let built = Engine::builder(
        Arc::new(|| Box::new(entanglement_core::EchoLlm) as Box<dyn Llm>),
        clock_tools(),
        Arc::new(AllowAll),
        Arc::new(MemorySink::default()),
    )
    .agents(AgentCatalog::default())
    .build();
    assert!(matches!(built, Err(ConfigError::MissingDefaultAgent)));
}

/// `.active(map)` hands the executor the caller's session→agent map, so a
/// resolver that grades by agent reads what the executor folds in.
#[tokio::test]
async fn the_active_map_is_the_callers() {
    let active = Arc::new(Mutex::new(HashMap::new()));
    let engine = Engine::builder(
        Arc::new(|| Box::new(entanglement_core::EchoLlm) as Box<dyn Llm>),
        clock_tools(),
        Arc::new(AllowAll),
        Arc::new(MemorySink::default()),
    )
    .active(active.clone())
    .build()
    .expect("the default config is valid");

    let sid = SessionId::new("s1");
    let mut events = engine.holly().subscribe();
    engine
        .holly()
        .send(InMsg::prompt(sid.clone(), "hi"))
        .await
        .unwrap();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("turn never finished")
            .expect("outbox closed");
        if matches!(ev, OutEvent::Done { session, .. } if session == sid) {
            break;
        }
    }
    let agent = active.lock().unwrap().get(&sid).map(|a| a.name.clone());
    assert_eq!(agent.as_deref(), Some("general"));
    engine.shutdown().await;
}
