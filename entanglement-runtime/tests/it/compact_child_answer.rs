//! A sub-agent whose turn overflows and forks (ADR-0205) while a `compact`
//! `Oneshot` waits stashed behind it (#1047): the source answers that request
//! with an `Error` + `Done` after its `Compacted` (ADR-0274 §4). The parent's
//! wait must read those as the queued request's answer, not the end of the
//! child's turn, and resolve with the successor's full answer.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, ContentPart, EngineConfig, Holly, InMsg, Llm, LlmRequest, LlmResponse,
    LlmStream, OutEvent, SessionId, ToolCall,
};
use entanglement_runtime::subagent::collect_child_answer;

const FULL: &str = "FULL ANSWER";

/// Call 1 is the parent's turn; call 2 the child's, which says a little and
/// parks on tool call `t1`; every later call (the overflow summary, if one
/// runs, and the successor's round) answers [`FULL`].
struct ScriptedLlm(Arc<AtomicUsize>);

#[async_trait]
impl Llm for ScriptedLlm {
    async fn stream(&mut self, _req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        let (text, tool_calls) = match n {
            2 => (
                "partial ",
                vec![ToolCall {
                    id: "t1".into(),
                    name: "probe".into(),
                    input: "{}".into(),
                    provider_meta: None,
                }],
            ),
            n if n > 2 => (FULL, vec![]),
            _ => ("hi", vec![]),
        };
        Ok(stream_from_response(LlmResponse {
            text: text.into(),
            tool_calls,
            ..Default::default()
        }))
    }
}

#[tokio::test]
async fn a_parent_gets_the_successors_answer_past_a_stashed_compact() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let holly = Holly::spawn(EngineConfig {
        agents: crate::agents(),
        llm_factory: Arc::new(move || Box::new(ScriptedLlm(c.clone())) as Box<dyn Llm>),
        context_window: Some(4_000),
        ..EngineConfig::default()
    });
    let parent = SessionId::new("parent");
    let child = SessionId::new("child");

    let mut sub = holly.subscribe();
    holly
        .send(InMsg::prompt(parent.clone(), "hello"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !matches!(sub.recv().await, Ok(OutEvent::Done { session, .. }) if session == parent) {
        }
    })
    .await
    .expect("the parent's turn ended");

    let mut parent_events = holly.subscribe();
    let mut child_events = holly.subscribe();
    let waiter = {
        let (holly, parent, child) = (holly.clone(), parent.clone(), child.clone());
        tokio::spawn(async move {
            collect_child_answer(&holly, &parent, &mut child_events, &child).await
        })
    };
    holly
        .send(InMsg::Spawn {
            session: child.clone(),
            parent: Some(parent.clone()),
            predecessor: None,
            agent: "general".into(),
            prompt: "work".into(),
            user: None,
            model: None,
            mode: None,
            workdir: None,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !matches!(sub.recv().await, Ok(OutEvent::ToolExec { session, .. }) if session == child)
        {}
    })
    .await
    .expect("the child parked on its tool call");

    // Stashed behind the live turn, which the oversized result then overflows.
    holly
        .send(InMsg::Oneshot {
            session: child.clone(),
            op: "compact".into(),
            args: serde_json::json!({}),
        })
        .await
        .unwrap();
    holly
        .send(InMsg::ToolResult {
            session: child.clone(),
            request_id: "t1".into(),
            content: vec![ContentPart::text("x".repeat(14_000))],
            is_error: false,
            duration_ms: None,
            exit_code: None,
        })
        .await
        .unwrap();

    let answer = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("the wait resolved")
        .expect("the waiter ran");
    assert!(answer.ends_with(FULL), "the successor's answer: {answer}");

    // The leftover answer really was on the source, and the parent was never
    // told its child "ended its turn in error".
    let (mut leftover, mut compacted) = (false, false);
    while let Ok(ev) = parent_events.try_recv() {
        match ev {
            OutEvent::Compacted { session, .. } if session == child => compacted = true,
            OutEvent::Error {
                session, message, ..
            } if session == child => {
                leftover |= message.contains("compacted into");
            }
            OutEvent::Error {
                session, message, ..
            } if session == parent => {
                panic!("a false error note to the parent: {message}")
            }
            _ => {}
        }
    }
    assert!(compacted, "the child's turn overflowed and forked");
    assert!(leftover, "the stashed compact was answered on the source");
}
