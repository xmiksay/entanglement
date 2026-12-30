//! A background script whose nested card parks only *after* its session
//! retired (#884, ADR-0239) — the idle sweep hibernated it, or it was closed
//! — still gets a real seq: above every seq the session already used, so a
//! head's `seq > last_seen` dedupe folds the card instead of dropping a
//! seq-`0` one and leaving the script waiting forever. The script's seq lease
//! keeps that true however many other sessions retire meanwhile (#891,
//! ADR-0244).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{
    stream_from_response, InMsg, Llm, LlmRequest, LlmResponse, LlmStream, MessageRole, OutEvent,
    SessionId, ToolCall,
};
use entanglement_runtime::script_ops::ScriptRegistry;
use entanglement_runtime::tool_names::SCRIPT_TOOL;

use super::background_park::{approve_and_finish, engine_with};
use super::{is_launch_card, TempDir};

const WAIT: Duration = Duration::from_secs(5);

/// A fresh `go` turn launches a background script that waits for `gate` to
/// exist before its nested `edit` asks; every other round just answers.
struct GatedLaunch {
    gate: PathBuf,
}

#[async_trait]
impl Llm for GatedLaunch {
    async fn stream(&mut self, req: LlmRequest<'_>) -> anyhow::Result<LlmStream> {
        // The last real user prompt, with no tool round after it yet.
        let fresh_go = req
            .messages
            .iter()
            .rposition(|m| m.role == MessageRole::User && !m.text().starts_with("[mode: "))
            .is_some_and(|i| {
                req.messages[i].text() == "go"
                    && !req.messages[i..]
                        .iter()
                        .any(|m| m.role == MessageRole::Tool)
            });
        let script = format!(
            r#"host::bash("while [ ! -f '{}' ]; do sleep 0.05; done").await?; host::edit("f.txt", "", "approved\n").await?; "finished""#,
            self.gate.display()
        );
        let call = fresh_go.then(|| ToolCall {
            id: "t1".into(),
            name: SCRIPT_TOOL.into(),
            input: serde_json::json!({"script": script, "background": true}).to_string(),
            provider_meta: None,
        });
        Ok(stream_from_response(LlmResponse {
            text: if call.is_some() { "" } else { "ok" }.into(),
            tool_calls: call.into_iter().collect(),
            ..Default::default()
        }))
    }
}

/// How the session goes away before the script's card parks.
enum Retire {
    Hibernate,
    Close,
}

/// More than the engine's retired-counter cap (4096, ADR-0239 §6): without a
/// lease the script's session would be evicted and its card minted seq 0.
pub(super) const STORM: usize = 4100;

/// Spawn and close `n` other sessions, in batches small enough that the
/// batch's events never lag a fresh subscriber, each batch confirmed retired.
pub(super) async fn retire_storm(holly: &entanglement_core::Holly, n: usize) {
    const BATCH: usize = 50;
    for start in (0..n).step_by(BATCH) {
        let mut sub = holly.subscribe();
        let ids: Vec<SessionId> = (start..(start + BATCH).min(n))
            .map(|i| SessionId::new(format!("storm-{i}")))
            .collect();
        for id in &ids {
            holly
                .send(InMsg::Spawn {
                    session: id.clone(),
                    parent: None,
                    predecessor: None,
                    agent: entanglement_core::DEFAULT_AGENT.into(),
                    prompt: String::new(),
                    user: None,
                    model: None,
                    mode: None,
                    workdir: None,
                })
                .await
                .unwrap();
            holly
                .send(InMsg::CloseSession {
                    session: id.clone(),
                })
                .await
                .unwrap();
        }
        let mut left: HashSet<SessionId> = ids.into_iter().collect();
        while !left.is_empty() {
            match tokio::time::timeout(WAIT, sub.recv()).await {
                Ok(Ok(OutEvent::SessionEnded { session, .. })) => {
                    left.remove(&session);
                }
                Ok(Ok(_)) => {}
                other => panic!("storm batch at {start} did not retire: {other:?}"),
            }
        }
    }
}

