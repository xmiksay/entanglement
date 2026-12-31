//! A re-offered parked call is graded under the mode its session's log
//! replays (ADR-0275). A resumed session announces its replayed mode and
//! re-offers pending calls before it reads its inbox, so the child's
//! `research` start — not the wider default — grades the call, before any
//! `SetMode` from `resume_with_mode` could run.

use std::borrow::Cow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, EngineConfig, Holly, Llm, LlmRequest, LlmResponse, LlmStream, OutEvent,
    Permission, PermissionProfile, SessionId,
};
use entanglement_runtime::capability::Capability;
use entanglement_runtime::session_store::LogRecord;
use entanglement_runtime::tool_runner::ToolExecutor;
use entanglement_runtime::{Tool, ToolRegistry};
use skutter::session_store::resume_with_mode;

struct DoneLlm;
#[async_trait]
impl Llm for DoneLlm {
    async fn stream(&mut self, _req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        Ok(stream_from_response(LlmResponse {
            text: "done".into(),
            tool_calls: vec![],
            ..Default::default()
        }))
    }
}

/// A `Write`-capability `edit` that counts its runs.
struct CountingEdit(Arc<AtomicUsize>);
#[async_trait]
impl Tool for CountingEdit {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("edit")
    }
    async fn run(&self, input: &str) -> anyhow::Result<String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(format!("ran: {input}"))
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Write]
    }
}

/// A `build` root whose live `research` child crashed with an `edit` call
/// parked: offered (`tool_exec`) but never answered.
const LOG: &str = concat!(
    r#"{"ts":1,"session":"root","payload":{"direction":"out","kind":"session_started","session":"root","parent":null,"agent":"general","mode":"build","model":null,"root":true,"ts":1}}"#,
    "\n",
    r#"{"ts":2,"session":"kid","payload":{"direction":"out","kind":"session_started","session":"kid","parent":"root","agent":"general","mode":"research","model":null,"root":false,"ts":2}}"#,
    "\n",
    r#"{"ts":2,"session":"kid","payload":{"direction":"in","kind":"prompt","session":"kid","content":[{"type":"text","text":"Fix x."}]}}"#,
    "\n",
    r#"{"ts":3,"session":"kid","payload":{"direction":"out","kind":"tool_call","session":"kid","seq":1,"request_id":"c-1","tool":"edit","input":"{\"path\":\"x\"}"}}"#,
    "\n",
    r#"{"ts":3,"session":"kid","payload":{"direction":"out","kind":"tool_exec","session":"kid","seq":2,"request_id":"c-1","tool":"edit","input":"{\"path\":\"x\"}","agent":"general"}}"#,
    "\n",
);

#[tokio::test]
async fn a_parked_call_is_graded_under_the_replayed_narrower_mode() {
    let records: Vec<LogRecord> = LOG
        .lines()
        .map(|l| LogRecord::decode(l).expect("record"))
        .collect();

    let agents = skutter::agents::built_in_registry().expect("built-in agents");
    let holly = Holly::spawn(EngineConfig {
        llm_factory: Arc::new(|| Box::new(DoneLlm) as Box<dyn Llm>),
        agents: agents.clone(),
        ..EngineConfig::default()
    });
    let runs = Arc::new(AtomicUsize::new(0));
    let mut reg = ToolRegistry::new();
    reg.register(CountingEdit(runs.clone()));
    let _executor = ToolExecutor::builder(&holly, reg.shared())
        .agents(agents)
        .base(PermissionProfile::new(Permission::Allow))
        .spawn();

    let mut sub = holly.subscribe();
    resume_with_mode(&holly, &SessionId::new("root"), &records, None)
        .await
        .expect("resume");
    let kid = SessionId::new("kid");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let (output, is_error) = loop {
        let ev = tokio::time::timeout_at(deadline, sub.recv())
            .await
            .expect("the re-offered call was never answered")
            .expect("broadcast closed");
        if let OutEvent::ToolOutput {
            session,
            request_id,
            output,
            is_error,
            ..
        } = ev
        {
            if session == kid && request_id == "c-1" {
                break (output, is_error);
            }
        }
    };
    assert!(is_error, "{output}");
    assert!(output.contains("research"), "{output}");
    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "a write must never run under `research`"
    );
}
