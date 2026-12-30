//! A message for an id whose load is refused is not history (#1025): the
//! persistence tap holds it back while the loader runs, and the refusal must
//! not flush it — with the supervisor's `Error` — into a stray root log named
//! after the refused id.

use std::sync::{Arc, Mutex};

use entanglement_core::{InMsg, OutEvent, SessionId, UnknownSession};
use entanglement_runtime::persistence::spawn_persistence_subscriber_with_sink;
use tokio::sync::Semaphore;

use crate::resume_child_by_id::{engine, Requests, RootLoader, RootSink, Rows};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_load_writes_nothing() {
    let (requests, gate) = (Requests::default(), Arc::new(Semaphore::new(0)));
    let rows: Rows = Arc::new(Mutex::new(Vec::new()));
    // No rows at all: the loader answers `None`, an unknown session.
    let loader = Arc::new(RootLoader(Vec::new()));
    let holly = engine(&requests, &gate, UnknownSession::Resume(loader));
    let tap = spawn_persistence_subscriber_with_sink(&holly, Arc::new(RootSink(rows.clone())));
    let mut sub = holly.subscribe();
    let ghost = SessionId::new("ghost");

    holly
        .send(InMsg::prompt(ghost.clone(), "hello?"))
        .await
        .unwrap();
    loop {
        match sub.recv().await.expect("events stay open") {
            OutEvent::Error { session, .. } if session == ghost => break,
            _ => {}
        }
    }
    holly.shutdown().await;
    tap.await.unwrap();
    assert!(
        rows.lock().unwrap().is_empty(),
        "{:?}",
        rows.lock().unwrap()
    );
}
