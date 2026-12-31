//! The host's typed compaction with a new system prompt (#1047, ADR-0274):
//! `InMsg::Compact { system_prompt }` summarizes under the source's prompt and
//! starts the successor pinned to the new one — announced as
//! `SystemPromptChanged`, kept across a resume and later compactions, and
//! winning over the `system_prompt_resolver`. A failure is an `Error` + `Done`
//! on the source, which stays live. The frame is trusted-only.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, EngineConfig, Holly, InMsg, Llm, LlmRequest, LlmResponse, LlmStream,
    OutEvent, SessionId, ToolCall, WirePolicy,
};
use tokio::sync::broadcast::Receiver;

use crate::common::collect_until_done;

pub(crate) const OLD: &str = "OLD PROMPT";
pub(crate) const NEW: &str = "NEW PROMPT";

/// `(cache_key, system)` of every request, in arrival order.
pub(crate) type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// Records each request and answers with text; when `fail_on` is set, that
/// (1-based) call fails instead — the compaction's summary call in the
/// failure test — and when `tool_on` is, that call asks for one `probe` tool
/// call `t1` instead.
struct RecordingLlm {
    seen: Seen,
    calls: Arc<AtomicUsize>,
    fail_on: Option<usize>,
    tool_on: Option<usize>,
}

#[async_trait]
impl Llm for RecordingLlm {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        self.seen.lock().unwrap().push((
            req.cache_key.unwrap_or_default().to_string(),
            req.system.to_string(),
        ));
        if self.fail_on == Some(n) {
            anyhow::bail!("summary backend down");
        }
        let tool_calls = if self.tool_on == Some(n) {
            vec![ToolCall {
                id: "t1".into(),
                name: "probe".into(),
                input: "{}".into(),
                provider_meta: None,
            }]
        } else {
            vec![]
        };
        Ok(stream_from_response(LlmResponse {
            text: "the gist".into(),
            tool_calls,
            ..Default::default()
        }))
    }
}

/// An engine whose resolver answers [`OLD`] for every session, so a pinned
/// prompt can only come from the successor's own pin.
fn engine(seen: &Seen, fail_on: Option<usize>) -> Holly {
    engine_with(seen, fail_on, None, None)
}

/// [`engine`] with a tool call on call `tool_on` and a `context_window`.
pub(crate) fn engine_with(
    seen: &Seen,
    fail_on: Option<usize>,
    tool_on: Option<usize>,
    context_window: Option<usize>,
) -> Holly {
    let seen = seen.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    Holly::spawn(EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(RecordingLlm {
                seen: seen.clone(),
                calls: calls.clone(),
                fail_on,
                tool_on,
            }) as Box<dyn Llm>
        }),
        system_prompt_resolver: Some(Arc::new(|_, _| Some(OLD.to_string()))),
        context_window,
        ..EngineConfig::default()
    })
}

pub(crate) fn compact(session: &SessionId, system_prompt: &str) -> InMsg {
    InMsg::Compact {
        session: session.clone(),
        system_prompt: Some(system_prompt.into()),
        instructions: None,
        kept: None,
    }
}

/// The systems the requests cached under `key` were sent with.
pub(crate) fn systems(seen: &Seen, key: &SessionId) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(k, _)| *k == key.0)
        .map(|(_, s)| s.clone())
        .collect()
}

pub(crate) async fn one_turn(holly: &Holly, sid: &SessionId, text: &str) -> Vec<OutEvent> {
    let sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), text)).await.unwrap();
    collect_until_done(sub, sid).await
}

/// Wait for the `SessionStarted` of `source`'s successor.
pub(crate) async fn successor_of(sub: &mut Receiver<OutEvent>, source: &SessionId) -> SessionId {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(OutEvent::SessionStarted {
                session,
                predecessor: Some(p),
                ..
            }) = sub.recv().await
            {
                if p == *source {
                    return session;
                }
            }
        }
    })
    .await
    .expect("a successor started")
}

/// Run a turn on `s1`, compact it onto [`NEW`], and return the successor once
/// its first (seed) turn is done.
pub(crate) async fn compact_onto_new(holly: &Holly) -> SessionId {
    let s1 = SessionId::new("s1");
    one_turn(holly, &s1, "hello").await;
    let mut sub = holly.subscribe();
    holly.send(compact(&s1, NEW)).await.unwrap();
    let successor = successor_of(&mut sub, &s1).await;
    collect_until_done(sub, &successor).await;
    successor
}

#[tokio::test]
async fn the_summary_runs_under_the_old_prompt_and_the_successor_on_the_new() {
    let seen = Seen::default();
    let holly = engine(&seen, None);
    let successor = compact_onto_new(&holly).await;
    let s1 = SessionId::new("s1");

    // The source's turn and its summary call both ran under its own prompt.
    let source = systems(&seen, &s1);
    assert_eq!(
        source,
        vec![OLD, OLD],
        "turn + summary under the old prompt"
    );

    // The successor's first turn (its seed) ran on the new one, though the
    // resolver still answers OLD for it: the pin wins.
    assert_eq!(systems(&seen, &successor), vec![NEW]);
    assert!(!holly.is_live(&s1), "the source is retired");
}

