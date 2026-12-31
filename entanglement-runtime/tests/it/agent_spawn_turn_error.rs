//! A sub-agent whose first turn fails after it started (#1120): its `Error`
//! is the child's own, not a refused `Spawn` — the launch waits on the child
//! (the parent gets the "still waiting" notice) instead of answering "spawn
//! failed" and releasing a slot whose child still runs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, EngineConfig, Holly, InMsg, Llm, LlmRequest, LlmResponse, LlmStream,
    MessageRole, OutEvent, SessionId, ToolCall,
};
use entanglement_runtime::mode::{Limits, Mode, ModeTable, Rules};

use super::agent_model::spawn_executor_with;

/// The parent spawns a blocking child; the child's first turn fails, its
/// next answers.
struct ScriptLlm {
    failed: Arc<AtomicBool>,
}

#[async_trait]
impl Llm for ScriptLlm {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let last = req
            .messages
            .iter()
            .rfind(|m| m.role == MessageRole::User)
            .map(|m| m.text())
            .unwrap_or_default();
        let answered = req.messages.iter().any(|m| m.role == MessageRole::Tool);
        let reply = |t: &str| {
            Ok(stream_from_response(LlmResponse {
                text: t.into(),
                ..Default::default()
            }))
        };
        match last.as_str() {
            "child-task" if !self.failed.swap(true, Ordering::SeqCst) => {
                anyhow::bail!("child turn failed")
            }
            "child-task" | "continue" => reply("child-answer"),
            _ if answered => reply("parent done"),
            _ => Ok(stream_from_response(LlmResponse {
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "agent".into(),
                    input: r#"{"agent":"general","prompt":"child-task"}"#.into(),
                    provider_meta: None,
                }],
                ..Default::default()
            })),
        }
    }
}

fn engine() -> Holly {
    let failed = Arc::new(AtomicBool::new(false));
    let cfg = EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(ScriptLlm {
                failed: failed.clone(),
            }) as Box<dyn Llm>
        }),
        agents: crate::agents(),
        ..EngineConfig::default()
    };
    let agents = cfg.agents.clone();
    let holly = Holly::spawn(cfg);
    let mode = Mode {
        name: "build".into(),
        default: entanglement_core::Permission::Allow,
        rules: Rules::default(),
        limits: Limits::default(),
    };
    let modes = Arc::new(ModeTable::new(vec![mode]).expect("single-mode table"));
    drop(spawn_executor_with(&holly, agents, modes));
    holly
}

#[tokio::test]
async fn a_childs_turn_error_after_its_start_is_not_a_refusal() {
    let holly = engine();
    let mut sub = holly.subscribe();
    let parent = SessionId::new("parent");
    holly
        .send(InMsg::Spawn {
            session: parent.clone(),
            parent: None,
            predecessor: None,
            agent: "general".into(),
            prompt: "go".into(),
            user: None,
            model: None,
            mode: None,
            workdir: None,
        })
        .await
        .unwrap();

    let mut child = None;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(10), sub.recv())
            .await
            .expect("the parent's turn stalled")
            .expect("event stream");
        match ev {
            OutEvent::SessionStarted {
                session,
                parent: Some(p),
                ..
            } if p == parent => child = Some(session),
            // The child's own failure parks the parent with a notice …
            OutEvent::Error {
                session, message, ..
            } if session == parent => {
                assert!(message.starts_with("still waiting: "), "{message}");
                let child = child.clone().expect("the child started");
                holly.send(InMsg::prompt(child, "continue")).await.unwrap();
            }
            // … and steering the child answers the call.
            OutEvent::ToolOutput {
                session,
                tool,
                output,
                is_error,
                ..
            } if session == parent && tool == "agent" => {
                assert!(!is_error, "{output}");
                assert!(!output.contains("spawn failed"), "{output}");
                assert!(output.contains("child-answer"), "{output}");
                return;
            }
            _ => {}
        }
    }
}
