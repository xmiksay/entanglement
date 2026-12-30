//! A log that never starts the session it is resumed as is refused (#1025):
//! a loader that keyed a sub-agent's id to its own empty rows, or handed
//! another root's file, must not cache a blank or foreign session under it.
//! Nor is a sub-agent its log shows compacted away (ADR-0243) or ended
//! (ADR-0028) revived from it.

use std::sync::Arc;

use entanglement_core::{Holly, InMsg, OutEvent, SessionId, UnknownSession};
use tokio::sync::broadcast;

use super::unknown_session::{
    assert_nothing_spawned, engine, error_text, is_done, one_turn_log, recv_until, MapLoader,
    Records,
};

fn spawn(child: &SessionId, parent: Option<&SessionId>) -> InMsg {
    InMsg::Spawn {
        session: child.clone(),
        parent: parent.cloned(),
        predecessor: None,
        agent: "general".into(),
        prompt: "task".into(),
        user: None,
        model: None,
        mode: None,
        workdir: None,
    }
}

fn never_starts(text: &str) -> bool {
    text.contains("never starts this session")
}

#[tokio::test]
async fn a_loaded_log_of_another_root_is_refused() {
    let kid = SessionId::new("kid");
    let loader = Arc::new(MapLoader::default());
    let other = one_turn_log(&SessionId::new("other-root")).await;
    loader.logs.lock().unwrap().insert(kid.clone(), other);
    let (holly, seen) = engine(UnknownSession::Resume(loader));
    let mut sub = holly.subscribe();

    holly.send(InMsg::prompt(kid.clone(), "hi")).await.unwrap();
    let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
    assert_eq!(ev.session(), Some(&kid));
    let text = error_text(ev);
    assert!(never_starts(&text), "{text}");
    assert_nothing_spawned(&holly, &mut sub, &kid).await;
    assert!(seen.lock().unwrap().is_empty(), "nothing reached the model");
}

/// Hibernated `root` → `kid` tree on a fresh engine, `kid` now down.
async fn hibernated_tree(
    holly: &Holly,
    sub: &mut broadcast::Receiver<OutEvent>,
    root: &SessionId,
    kid: &SessionId,
) {
    holly.send(spawn(root, None)).await.unwrap();
    recv_until(sub, is_done(root)).await;
    holly.send(spawn(kid, Some(root))).await.unwrap();
    recv_until(sub, is_done(kid)).await;
    holly.hibernate(root.clone()).await.unwrap();
    recv_until(
        sub,
        |e| matches!(e, OutEvent::SessionHibernated { session, .. } if session == kid),
    )
    .await;
}

/// Resumed explicitly, a log that never names the id is a copy into a fresh
/// id — unless the engine knows the id is a sub-agent: its history is only
/// ever in its own root's log.
#[tokio::test]
async fn an_explicit_resume_of_another_roots_log_is_refused_for_a_known_sub_agent() {
    let (root, kid) = (SessionId::new("root"), SessionId::new("kid"));
    let other = one_turn_log(&SessionId::new("other-root")).await;
    let (holly, _) = engine(UnknownSession::SpawnBlank);
    let mut sub = holly.subscribe();
    hibernated_tree(&holly, &mut sub, &root, &kid).await;

    holly.resume(kid.clone(), other).await.unwrap();
    let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
    assert_eq!(ev.session(), Some(&kid));
    let OutEvent::Error { message, .. } = ev else {
        unreachable!()
    };
    assert!(never_starts(&message), "{message}");
    assert_nothing_spawned(&holly, &mut sub, &kid).await;
}

fn started(
    session: &str,
    parent: Option<&str>,
    predecessor: Option<&str>,
) -> (Option<InMsg>, OutEvent) {
    let ev = OutEvent::SessionStarted {
        session: SessionId::new(session),
        parent: parent.map(SessionId::new),
        predecessor: predecessor.map(SessionId::new),
        agent: "general".into(),
        model: None,
        root: parent.is_none(),
        ts: 0,
        user: None,
    };
    (None, ev)
}

fn ended(session: &str) -> (Option<InMsg>, OutEvent) {
    let session = SessionId::new(session);
    (None, OutEvent::SessionEnded { session, ts: 0 })
}

/// The first `Error` a prompt to `kid` loading `log` gets, on a fresh engine.
async fn loaded_refusal(kid: &SessionId, log: Records) -> String {
    let loader = Arc::new(MapLoader::default());
    loader.logs.lock().unwrap().insert(kid.clone(), log);
    let (holly, _) = engine(UnknownSession::Resume(loader));
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(kid.clone(), "hi")).await.unwrap();
    let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
    assert_eq!(ev.session(), Some(kid));
    let text = error_text(ev);
    assert_nothing_spawned(&holly, &mut sub, kid).await;
    text
}

/// A fresh process learns the compaction from the log itself (ADR-0243),
/// and says where the lineage went rather than that the log is foreign.
#[tokio::test]
async fn a_loaded_child_compacted_away_points_at_its_successor() {
    let kid = SessionId::new("kid");
    let log = vec![
        started("root", None, None),
        started("kid", Some("root"), None),
        ended("kid"),
        started("kid2", Some("root"), Some("kid")),
    ];
    let text = loaded_refusal(&kid, log).await;
    assert!(text.contains("compacted into `kid2`"), "{text}");
}

/// A sub-agent its log shows ended is spent (ADR-0028), on both paths.
#[tokio::test]
async fn a_child_its_log_shows_ended_is_not_revived() {
    let kid = SessionId::new("kid");
    let log = vec![
        started("root", None, None),
        started("kid", Some("root"), None),
        ended("kid"),
    ];
    let text = loaded_refusal(&kid, log.clone()).await;
    assert!(text.contains("sub-agent ended"), "{text}");

    let (holly, _) = engine(UnknownSession::SpawnBlank);
    let mut sub = holly.subscribe();
    holly.resume(kid.clone(), log).await.unwrap();
    let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
    assert!(error_text(ev).contains("sub-agent ended"));
}

/// The issue's symptom: a hibernated sub-agent whose loader looked it up as
/// if it were a root found no rows; core knows it is a sub-agent, so the
/// empty log is no blank session.
#[tokio::test]
async fn an_empty_log_for_a_known_sub_agent_is_refused() {
    let (root, kid) = (SessionId::new("root"), SessionId::new("kid"));
    let loader = Arc::new(MapLoader::default());
    loader.logs.lock().unwrap().insert(kid.clone(), Vec::new());
    let (holly, _) = engine(UnknownSession::Resume(loader));
    let mut sub = holly.subscribe();

    // Spawned explicitly: under `Resume` a prompt would load the root.
    hibernated_tree(&holly, &mut sub, &root, &kid).await;

    holly
        .send(InMsg::prompt(kid.clone(), "again"))
        .await
        .unwrap();
    let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
    assert_eq!(ev.session(), Some(&kid));
    let OutEvent::Error { message, .. } = ev else {
        unreachable!()
    };
    assert!(never_starts(&message), "{message}");
    assert_nothing_spawned(&holly, &mut sub, &kid).await;
}
