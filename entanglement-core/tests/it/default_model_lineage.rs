//! The engine's default model (#1120) across a lineage: a sub-agent resolves
//! it under its inherited user, while a resumed session that logged no model
//! and its compaction successor keep their unbound backend — only a fresh
//! session takes the default.

use std::sync::{Arc, Mutex};

use entanglement_core::{InMsg, ModelResolver, OutEvent, SessionId, UserId};

use super::agent_model_pin::{drain_until, is_done};
use super::default_model::{catalog, engine_with, live_resolver, spawn, Served};
use super::unknown_session::one_turn_log;

/// Each resolution: `provider` and the user it was asked for.
type Calls = Arc<Mutex<Vec<(String, Option<String>)>>>;

fn recording(inner: ModelResolver, calls: &Calls) -> ModelResolver {
    let calls = calls.clone();
    Arc::new(move |user: Option<&UserId>, provider: &str, model: &str| {
        calls
            .lock()
            .unwrap()
            .push((provider.to_string(), user.map(|u| u.0.clone())));
        inner(user, provider, model)
    })
}

fn setup() -> (entanglement_core::Holly, Served, Calls) {
    let (live, served, calls) = (catalog(&[("acme", 1)]), Served::default(), Calls::default());
    let holly = engine_with(recording(live_resolver(&live, &served), &calls), &served);
    (holly, served, calls)
}

#[tokio::test]
async fn a_sub_agent_resolves_the_default_under_its_inherited_user() {
    let (holly, _, calls) = setup();
    let mut sub = holly.subscribe();
    let root = SessionId::new("root");
    let mut msg = spawn("root", None, "general");
    if let InMsg::Spawn { user, .. } = &mut msg {
        *user = Some(UserId::new("alice"));
    }
    holly.send(msg).await.unwrap();
    drain_until(&mut sub, is_done(&root)).await;
    // The child names no user: it inherits its parent's.
    let child = SessionId::new("root-child");
    holly
        .send(spawn("root-child", Some("root"), "general"))
        .await
        .unwrap();
    drain_until(&mut sub, is_done(&child)).await;

    let alice = Some("alice".to_string());
    assert_eq!(
        calls.lock().unwrap().clone(),
        [
            ("acme".to_string(), alice.clone()),
            ("acme".to_string(), alice)
        ]
    );
}

#[tokio::test]
async fn an_unbound_resume_and_its_compaction_successor_skip_the_default() {
    let (holly, served, calls) = setup();
    let mut sub = holly.subscribe();
    // Logged by an engine with no default: no `ModelChanged` in it.
    let sid = SessionId::new("logged");
    let log = one_turn_log(&sid).await;
    holly.resume(sid.clone(), log).await.unwrap();
    holly
        .send(InMsg::prompt(sid.clone(), "again"))
        .await
        .unwrap();
    drain_until(&mut sub, is_done(&sid)).await;

    holly
        .send(InMsg::Compact {
            session: sid.clone(),
            system_prompt: None,
            instructions: None,
            kept: None,
        })
        .await
        .unwrap();
    let evs = drain_until(
        &mut sub,
        |e| matches!(e, OutEvent::SessionStarted { predecessor: Some(p), .. } if p == &sid),
    )
    .await;
    let successor = match evs.last() {
        Some(OutEvent::SessionStarted { session, model, .. }) => {
            assert_eq!(model, &None, "the successor starts unbound");
            session.clone()
        }
        other => panic!("expected the successor's start, got {other:?}"),
    };
    holly
        .send(InMsg::prompt(successor.clone(), "after"))
        .await
        .unwrap();
    drain_until(&mut sub, is_done(&successor)).await;

    assert!(
        calls.lock().unwrap().is_empty(),
        "the default is never resolved"
    );
    assert!(
        served.lock().unwrap().iter().all(|s| s == "startup"),
        "{:?}",
        served.lock().unwrap()
    );
}

/// A host `Spawn` naming a `predecessor` but carrying no forked state (no
/// compaction or `/fork` behind it) still starts on its source's backend:
/// only a session with no predecessor takes the default.
#[tokio::test]
async fn a_host_spawn_with_a_predecessor_skips_the_default() {
    let (holly, served, calls) = setup();
    let mut sub = holly.subscribe();
    let root = SessionId::new("root");
    holly.send(spawn("root", None, "general")).await.unwrap();
    drain_until(&mut sub, is_done(&root)).await;
    assert_eq!(calls.lock().unwrap().len(), 1, "the root took the default");

    let next = SessionId::new("next");
    let mut msg = spawn("next", None, "general");
    if let InMsg::Spawn { predecessor, .. } = &mut msg {
        *predecessor = Some(root.clone());
    }
    holly.send(msg).await.unwrap();
    let evs = drain_until(&mut sub, is_done(&next)).await;
    assert!(evs.iter().any(|e| matches!(e,
        OutEvent::SessionStarted { session, model: None, .. } if session == &next)));
    assert!(!evs.iter().any(|e| matches!(e,
        OutEvent::ModelChanged { session, .. } if session == &next)));
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "the default is not resolved again"
    );
    assert_eq!(
        served.lock().unwrap().last().map(String::as_str),
        Some("startup")
    );
}
