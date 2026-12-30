//! The edges of the host's typed compaction (#1047, ADR-0274): a compaction
//! request the source can no longer run once it forked is answered, never
//! silently dropped; a blank prompt is refused; and a pin follows its session
//! — into a user fork and an overflow successor, but not into a sub-agent.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, ContentPart, EngineConfig, Holly, InMsg, Llm, LlmRequest, LlmResponse,
    LlmStream, OutEvent, SessionId,
};
use tokio::sync::broadcast::Receiver;
use tokio::sync::Semaphore;

use crate::common::collect_until_done;
use crate::compact_with_prompt::{
    compact, compact_onto_new, engine_with, one_turn, successor_of, systems, Seen, NEW, OLD,
};

/// Every event of `sid` until its `SessionEnded`.
async fn until_ended(sub: &mut Receiver<OutEvent>, sid: &SessionId) -> Vec<OutEvent> {
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ev) = sub.recv().await {
                if ev.session() == Some(sid) {
                    let ended = matches!(ev, OutEvent::SessionEnded { .. });
                    out.push(ev);
                    if ended {
                        return;
                    }
                }
            }
        }
    })
    .await
    .expect("the source ended");
    out
}

/// The `Error` messages of `events`, each checked to be followed by a `Done`.
fn answered_errors(events: &[OutEvent]) -> Vec<String> {
    let mut errors = Vec::new();
    for (i, ev) in events.iter().enumerate() {
        if let OutEvent::Error { message, .. } = ev {
            assert!(
                matches!(events.get(i + 1), Some(OutEvent::Done { .. })),
                "a Done follows every Error: {events:?}"
            );
            errors.push(message.clone());
        }
    }
    errors
}

/// The prompt `sid` announced it is pinned to, if any.
fn pinned(events: &[OutEvent]) -> Option<&str> {
    events.iter().find_map(|ev| match ev {
        OutEvent::SystemPromptChanged { system_prompt, .. } => Some(system_prompt.as_str()),
        _ => None,
    })
}

/// Answers text; its third call (after two sessions' first turns, the first
/// compaction's summary) waits for a permit, so a test can queue frames
/// while the compaction is in flight.
struct GatedLlm {
    calls: Arc<AtomicUsize>,
    gate: Arc<Semaphore>,
}

#[async_trait]
impl Llm for GatedLlm {
    async fn stream(&mut self, _req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        if self.calls.fetch_add(1, Ordering::SeqCst) + 1 == 3 {
            self.gate.acquire().await?.forget();
        }
        Ok(stream_from_response(LlmResponse {
            text: "the gist".into(),
            ..Default::default()
        }))
    }
}

/// A → B → C: B, C and a plain `Oneshot` compaction are queued in the inbox
/// while A's summary is in flight. A forks the source, so each of the rest
/// gets an `Error` naming the successor plus a `Done` — and the successor
/// runs on A, the one that ran.
#[tokio::test]
async fn compactions_queued_behind_a_fork_are_answered_with_the_successor() {
    let calls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Semaphore::new(0));
    let (c, g) = (calls.clone(), gate.clone());
    let holly = Holly::spawn(EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(GatedLlm {
                calls: c.clone(),
                gate: g.clone(),
            }) as Box<dyn Llm>
        }),
        ..EngineConfig::default()
    });
    let s1 = SessionId::new("s1");
    let marker = SessionId::new("marker");
    one_turn(&holly, &s1, "hello").await;
    one_turn(&holly, &marker, "hello").await;

    let mut sub = holly.subscribe();
    let mut succ_sub = holly.subscribe();
    let mut marker_sub = holly.subscribe();
    holly.send(compact(&s1, "A")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while calls.load(Ordering::SeqCst) < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("A's summary started");
    for prompt in ["B", "C"] {
        holly.send(compact(&s1, prompt)).await.unwrap();
    }
    holly
        .send(InMsg::Oneshot {
            session: s1.clone(),
            op: "compact".into(),
            args: serde_json::json!({}),
        })
        .await
        .unwrap();
    // The supervisor routes in order: once a frame sent after them reaches
    // another (idle) session, they are in `s1`'s inbox.
    holly
        .send(InMsg::SetSessionMeta {
            session: marker.clone(),
            name: Some("queued".into()),
            action: None,
            if_unset: false,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !matches!(
            marker_sub.recv().await,
            Ok(OutEvent::SessionMetaChanged { .. })
        ) {}
    })
    .await
    .expect("the queued frames reached the session");
    gate.add_permits(1);

    let source = until_ended(&mut sub, &s1).await;
    let successor = successor_of(&mut succ_sub, &s1).await;
    let successor_events = collect_until_done(succ_sub, &successor).await;

    let errors = answered_errors(&source);
    assert_eq!(errors.len(), 3, "B, C and the Oneshot: {source:?}");
    for message in &errors {
        assert!(
            message.contains(&successor.0),
            "names the successor: {message}"
        );
    }
    assert_eq!(
        source
            .iter()
            .filter(|e| matches!(e, OutEvent::Compacted { .. }))
            .count(),
        1,
        "only A compacted: {source:?}"
    );
    assert_eq!(pinned(&successor_events), Some("A"));
}

