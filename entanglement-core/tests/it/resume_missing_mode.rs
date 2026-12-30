//! A log that starts a session but lost its `ModeChanged` (a persistence
//! gap) is refused rather than rebuilt under the default mode (#1027) — for
//! a root, a copy of it and a sub-agent of its tree; an intact log, a log
//! from before modes and an empty one still resume.

use std::sync::Arc;

use entanglement_core::{InMsg, OutEvent, SessionId, UnknownSession};

use super::resume_mode::{engine_with, started_mode, tree, Recorder, WAIT};
use super::unknown_session::{
    assert_nothing_spawned, error_text, is_done, recv_until, MapLoader, Records,
};

fn lost_mode(text: &str) -> bool {
    text.contains("holds no `ModeChanged` for it")
}

/// A recorded `root` → `kid` tree, `kid` still live, with `drop`'s
/// `ModeChanged` records cut out.
async fn tree_log_without_mode_of(drop: Option<&SessionId>) -> Records {
    let holly = engine_with(UnknownSession::SpawnBlank);
    let (root, kid) = (SessionId::new("root"), SessionId::new("kid"));
    let mut rec = Recorder::new(&holly, &[&root, &kid]);
    tree(&holly, &mut rec, &root, &kid).await;
    rec.log
        .into_iter()
        .filter(
            |(_, ev)| !matches!(ev, OutEvent::ModeChanged { session, .. } if Some(session) == drop),
        )
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_root_log_without_its_mode_is_refused() {
    let root = SessionId::new("root");
    let log = tree_log_without_mode_of(Some(&root)).await;
    let holly = engine_with(UnknownSession::SpawnBlank);
    let mut sub = holly.subscribe();

    holly.resume(root.clone(), log).await.unwrap();
    let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
    assert_eq!(ev.session(), Some(&root));
    let text = error_text(ev);
    assert!(lost_mode(&text), "{text}");
    assert_nothing_spawned(&holly, &mut sub, &root).await;
}

/// The loader path answers every queued message with the refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_loaded_root_log_without_its_mode_refuses_each_queued_message() {
    let root = SessionId::new("root");
    let loader = Arc::new(MapLoader::default());
    let log = tree_log_without_mode_of(Some(&root)).await;
    loader.logs.lock().unwrap().insert(root.clone(), log);
    let holly = engine_with(UnknownSession::Resume(loader));
    let mut sub = holly.subscribe();

    for text in ["one", "two"] {
        holly.send(InMsg::prompt(root.clone(), text)).await.unwrap();
    }
    for _ in 0..2 {
        let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
        assert_eq!(ev.session(), Some(&root));
        let text = error_text(ev);
        assert!(lost_mode(&text), "{text}");
    }
    assert_nothing_spawned(&holly, &mut sub, &root).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_of_a_root_log_without_its_mode_is_refused() {
    let log = tree_log_without_mode_of(Some(&SessionId::new("root"))).await;
    let copy = SessionId::new("copy");
    let holly = engine_with(UnknownSession::SpawnBlank);
    let mut sub = holly.subscribe();

    holly.resume_copy(copy.clone(), log).await.unwrap();
    let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
    assert_eq!(ev.session(), Some(&copy));
    assert!(lost_mode(&error_text(ev)));
    assert_nothing_spawned(&holly, &mut sub, &copy).await;
}

/// A child that lost its mode is refused on its own resume, and left down
/// (with an `Error`) by its root's cascade, which still resumes the root.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_without_its_mode_is_refused_and_its_root_still_resumes() {
    let (root, kid) = (SessionId::new("root"), SessionId::new("kid"));
    let log = tree_log_without_mode_of(Some(&kid)).await;

    let holly = engine_with(UnknownSession::SpawnBlank);
    let mut sub = holly.subscribe();
    holly.resume(kid.clone(), log.clone()).await.unwrap();
    let ev = recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await;
    assert_eq!(ev.session(), Some(&kid));
    assert!(lost_mode(&error_text(ev)));
    assert_nothing_spawned(&holly, &mut sub, &kid).await;

    let holly = engine_with(UnknownSession::SpawnBlank);
    let (mut sub, mut starts) = (holly.subscribe(), holly.subscribe());
    holly.resume(root.clone(), log).await.unwrap();
    assert_eq!(started_mode(&mut starts, &root).await, "build");
    let ev = recv_until(
        &mut sub,
        |e| matches!(e, OutEvent::Error { session, .. } if session == &kid),
    )
    .await;
    let OutEvent::Error { message, .. } = ev else {
        unreachable!()
    };
    assert!(lost_mode(&message), "{message}");
    assert!(!holly.is_live(&kid), "the child is not rebuilt");
}

/// The intact log resumes the whole tree in its recorded mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_intact_tree_log_resumes() {
    let (root, kid) = (SessionId::new("root"), SessionId::new("kid"));
    let log = tree_log_without_mode_of(None).await;
    let holly = engine_with(UnknownSession::SpawnBlank);
    // One subscriber per session: their start-up events interleave.
    let (mut roots, mut kids) = (holly.subscribe(), holly.subscribe());

    holly.resume(root.clone(), log).await.unwrap();
    assert_eq!(started_mode(&mut roots, &root).await, "build");
    assert_eq!(started_mode(&mut kids, &kid).await, "build");
}

/// An empty log is a first message: the loader's root starts fresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_empty_loaded_log_starts_a_fresh_session() {
    let root = SessionId::new("fresh");
    let loader = Arc::new(MapLoader::default());
    loader.logs.lock().unwrap().insert(root.clone(), Vec::new());
    let holly = engine_with(UnknownSession::Resume(loader));
    let mut sub = holly.subscribe();

    holly.send(InMsg::prompt(root.clone(), "hi")).await.unwrap();
    tokio::time::timeout(WAIT, recv_until(&mut sub, is_done(&root)))
        .await
        .expect("the fresh session answers");
}
