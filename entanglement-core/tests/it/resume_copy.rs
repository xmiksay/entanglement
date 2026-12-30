//! A copy into a fresh id is its own call, `Holly::resume_copy` (#1025): a
//! plain resume of a log that never names the id is refused, and only an
//! admitted, replayed resume reaches the inbound bus.

use std::time::Duration;

use entanglement_core::{InMsg, OutEvent, SessionId, UnknownSession};
use tokio::sync::broadcast;

use super::unknown_session::{
    assert_nothing_spawned, engine, error_text, is_done, one_turn_log, recv_until,
};

/// Whether a `Resume` for `sid` reached the inbound bus within a short window.
async fn fanned_out(inbound: &mut broadcast::Receiver<InMsg>, sid: &SessionId) -> bool {
    tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match inbound.recv().await {
                Ok(InMsg::Resume { session, .. }) if &session == sid => return,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => std::future::pending::<()>().await,
            }
        }
    })
    .await
    .is_ok()
}

#[tokio::test]
async fn a_plain_resume_of_a_log_that_never_names_the_id_is_refused_unannounced() {
    let other = one_turn_log(&SessionId::new("other-root")).await;
    let (holly, _) = engine(UnknownSession::SpawnBlank);
    let mut sub = holly.subscribe();
    let mut inbound = holly.subscribe_inbound();
    let fresh = SessionId::new("fresh");

    holly.resume(fresh.clone(), other).await.unwrap();
    let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
    assert_eq!(ev.session(), Some(&fresh));
    let text = error_text(ev);
    assert!(text.contains("never starts this session"), "{text}");
    assert_nothing_spawned(&holly, &mut sub, &fresh).await;
    assert!(
        !fanned_out(&mut inbound, &fresh).await,
        "a refused resume is not fanned out"
    );
}

#[tokio::test]
async fn a_copy_resumes_the_log_roots_conversation_as_a_fresh_root() {
    let source = SessionId::new("source");
    let log = one_turn_log(&source).await;
    let (holly, seen) = engine(UnknownSession::SpawnBlank);
    let mut sub = holly.subscribe();
    let mut inbound = holly.subscribe_inbound();
    let copy = SessionId::new("copy");

    holly.resume_copy(copy.clone(), log).await.unwrap();
    assert!(
        fanned_out(&mut inbound, &copy).await,
        "an admitted copy is fanned out"
    );
    holly
        .send(InMsg::prompt(copy.clone(), "two"))
        .await
        .unwrap();
    recv_until(&mut sub, is_done(&copy)).await;

    let info = holly.session_info(&copy).expect("the copy is live");
    assert_eq!((info.parent, info.predecessor), (None, None));
    assert!(info.root);
    assert_eq!(info.agent, "general");
    let requests = seen.lock().unwrap();
    let texts: Vec<String> = requests
        .last()
        .expect("the copy reached the model")
        .iter()
        .map(|m| m.text())
        .collect();
    assert!(
        texts.iter().any(|t| t == "one"),
        "the source's turn: {texts:?}"
    );
    assert!(!holly.is_live(&source));
}

#[tokio::test]
async fn a_copy_into_an_id_the_log_names_is_refused() {
    let source = SessionId::new("source");
    let log = one_turn_log(&source).await;
    let (holly, _) = engine(UnknownSession::SpawnBlank);
    let mut sub = holly.subscribe();

    holly.resume_copy(source.clone(), log).await.unwrap();
    let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
    assert_eq!(ev.session(), Some(&source));
    let text = error_text(ev);
    assert!(text.contains("resume a copy into a fresh id"), "{text}");
    assert_nothing_spawned(&holly, &mut sub, &source).await;
}

/// A copy never takes an id the engine has seen (#1025): a hibernated one
/// has its own log and a retired seq cell, so the copy's rows and seqs would
/// fold into that history.
#[tokio::test]
async fn a_copy_into_a_hibernated_id_is_refused() {
    let log = one_turn_log(&SessionId::new("source")).await;
    let (holly, _) = engine(UnknownSession::SpawnBlank);
    let mut sub = holly.subscribe();
    let used = SessionId::new("used");
    holly.send(InMsg::prompt(used.clone(), "hi")).await.unwrap();
    recv_until(&mut sub, is_done(&used)).await;
    holly.hibernate(used.clone()).await.unwrap();
    recv_until(
        &mut sub,
        |e| matches!(e, OutEvent::SessionHibernated { session, .. } if session == &used),
    )
    .await;

    holly.resume_copy(used.clone(), log).await.unwrap();
    let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
    assert_eq!(ev.session(), Some(&used));
    let OutEvent::Error { message, .. } = ev else {
        unreachable!("matched an Error")
    };
    assert!(message.contains("already seen"), "{message}");
    assert_nothing_spawned(&holly, &mut sub, &used).await;
}