/// A `Compact` stashed behind a parked turn that then overflows and forks on
/// its own: the host's request did not run, so it is answered with an
/// `Error` + `Done` rather than lost, and the successor stays unpinned.
#[tokio::test]
async fn a_compact_stashed_behind_an_overflowing_turn_is_answered() {
    let seen = Seen::default();
    // Call 1 parks the turn on a tool call.
    let holly = engine_with(&seen, None, Some(1), Some(4_000));
    let s1 = SessionId::new("s1");

    let mut sub = holly.subscribe();
    let mut succ_sub = holly.subscribe();
    holly.send(InMsg::prompt(s1.clone(), "go")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !matches!(sub.recv().await, Ok(OutEvent::ToolExec { .. })) {}
    })
    .await
    .expect("the turn parked on its tool call");

    // Stashed: the turn is live.
    holly.send(compact(&s1, NEW)).await.unwrap();
    // The result overflows the window, so the next round forks.
    holly
        .send(InMsg::ToolResult {
            session: s1.clone(),
            request_id: "t1".into(),
            content: vec![ContentPart::text("x".repeat(14_000))],
            is_error: false,
            duration_ms: None,
            exit_code: None,
        })
        .await
        .unwrap();

    let source = until_ended(&mut sub, &s1).await;
    let successor = successor_of(&mut succ_sub, &s1).await;
    assert!(
        source
            .iter()
            .any(|e| matches!(e, OutEvent::Compacted { auto: true, .. })),
        "the overflow forked: {source:?}"
    );
    let errors = answered_errors(&source);
    assert_eq!(errors.len(), 1, "the stashed Compact: {source:?}");
    assert!(errors[0].contains(&successor.0), "{}", errors[0]);

    let successor_events = collect_until_done(succ_sub, &successor).await;
    assert_eq!(pinned(&successor_events), None, "the Compact never ran");
    assert!(systems(&seen, &successor).iter().all(|s| s == OLD));
}

#[tokio::test]
async fn a_blank_system_prompt_is_refused_and_the_source_stays_live() {
    let seen = Seen::default();
    let holly = engine_with(&seen, None, None, None);
    let s1 = SessionId::new("s1");
    one_turn(&holly, &s1, "hello").await;

    let sub = holly.subscribe();
    holly.send(compact(&s1, " \n\t")).await.unwrap();
    let events = collect_until_done(sub, &s1).await;
    let errors = answered_errors(&events);
    assert_eq!(errors.len(), 1, "{events:?}");
    assert!(errors[0].contains("empty"), "{}", errors[0]);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, OutEvent::Compacted { .. })),
        "nothing forked: {events:?}"
    );
    assert_eq!(systems(&seen, &s1), vec![OLD], "no summary call was made");
    assert!(holly.is_live(&s1));
}

/// A user fork of a pinned session runs on the pin too.
#[tokio::test]
async fn a_fork_of_a_pinned_session_keeps_the_pin() {
    let seen = Seen::default();
    let holly = engine_with(&seen, None, None, None);
    let pinned_session = compact_onto_new(&holly).await;

    let mut sub = holly.subscribe();
    holly
        .send(InMsg::ForkSession {
            session: pinned_session.clone(),
            at_turn: None,
        })
        .await
        .unwrap();
    let fork = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(OutEvent::SessionForked {
                session,
                forked_from,
                ..
            }) = sub.recv().await
            {
                if forked_from == pinned_session {
                    return session;
                }
            }
        }
    })
    .await
    .expect("the fork started");

    one_turn(&holly, &fork, "and the fork?").await;
    assert_eq!(systems(&seen, &fork), vec![NEW]);
}

/// A sub-agent is its own session with its own agent: a parent's pin is not
/// its prompt.
#[tokio::test]
async fn a_sub_agent_of_a_pinned_session_does_not_inherit_the_pin() {
    let seen = Seen::default();
    let holly = engine_with(&seen, None, None, None);
    let parent = compact_onto_new(&holly).await;

    let child = SessionId::new("child");
    let sub = holly.subscribe();
    holly
        .send(InMsg::Spawn {
            session: child.clone(),
            parent: Some(parent),
            predecessor: None,
            agent: "general".into(),
            prompt: "one".into(),
            user: None,
            model: None,
            mode: None,
            workdir: None,
        })
        .await
        .unwrap();
    let events = collect_until_done(sub, &child).await;
    assert_eq!(pinned(&events), None, "{events:?}");
    assert_eq!(systems(&seen, &child), vec![OLD]);
}

/// A pinned session that overflows forks on its own; its successor carries
/// the pin, and the summary runs under it too.
#[tokio::test]
async fn an_overflow_successor_of_a_pinned_session_keeps_the_pin() {
    let seen = Seen::default();
    let holly = engine_with(&seen, None, None, Some(4_000));
    let pinned_session = compact_onto_new(&holly).await;
    for i in 0..3 {
        let text = format!("turn-{i}: {}", "y".repeat(490));
        one_turn(&holly, &pinned_session, &text).await;
    }

    let mut sub = holly.subscribe();
    holly
        .send(InMsg::prompt(pinned_session.clone(), "x".repeat(11_000)))
        .await
        .unwrap();
    let overflow = successor_of(&mut sub, &pinned_session).await;
    let events = collect_until_done(sub, &overflow).await;

    assert_eq!(pinned(&events), Some(NEW), "{events:?}");
    assert!(systems(&seen, &pinned_session).iter().all(|s| s == NEW));
    assert_eq!(systems(&seen, &overflow), vec![NEW]);
}
