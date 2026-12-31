//! A session's mode rides its `SessionStarted` (#1102, ADR-0275): every start
//! announces it — a fresh spawn, a resume, a compaction successor, a fork, a
//! copy — and replay takes it from the session's last start, then folds the
//! `ModeChanged`s after it. So a log that lost the start-up `ModeChanged`
//! still resumes in the right mode, never the default `build`.

use entanglement_core::{Holly, InMsg, OutEvent, SessionId, UnknownSession};
use tokio::sync::broadcast::Receiver;

use super::resume_mode::{
    done, engine_with, hibernate, is, set_mode, started_mode, Recorder, WAIT,
};
use super::unknown_session::{error_text, recv_until, Records};

fn engine() -> Holly {
    engine_with(UnknownSession::SpawnBlank)
}

/// Spawn `sid` (under `parent`, in `mode` when given) and let its first turn
/// finish.
async fn spawn_in(
    holly: &Holly,
    rec: &mut Recorder,
    sid: &SessionId,
    parent: Option<&SessionId>,
    mode: Option<&str>,
) {
    holly
        .send(InMsg::Spawn {
            session: sid.clone(),
            parent: parent.cloned(),
            predecessor: None,
            agent: "general".into(),
            prompt: "task".into(),
            user: None,
            model: None,
            mode: mode.map(Into::into),
            workdir: None,
        })
        .await
        .unwrap();
    rec.until(is(sid, done)).await;
}

/// The next `SessionStarted` matching `pred`, as `(session, mode)`.
async fn next_start(
    sub: &mut Receiver<OutEvent>,
    pred: impl Fn(&SessionId, Option<&SessionId>) -> bool,
) -> (SessionId, String) {
    loop {
        let ev = tokio::time::timeout(WAIT, sub.recv())
            .await
            .expect("timed out")
            .expect("event stream open");
        if let OutEvent::SessionStarted {
            session,
            predecessor,
            mode,
            ..
        } = ev
        {
            if pred(&session, predecessor.as_ref()) {
                return (session, mode);
            }
        }
    }
}

/// The mode `sid`'s next `SessionStarted` carries.
async fn start_of(sub: &mut Receiver<OutEvent>, sid: &SessionId) -> String {
    next_start(sub, |s, _| s == sid).await.1
}

/// `log` with every `ModeChanged` cut out: only the starts record modes.
fn without_mode_changes(log: Records) -> Records {
    log.into_iter()
        .filter(|(_, ev)| !matches!(ev, OutEvent::ModeChanged { .. }))
        .collect()
}

/// A `plan` root and its `research` child each resume in their own start's
/// mode from a log that holds no `ModeChanged` at all — the child by its own
/// id, with its root not running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn root_and_child_resume_in_their_start_mode() {
    let holly = engine();
    let (root, kid) = (SessionId::new("root"), SessionId::new("kid"));
    let mut rec = Recorder::new(&holly, &[&root, &kid]);
    spawn_in(&holly, &mut rec, &root, None, Some("plan")).await;
    spawn_in(&holly, &mut rec, &kid, Some(&root), Some("research")).await;
    hibernate(&holly, &mut rec, &kid).await;
    hibernate(&holly, &mut rec, &root).await;
    let log = without_mode_changes(rec.log);

    let holly = engine();
    let (mut starts, mut modes) = (holly.subscribe(), holly.subscribe());
    holly.resume(kid.clone(), log.clone()).await.unwrap();
    assert_eq!(start_of(&mut starts, &kid).await, "research");
    assert_eq!(started_mode(&mut modes, &kid).await, "research");
    assert!(!holly.is_live(&root));

    let holly = engine();
    let (mut starts, mut modes) = (holly.subscribe(), holly.subscribe());
    holly.resume(root.clone(), log).await.unwrap();
    assert_eq!(start_of(&mut starts, &root).await, "plan");
    assert_eq!(started_mode(&mut modes, &root).await, "plan");
}

/// A `ModeChanged` after the start folds over it, even with the start-up one
/// lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_mode_change_folds_over_the_start() {
    let holly = engine();
    let root = SessionId::new("root");
    let mut rec = Recorder::new(&holly, &[&root]);
    spawn_in(&holly, &mut rec, &root, None, Some("plan")).await;
    set_mode(&holly, &mut rec, &root, "research").await;
    hibernate(&holly, &mut rec, &root).await;
    let first = rec
        .log
        .iter()
        .position(|(_, ev)| matches!(ev, OutEvent::ModeChanged { .. }))
        .expect("the start-up record");
    let mut log = rec.log;
    log.remove(first);

    let holly = engine();
    let mut sub = holly.subscribe();
    holly.resume(root.clone(), log).await.unwrap();
    assert_eq!(start_of(&mut sub, &root).await, "research");
}

