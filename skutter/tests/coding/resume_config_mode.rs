//! The launch mode on resume (#752, #763): `resume_with_mode` sends the
//! configured `mode:` as a cascading `SetMode` on the root, and with none a
//! resumed session keeps the mode its own log replays (ADR-0275).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, EngineConfig, Holly, InMsg, Llm, LlmRequest, LlmResponse, LlmStream,
    OutEvent, SessionId,
};
use entanglement_runtime::session_store::LogRecord;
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

/// A `general` root in `plan` with one live `general` child.
const LOG: &str = concat!(
    r#"{"ts":1,"session":"root","payload":{"direction":"out","kind":"session_started","session":"root","parent":null,"agent":"general","mode":"plan","model":null,"root":true,"ts":1}}"#,
    "\n",
    r#"{"ts":2,"session":"kid","payload":{"direction":"out","kind":"session_started","session":"kid","parent":"root","agent":"general","mode":"plan","model":null,"root":false,"ts":2}}"#,
    "\n",
);

/// Resumes [`LOG`] the way `skutter run --resume` does under config
/// `mode: build` (no explicit `--mode`), and returns every mode `root` and
/// `kid` announced. A prompt to `kid` is the barrier: its inbox is FIFO, so
/// any cascaded switch was announced before that turn's `Done`.
async fn resume_modes() -> (Vec<String>, Vec<String>) {
    let records = records(LOG);

    let agents = skutter::agents::built_in_registry().expect("built-in agents");
    let holly = Holly::spawn(EngineConfig {
        llm_factory: Arc::new(|| Box::new(DoneLlm) as Box<dyn Llm>),
        agents,
        ..EngineConfig::default()
    });

    let mut sub = holly.subscribe();
    let (root, kid) = (SessionId::new("root"), SessionId::new("kid"));
    resume_with_mode(&holly, &root, &records, Some("build".into()))
        .await
        .expect("resume");
    holly
        .send(InMsg::prompt(kid.clone(), "go"))
        .await
        .expect("prompt");

    let (mut root_modes, mut kid_modes) = (Vec::new(), Vec::new());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ev = tokio::time::timeout_at(deadline, sub.recv())
            .await
            .expect("kid's turn never finished")
            .expect("broadcast closed");
        match ev {
            OutEvent::ModeChanged { session, mode } if session == root => root_modes.push(mode),
            OutEvent::ModeChanged { session, mode } if session == kid => kid_modes.push(mode),
            OutEvent::Done { session, .. } if session == kid => break,
            _ => {}
        }
    }
    (root_modes, kid_modes)
}

/// The configured mode reaches the child through the cascading `SetMode` on
/// the root, over the `plan` both replayed.
#[tokio::test]
async fn the_configured_mode_cascades_over_the_resumed_tree() {
    let (root_modes, kid_modes) = resume_modes().await;
    assert_eq!(root_modes.last().map(String::as_str), Some("build"));
    assert_eq!(kid_modes.last().map(String::as_str), Some("build"));
}

/// #763 (ADR-0218): a `plan` agent's `default_mode: plan` seeds only a fresh
/// session — a resumed one keeps the mode its own log replays, here the
/// `build` the user switched to, and never passes through `plan`.
#[tokio::test]
async fn a_resumed_session_keeps_its_replayed_mode_over_the_agents_default() {
    let log = [
        r#"{"ts":1,"session":"root","payload":{"direction":"out","kind":"session_started","session":"root","parent":null,"agent":"plan","mode":"plan","model":null,"root":true,"ts":1}}"#,
        r#"{"ts":2,"session":"root","payload":{"direction":"out","kind":"mode_changed","session":"root","mode":"plan"}}"#,
        r#"{"ts":3,"session":"root","payload":{"direction":"out","kind":"mode_changed","session":"root","mode":"build"}}"#,
    ]
    .map(|line| format!("{line}\n"))
    .concat();
    let records = records(&log);

    let agents = skutter::agents::built_in_registry().expect("built-in agents");
    assert_eq!(
        agents.get("plan").unwrap().default_mode.as_deref(),
        Some("plan")
    );
    let holly = Holly::spawn(EngineConfig {
        llm_factory: Arc::new(|| Box::new(DoneLlm) as Box<dyn Llm>),
        agents,
        ..EngineConfig::default()
    });

    let mut sub = holly.subscribe();
    let root = SessionId::new("root");
    resume_with_mode(&holly, &root, &records, None)
        .await
        .expect("resume");
    holly
        .send(InMsg::prompt(root.clone(), "go"))
        .await
        .expect("prompt");

    let mut modes = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ev = tokio::time::timeout_at(deadline, sub.recv())
            .await
            .expect("root's turn never finished")
            .expect("broadcast closed");
        match ev {
            OutEvent::ModeChanged { session, mode } if session == root => modes.push(mode),
            OutEvent::Done { session, .. } if session == root => break,
            _ => {}
        }
    }
    assert!(
        !modes.is_empty(),
        "the resumed root never announced its mode"
    );
    assert!(modes.iter().all(|m| m == "build"), "{modes:?}");
}

/// The records of a hand-written log, one JSON record per line.
fn records(log: &str) -> Vec<LogRecord> {
    log.lines()
        .map(|l| LogRecord::decode(l).expect("record"))
        .collect()
}
