//! `Holly::await_live` (#1028): an awaitable "session is live" signal for a
//! lazy root, a `SessionLoader` load and an explicit resume — never missing
//! a start that races the call, and ending with a clear outcome when the
//! start is refused, never comes, or the engine shuts down.

use std::sync::Arc;
use std::time::Duration;

use entanglement_core::{InMsg, LiveError, OutEvent, SessionId, UnknownSession};
use tokio::sync::Semaphore;

use super::unknown_session::{engine, is_done, one_turn_log, recv_until, MapLoader};

const WAIT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn an_already_live_session_resolves_at_once() {
    let (holly, _) = engine(UnknownSession::SpawnBlank);
    let mut sub = holly.subscribe();
    let sid = SessionId::new("up");
    holly.send(InMsg::prompt(sid.clone(), "hi")).await.unwrap();
    recv_until(&mut sub, is_done(&sid)).await;
    assert_eq!(holly.await_live(&sid, Duration::ZERO).await, Ok(()));
}

/// The waiter starts before the message that starts the session.
#[tokio::test]
async fn a_lazy_root_resolves_on_its_start() {
    let (holly, _) = engine(UnknownSession::SpawnBlank);
    let sid = SessionId::new("lazy");
    let waiter = {
        let (holly, sid) = (holly.clone(), sid.clone());
        tokio::spawn(async move { holly.await_live(&sid, WAIT).await })
    };
    tokio::task::yield_now().await;
    holly.send(InMsg::prompt(sid.clone(), "hi")).await.unwrap();
    assert_eq!(waiter.await.unwrap(), Ok(()));
    assert!(holly.is_live(&sid));
}

/// The start races the call: sent first, awaited concurrently, on many ids.
/// Subscribe-then-check means none of them waits out the timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_racing_the_call_is_never_missed() {
    let (holly, _) = engine(UnknownSession::SpawnBlank);
    let mut waiters = Vec::new();
    for i in 0..40 {
        let sid = SessionId::new(format!("race-{i}"));
        let sender = holly.clone();
        let msg = InMsg::prompt(sid.clone(), "hi");
        tokio::spawn(async move { sender.send(msg).await });
        let holly = holly.clone();
        waiters.push(tokio::spawn(
            async move { holly.await_live(&sid, WAIT).await },
        ));
    }
    for waiter in waiters {
        assert_eq!(waiter.await.unwrap(), Ok(()));
    }
}

/// A gated `SessionLoader` load: the waiter resolves only once the load
/// finished and the session started.
#[tokio::test]
async fn a_lazy_load_resolves_once_the_loader_returns() {
    let sid = SessionId::new("stored");
    let gate = Arc::new(Semaphore::new(0));
    let loader = Arc::new(MapLoader {
        gate: Some(gate.clone()),
        ..MapLoader::default()
    });
    let log = one_turn_log(&sid).await;
    loader.logs.lock().unwrap().insert(sid.clone(), log);
    let (holly, _) = engine(UnknownSession::Resume(loader));
    holly.send(InMsg::prompt(sid.clone(), "two")).await.unwrap();
    assert_eq!(
        holly.await_live(&sid, Duration::from_millis(100)).await,
        Err(LiveError::Timeout),
        "still loading"
    );
    gate.add_permits(1);
    assert_eq!(holly.await_live(&sid, WAIT).await, Ok(()));
}

#[tokio::test]
async fn a_load_that_finds_nothing_is_refused() {
    let (holly, _) = engine(UnknownSession::Resume(Arc::new(MapLoader::default())));
    let sid = SessionId::new("missing");
    let waiter = {
        let (holly, sid) = (holly.clone(), sid.clone());
        tokio::spawn(async move { holly.await_live(&sid, WAIT).await })
    };
    tokio::task::yield_now().await;
    holly.send(InMsg::prompt(sid.clone(), "hi")).await.unwrap();
    match waiter.await.unwrap() {
        Err(LiveError::Refused(why)) => assert!(why.contains("unknown session"), "{why}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn an_explicit_resume_resolves_and_a_refused_one_says_why() {
    let (holly, _) = engine(UnknownSession::SpawnBlank);
    let sid = SessionId::new("resumed");
    holly
        .resume(sid.clone(), one_turn_log(&sid).await)
        .await
        .unwrap();
    assert_eq!(holly.await_live(&sid, WAIT).await, Ok(()));

    // Another root's log never starts this id (#1025).
    let other = one_turn_log(&SessionId::new("other")).await;
    let stray = SessionId::new("stray");
    let waiter = {
        let (holly, stray) = (holly.clone(), stray.clone());
        tokio::spawn(async move { holly.await_live(&stray, WAIT).await })
    };
    tokio::task::yield_now().await;
    holly.resume(stray.clone(), other).await.unwrap();
    match waiter.await.unwrap() {
        Err(LiveError::Refused(why)) => assert!(why.contains("never starts"), "{why}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// An `Error` of a session the supervisor is already starting is no
/// refusal: a `SetWorkdir` refused (no resolver) right behind a lazy root's
/// first prompt keeps the waiter waiting for the start.
#[tokio::test]
async fn an_error_of_a_starting_session_keeps_waiting() {
    let (holly, _) = engine(UnknownSession::SpawnBlank);
    let mut sub = holly.subscribe();
    let sid = SessionId::new("cd");
    let waiter = {
        let (holly, sid) = (holly.clone(), sid.clone());
        tokio::spawn(async move { holly.await_live(&sid, WAIT).await })
    };
    tokio::task::yield_now().await;
    holly
        .send(InMsg::SetWorkdir {
            session: sid.clone(),
            dir: "/nowhere".into(),
            approve: None,
        })
        .await
        .unwrap();
    recv_until(
        &mut sub,
        |e| matches!(e, OutEvent::Error { session, .. } if session == &sid),
    )
    .await;
    assert_eq!(waiter.await.unwrap(), Ok(()));
}

#[tokio::test]
async fn nothing_starting_times_out_and_shutdown_closes() {
    let (holly, _) = engine(UnknownSession::SpawnBlank);
    let sid = SessionId::new("never");
    assert_eq!(
        holly.await_live(&sid, Duration::from_millis(50)).await,
        Err(LiveError::Timeout)
    );
    let waiter = {
        let (holly, sid) = (holly.clone(), sid.clone());
        tokio::spawn(async move { holly.await_live(&sid, WAIT).await })
    };
    tokio::task::yield_now().await;
    holly.shutdown().await;
    assert_eq!(waiter.await.unwrap(), Err(LiveError::Closed));
    assert_eq!(
        holly.await_live(&sid, WAIT).await,
        Err(LiveError::Closed),
        "a call after shutdown"
    );
}
