//! End-to-end flows through the sink: a fork opens its own conversation, a
//! fresh process resumes into the same one, and a crash between a session
//! file's write and its journal entry still resumes complete.

use super::*;
use crate::session_store::test_support::{moved, out, prompt, prompts, sid, started};
use entanglement_core::InMsg;
use std::fs::OpenOptions;
use std::io::Write;

fn store() -> (tempfile::TempDir, SessionStore) {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::at(temp.path());
    (temp, store)
}

fn in_file(store: &SessionStore, session: &str, pred: impl Fn(&LogPayload) -> bool) -> bool {
    store
        .read(&sid(session))
        .unwrap()
        .iter()
        .any(|r| pred(&r.payload))
}

/// Rule 4: the fork is a new conversation; its `SessionForked` is in its
/// own file, the source's inbound `ForkSession` stays in the source's.
#[test]
fn a_fork_opens_its_own_conversation() {
    let (_t, store) = store();
    let (p, f) = (sid("p"), sid("f"));
    let fork = LogRecord::new(
        p.clone(),
        LogPayload::In(InMsg::ForkSession {
            session: p.clone(),
            at_turn: None,
        }),
    );
    let forked = out(
        "f",
        OutEvent::SessionForked {
            session: f.clone(),
            seq: 1,
            forked_from: p.clone(),
            at_turn: None,
            context: Vec::new(),
        },
    );
    for (root, r) in [
        (&p, started("p", None, None)),
        (&p, prompt("p", "hi")),
        (&p, fork),
        (&f, started("f", None, None)),
        (&f, forked),
    ] {
        store.sink_append(root, &r).unwrap();
    }
    assert_eq!(store.conversation_of(&f).unwrap(), Some(f.clone()));
    assert_eq!(store.conversation_of(&p).unwrap(), Some(p.clone()));
    let is_forked = |p: &LogPayload| matches!(p, LogPayload::Out(OutEvent::SessionForked { .. }));
    let is_fork = |p: &LogPayload| matches!(p, LogPayload::In(InMsg::ForkSession { .. }));
    assert!(in_file(&store, "f", is_forked));
    assert!(!in_file(&store, "p", is_forked));
    assert!(in_file(&store, "p", is_fork));
    assert!(!in_file(&store, "f", is_fork));
    store.close_writers([&p, &f]);
}

/// A fresh process (a new store over the same dir) resumes `p`: the
/// repeated `SessionStarted`s place by rule 1 into the existing
/// conversation, and `c` continues past the first process's.
#[test]
fn a_resume_in_a_fresh_process_writes_into_the_same_conversation() {
    let (temp, first) = store();
    let p = sid("p");
    for r in [
        started("p", None, None),
        prompt("p", "one"),
        started("k", Some("p"), None),
    ] {
        first.sink_append(&p, &r).unwrap();
    }
    first.close_writers([&p]);

    let second = SessionStore::at(temp.path());
    let (head, records, _) = second.load_for_resume(&p, |_| true).unwrap();
    assert_eq!(head, p);
    assert_eq!(prompts(&records), ["one"]);
    for r in [
        started("p", None, None),
        started("k", Some("p"), None),
        prompt("p", "two"),
    ] {
        second.sink_append(&p, &r).unwrap();
    }
    second.close_writers([&p]);
    let layout = second.layout().unwrap();
    assert_eq!(layout.conversations().unwrap(), std::slice::from_ref(&p));
    let lines = second.read_lines(&p).unwrap();
    let cs: Vec<u64> = lines.iter().map(|l| l.c).collect();
    assert_eq!(cs, (1..=6).collect::<Vec<_>>());
    let (_, records, _) = second.load_for_resume(&p, |_| true).unwrap();
    assert_eq!(prompts(&records), ["one", "two"]);
}

/// The writer died after its last session-file writes and before their
/// journal entries: the journal lacks the successor's start and the moves,
/// and `.dirty` is left behind. Resume still finds the head and every
/// record, from the files' tails.
#[test]
fn a_crash_before_the_journal_entry_still_resumes_complete() {
    let (_t, store) = store();
    let p = sid("p");
    for r in [
        started("p", None, None),
        prompt("p", "p-1"),
        started("k", Some("p"), None),
    ] {
        store.sink_append(&p, &r).unwrap();
    }
    let layout = store.layout().unwrap();
    let journal = layout.journal(&p).unwrap();
    let before = std::fs::read(&journal).unwrap();
    for r in [
        started("s", None, Some("p")),
        moved("k", "s"),
        prompt("s", "s-1"),
    ] {
        store.sink_append(&p, &r).unwrap();
    }
    // The crash: the writer vanishes without its clean close, and the
    // journal entries of the last writes never landed.
    let writer = store.conversations().writers.remove(&p).unwrap();
    writer.crash();
    std::fs::write(&journal, before).unwrap();
    let dirty = layout.dirty_marker(&p).unwrap();
    assert!(dirty.exists());

    let (head, records, _) = store.load_for_resume(&p, |_| true).unwrap();
    assert_eq!(head, sid("s"));
    assert_eq!(prompts(&records), ["p-1", "s-1"]);
    // Without the marker the journal is trusted, and its catch-up past its
    // last `c` finds the same.
    std::fs::remove_file(&dirty).unwrap();
    let (head, records, _) = store.load_for_resume(&p, |_| true).unwrap();
    assert_eq!(head, sid("s"));
    assert_eq!(prompts(&records), ["p-1", "s-1"]);
}

/// A dead writer's last write to one file was lost while a later one
/// reached another: resume replays only the contiguous `c` prefix — what
/// the next writer's cut leaves.
#[test]
fn a_dead_writers_hole_cuts_the_replay_at_the_first_missing_c() {
    let (_t, store) = store();
    let p = sid("p");
    for r in [
        started("p", None, None),
        prompt("p", "p-1"),
        started("k", Some("p"), None),
        prompt("k", "k-1"),
        prompt("p", "p-2"),
    ] {
        store.sink_append(&p, &r).unwrap();
    }
    store.close_writers([&p]);
    let kid = store.session_file(&sid("k")).unwrap();
    let text = std::fs::read_to_string(&kid).unwrap();
    let first = text.lines().next().unwrap();
    std::fs::write(&kid, format!("{first}\n")).unwrap();
    let (_, records, _) = store.load_for_resume(&p, |_| true).unwrap();
    assert_eq!(prompts(&records), ["p-1", "p-2"], "clean: no cut");

    let dirty = store.layout().unwrap().dirty_marker(&p).unwrap();
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&dirty)
        .and_then(|mut f| f.write_all(b""))
        .unwrap();
    let (_, records, _) = store.load_for_resume(&p, |_| true).unwrap();
    assert_eq!(prompts(&records), ["p-1"], "c=4 lost: c=5 is cut too");
}
