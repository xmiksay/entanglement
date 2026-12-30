//! A log that never starts the session it is resumed as is refused (#1025):
//! a loader that keyed a sub-agent's id to its own empty rows, or handed
//! another root's file, must not cache a blank or foreign session under it.

use std::sync::Arc;

use entanglement_core::{InMsg, OutEvent, SessionId, UnknownSession};

use super::unknown_session::{
    assert_nothing_spawned, engine, error_text, is_done, one_turn_log, recv_until, MapLoader,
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

#[tokio::test]
async fn an_explicit_resume_of_another_roots_log_is_refused() {
    let kid = SessionId::new("kid");
    let other = one_turn_log(&SessionId::new("other-root")).await;
    let (holly, _) = engine(UnknownSession::SpawnBlank);
    let mut sub = holly.subscribe();

    holly.resume(kid.clone(), other).await.unwrap();
    let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
    assert_eq!(ev.session(), Some(&kid));
    let OutEvent::Error { message, .. } = ev else {
        unreachable!()
    };
    assert!(never_starts(&message), "{message}");
    assert_nothing_spawned(&holly, &mut sub, &kid).await;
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
    holly.send(spawn(&root, None)).await.unwrap();
    recv_until(&mut sub, is_done(&root)).await;
    holly.send(spawn(&kid, Some(&root))).await.unwrap();
    recv_until(&mut sub, is_done(&kid)).await;
    holly.hibernate(root.clone()).await.unwrap();
    recv_until(
        &mut sub,
        |e| matches!(e, OutEvent::SessionHibernated { session, .. } if *session == kid),
    )
    .await;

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