#[tokio::test]
async fn the_successor_announces_its_pinned_prompt() {
    let seen = Seen::default();
    let holly = engine(&seen, None);
    let s1 = SessionId::new("s1");
    one_turn(&holly, &s1, "hello").await;

    let mut sub = holly.subscribe();
    holly.send(compact(&s1, NEW)).await.unwrap();
    let successor = successor_of(&mut sub, &s1).await;
    let pinned = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(OutEvent::SystemPromptChanged {
                session,
                system_prompt,
            }) = sub.recv().await
            {
                if session == successor {
                    return system_prompt;
                }
            }
        }
    })
    .await
    .expect("the successor announced its prompt");
    assert_eq!(pinned, NEW);
}

/// A restart: the successor's own log, resumed on a fresh engine whose
/// resolver knows nothing of the pin, still runs on the new prompt.
#[tokio::test]
async fn a_resumed_successor_keeps_its_pinned_prompt() {
    let seen = Seen::default();
    let holly = engine(&seen, None);
    let s1 = SessionId::new("s1");
    one_turn(&holly, &s1, "hello").await;

    // Everything the successor emits, as its persisted log would hold it.
    let mut sub = holly.subscribe();
    holly.send(compact(&s1, NEW)).await.unwrap();
    let successor = successor_of(&mut sub, &s1).await;
    let mut records = vec![(
        None,
        OutEvent::SessionStarted {
            session: successor.clone(),
            parent: None,
            predecessor: Some(s1.clone()),
            agent: "general".into(),
            mode: "build".into(),
            model: None,
            root: true,
            ts: 0,
            user: None,
        },
    )];
    records.extend(
        collect_until_done(sub, &successor)
            .await
            .into_iter()
            .map(|ev| (None, ev)),
    );
    assert!(
        records
            .iter()
            .any(|(_, ev)| matches!(ev, OutEvent::SystemPromptChanged { .. })),
        "the pin is in the successor's log: {records:?}"
    );
    holly.shutdown().await;

    let seen = Seen::default();
    let restarted = engine(&seen, None);
    restarted.resume(successor.clone(), records).await.unwrap();
    one_turn(&restarted, &successor, "and now?").await;
    assert_eq!(systems(&seen, &successor), vec![NEW]);
}

/// A pinned session's later compaction — the wire's `Oneshot`, which carries
/// no prompt — keeps the pin rather than falling back to the resolver.
#[tokio::test]
async fn a_pin_survives_a_later_plain_compaction() {
    let seen = Seen::default();
    let holly = engine(&seen, None);
    let successor = compact_onto_new(&holly).await;

    let mut sub = holly.subscribe();
    holly
        .send(InMsg::Oneshot {
            session: successor.clone(),
            op: "compact".into(),
            args: serde_json::json!({ "system_prompt": "IGNORED" }),
        })
        .await
        .unwrap();
    let third = successor_of(&mut sub, &successor).await;
    collect_until_done(sub, &third).await;

    assert!(
        systems(&seen, &successor).iter().all(|s| s == NEW),
        "the pinned session summarizes under its pin"
    );
    assert_eq!(systems(&seen, &third), vec![NEW], "Oneshot args never pin");
}

#[tokio::test]
async fn a_failed_compaction_is_reported_and_the_source_stays_live() {
    let seen = Seen::default();
    // Call 1 is the turn, call 2 the summary.
    let holly = engine(&seen, Some(2));
    let s1 = SessionId::new("s1");
    one_turn(&holly, &s1, "hello").await;

    let sub = holly.subscribe();
    holly.send(compact(&s1, NEW)).await.unwrap();
    let events = collect_until_done(sub, &s1).await;
    assert!(
        events.iter().any(|e| matches!(e, OutEvent::Error { .. })),
        "the failure is reported: {events:?}"
    );
    assert!(
        matches!(events.last(), Some(OutEvent::Done { .. })),
        "a Done closes the failed op: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            OutEvent::Compacted { .. } | OutEvent::SystemPromptChanged { .. }
        )),
        "nothing forked: {events:?}"
    );

    // Still live, still on its own prompt: the host can retry.
    one_turn(&holly, &s1, "still there?").await;
    assert_eq!(systems(&seen, &s1), vec![OLD, OLD, OLD]);
}

#[tokio::test]
async fn the_wire_refuses_a_compact_unless_the_embedder_admits_it() {
    let seen = Seen::default();
    let holly = engine(&seen, None);
    let s1 = SessionId::new("s1");
    assert!(holly.send_from_wire(compact(&s1, NEW)).await.is_err());
    assert!(
        WirePolicy::default()
            .allow("compact")
            .expect("compact is admittable")
            .admits(&compact(&s1, NEW)),
        "an embedder that gates it itself may admit it"
    );
}