/// Launch the gated script, retire the session, retire `storm` other
/// sessions, open the gate, and return the engine, the (detached) card's
/// request id and seq, and the highest seq the session authored before the
/// card.
async fn card_after_retire(
    dir: &TempDir,
    scripts: &ScriptRegistry,
    sid: &SessionId,
    retire: Retire,
    storm: usize,
) -> (entanglement_core::Holly, String, u64, u64) {
    let gate = dir.path.join("gate");
    let holly = engine_with(
        &dir.path,
        scripts.clone(),
        Arc::new(move || Box::new(GatedLaunch { gate: gate.clone() }) as Box<dyn Llm>),
    );
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();

    let mut last = 0;
    let track = |last: &mut u64, ev: &OutEvent| {
        if ev.session() == Some(sid) {
            *last = (*last).max(ev.seq().unwrap_or(0));
        }
    };
    // The turn ends once the launch returns its handle; the script waits.
    loop {
        match tokio::time::timeout(WAIT, sub.recv()).await {
            Ok(Ok(ev)) => {
                track(&mut last, &ev);
                if matches!(&ev, OutEvent::Done { session, .. } if session == sid) {
                    break;
                }
            }
            other => panic!("expected the launching turn to finish: {other:?}"),
        }
    }
    let msg = match retire {
        Retire::Hibernate => InMsg::HibernateSession {
            session: sid.clone(),
        },
        Retire::Close => InMsg::CloseSession {
            session: sid.clone(),
        },
    };
    holly.send(msg).await.unwrap();
    loop {
        match tokio::time::timeout(WAIT, sub.recv()).await {
            Ok(Ok(ev)) => {
                track(&mut last, &ev);
                if matches!(
                    &ev,
                    OutEvent::SessionHibernated { session, .. }
                        | OutEvent::SessionEnded { session, .. } if session == sid
                ) {
                    break;
                }
            }
            other => panic!("expected {sid} to retire: {other:?}"),
        }
    }
    assert!(!holly.is_live(sid), "the retired session is not live");
    if storm > 0 {
        // The storm's events would lag `sub`: resubscribe after it. The card
        // parks only once the gate opens, below.
        drop(sub);
        retire_storm(&holly, storm).await;
        sub = holly.subscribe();
    }

    std::fs::write(dir.path.join("gate"), "").unwrap();
    loop {
        match tokio::time::timeout(WAIT, sub.recv()).await {
            Ok(Ok(ev)) if is_launch_card(&ev) => {}
            Ok(Ok(OutEvent::ToolRequest {
                session,
                request_id,
                tool,
                seq,
                detached,
                ..
            })) if &session == sid && tool.contains("edit") => {
                assert!(detached, "a background script's card is detached");
                return (holly, request_id, seq, last);
            }
            Ok(Ok(ev)) => track(&mut last, &ev),
            other => panic!("expected the script's nested edit card: {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_card_parked_after_a_hibernate_gets_a_real_seq() {
    let dir = TempDir::new("bg-retired-hib");
    let scripts = ScriptRegistry::new();
    let sid = SessionId::new("hib");
    let (holly, request_id, seq, last) =
        card_after_retire(&dir, &scripts, &sid, Retire::Hibernate, 0).await;
    assert!(last > 0);
    assert!(
        seq > last,
        "card seq {seq} must exceed the session's {last}"
    );

    approve_and_finish(&holly, &scripts, &sid, &sid, request_id, &dir.path).await;
}

#[tokio::test]
async fn a_card_parked_after_a_close_gets_a_real_seq() {
    let dir = TempDir::new("bg-retired-close");
    let scripts = ScriptRegistry::new();
    let sid = SessionId::new("closed");
    let (holly, request_id, seq, last) =
        card_after_retire(&dir, &scripts, &sid, Retire::Close, 0).await;
    assert!(last > 0);
    assert!(
        seq > last,
        "card seq {seq} must exceed the session's {last}"
    );

    approve_and_finish(&holly, &scripts, &sid, &sid, request_id, &dir.path).await;
}

/// #891: more sessions than the retired-counter cap retire while the script
/// waits; its lease keeps the session's counter, so the card still gets a
/// real seq.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_card_parked_after_more_retirements_than_the_cap_gets_a_real_seq() {
    let dir = TempDir::new("bg-retired-storm");
    let scripts = ScriptRegistry::new();
    let sid = SessionId::new("leased");
    let (holly, request_id, seq, last) =
        card_after_retire(&dir, &scripts, &sid, Retire::Hibernate, STORM).await;
    assert!(last > 0);
    assert!(
        seq > last,
        "card seq {seq} must exceed the session's {last}"
    );

    approve_and_finish(&holly, &scripts, &sid, &sid, request_id, &dir.path).await;
}