/// ADR-0246 still clamps a child resumed by id, with the ancestor's mode read
/// from its own last start: the root narrowed to `research` after its `build`
/// child hibernated and was resumed (re-announcing its start in `research`);
/// with every `ModeChanged` lost, the child still takes `research`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_resumed_by_id_is_clamped_to_its_roots_last_start() {
    let holly = engine();
    let (root, kid) = (SessionId::new("root"), SessionId::new("kid"));
    let mut rec = Recorder::new(&holly, &[&root, &kid]);
    spawn_in(&holly, &mut rec, &root, None, None).await;
    spawn_in(&holly, &mut rec, &kid, Some(&root), None).await;
    hibernate(&holly, &mut rec, &kid).await;
    set_mode(&holly, &mut rec, &root, "research").await;
    hibernate(&holly, &mut rec, &root).await;
    holly.resume(root.clone(), rec.log.clone()).await.unwrap();
    let restarted = rec
        .until(|ev| matches!(ev, OutEvent::SessionStarted { session, .. } if session == &root))
        .await;
    assert!(matches!(restarted, OutEvent::SessionStarted { mode, .. } if mode == "research"));
    hibernate(&holly, &mut rec, &root).await;
    let log = without_mode_changes(rec.log);

    let holly = engine();
    let mut sub = holly.subscribe();
    holly.resume(kid.clone(), log).await.unwrap();
    assert_eq!(start_of(&mut sub, &kid).await, "research");
}

/// A fork, a compaction successor and a copy each announce the mode they
/// start in — the source's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_a_successor_and_a_copy_carry_the_mode() {
    let holly = engine();
    let root = SessionId::new("root");
    let mut rec = Recorder::new(&holly, &[&root]);
    spawn_in(&holly, &mut rec, &root, None, Some("plan")).await;
    let log = rec.log.clone();

    let mut sub = holly.subscribe();
    let fork = InMsg::ForkSession {
        session: root.clone(),
        at_turn: None,
    };
    holly.send(fork).await.unwrap();
    let (forked, mode) = next_start(&mut sub, |s, _| s != &root).await;
    assert_eq!(mode, "plan", "the fork `{forked}`");

    let compact = InMsg::Compact {
        session: root.clone(),
        system_prompt: None,
        instructions: None,
        kept: None,
    };
    holly.send(compact).await.unwrap();
    let (successor, mode) = next_start(&mut sub, |_, p| p == Some(&root)).await;
    assert_eq!(mode, "plan", "the successor `{successor}`");

    let holly = engine();
    let mut sub = holly.subscribe();
    let copy = SessionId::new("copy");
    holly
        .resume_copy(copy.clone(), without_mode_changes(log))
        .await
        .unwrap();
    assert_eq!(start_of(&mut sub, &copy).await, "plan");
}

/// A non-empty log with no `SessionStarted` (its start row lost, or the
/// process died before writing it) is refused — resumed and copied alike — rather than
/// folded under the default agent and mode (#1027); an empty log still
/// starts a blank session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_log_that_starts_nobody_is_refused_unless_empty() {
    let holly = engine();
    let root = SessionId::new("root");
    let mut rec = Recorder::new(&holly, &[&root]);
    spawn_in(&holly, &mut rec, &root, None, Some("plan")).await;
    hibernate(&holly, &mut rec, &root).await;
    let startless: Records = rec
        .log
        .into_iter()
        .filter(|(_, ev)| !matches!(ev, OutEvent::SessionStarted { .. }))
        .collect();

    let holly = engine();
    let mut sub = holly.subscribe();
    holly.resume(root.clone(), startless.clone()).await.unwrap();
    let text = error_text(recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await);
    assert!(text.contains("records no start"), "{text}");
    assert!(!holly.is_live(&root));
    let copy = SessionId::new("copy");
    holly.resume_copy(copy.clone(), startless).await.unwrap();
    let text = error_text(recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await);
    assert!(text.contains("records no start"), "{text}");
    assert!(!holly.is_live(&copy));

    let blank = SessionId::new("blank");
    holly.resume(blank.clone(), Records::new()).await.unwrap();
    assert_eq!(start_of(&mut sub, &blank).await, "build");
}

/// A root log that lost only the root's own start, but still starts its
/// child, is the root's log missing its start: refused as such, not as a
/// foreign log (#1027).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_root_that_lost_its_own_start_is_refused_as_startless() {
    let holly = engine();
    let (root, kid) = (SessionId::new("root"), SessionId::new("kid"));
    let mut rec = Recorder::new(&holly, &[&root, &kid]);
    spawn_in(&holly, &mut rec, &root, None, Some("plan")).await;
    spawn_in(&holly, &mut rec, &kid, Some(&root), None).await;
    hibernate(&holly, &mut rec, &kid).await;
    hibernate(&holly, &mut rec, &root).await;
    let log: Records = rec
        .log
        .into_iter()
        .filter(
            |(_, ev)| !matches!(ev, OutEvent::SessionStarted { session, .. } if *session == root),
        )
        .collect();

    let holly = engine();
    let mut sub = holly.subscribe();
    holly.resume(root.clone(), log).await.unwrap();
    let text = error_text(recv_until(&mut sub, |e| matches!(e, OutEvent::Error { .. })).await);
    assert!(text.contains("records no start"), "{text}");
    assert!(!holly.is_live(&root));
}
