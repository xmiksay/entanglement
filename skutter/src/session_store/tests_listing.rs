//! Conversation rows and the live-set delete guard (#1108).

use entanglement_core::{OutEvent, SessionId};

use super::test_support::{out, prompt, sid, started};
use super::*;

fn named(s: &str, name: &str) -> LogRecord {
    out(
        s,
        OutEvent::SessionMetaChanged {
            session: sid(s),
            name: Some(name.into()),
            action: None,
        },
    )
}

/// A conversation compacted once, with two sub-agents: one row by the head,
/// counting all four sessions and the compaction, the first root's prompt,
/// the conversation's own id and the root's name.
#[test]
fn a_row_counts_sessions_and_compactions_from_the_index() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::at(temp.path());
    let p = sid("p");
    for r in [
        started("p", None, None),
        prompt("p", "first thing\nmore"),
        started("k", Some("p"), None),
        named("p", "the work"),
        started("s", None, Some("p")),
        prompt("s", "after compaction"),
        started("k2", Some("s"), None),
    ] {
        store.append(&p, &r).unwrap();
    }
    let rows = store.list_conversations().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!((&row.id, &row.conv), (&sid("s"), &p));
    assert_eq!((row.sessions, row.compactions), (4, 1));
    assert_eq!(row.first_prompt.as_deref(), Some("first thing…"));
    assert_eq!(row.name.as_deref(), Some("the work"));
    assert_eq!(row.agent, "general");
    assert_eq!(row.forked_from, None);
    assert!(row.last_active > 0);
}

/// The listing opens the head's file and the first root's — never a
/// sub-agent's: one that does not read leaves the row intact.
#[test]
fn a_row_never_reads_sub_agent_files() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::at(temp.path());
    let p = sid("p");
    for r in [
        started("p", None, None),
        prompt("p", "hi"),
        started("k", Some("p"), None),
    ] {
        store.append(&p, &r).unwrap();
    }
    let k = store.session_file(&sid("k")).unwrap();
    let text = std::fs::read_to_string(&k).unwrap();
    std::fs::write(&k, format!("GARBAGE\n{text}")).unwrap();
    let rows = store.list_conversations().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].first_prompt.as_deref(), Some("hi"));
}

/// A fork's row names its source, from the journal's `forked_from` entry.
#[test]
fn a_forked_conversation_names_its_source() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::at(temp.path());
    let f = sid("f");
    for r in [
        started("f", None, None),
        out(
            "f",
            OutEvent::SessionForked {
                session: f.clone(),
                seq: 1,
                forked_from: sid("src"),
                at_turn: None,
                context: Vec::new(),
            },
        ),
    ] {
        store.append(&f, &r).unwrap();
    }
    let rows = store.list_conversations().unwrap();
    assert_eq!(rows[0].forked_from, Some(sid("src")));
    assert_eq!(rows[0].first_prompt, None);
}

/// A conversation with any session in the caller's live set is refused —
/// a sub-agent's liveness counts too — and nothing is removed; otherwise it
/// goes.
#[test]
fn delete_unless_live_refuses_a_conversation_with_a_live_session() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::at(temp.path());
    let p = sid("p");
    for r in [started("p", None, None), started("k", Some("p"), None)] {
        store.append(&p, &r).unwrap();
    }
    let dir = store.layout().unwrap().conv_dir(&p).unwrap();
    let err = store
        .delete_unless_live(&p, |s| *s == sid("k"))
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "conversation `p` is open in this skutter (live session `k`)"
    );
    assert!(dir.exists());
    store
        .delete_unless_live(&p, |s| *s == sid("other"))
        .unwrap();
    assert!(!dir.exists());
}

/// Neither delete nor prune ever touches the pre-0.9 layout; deleting such
/// an id names it.
#[test]
fn delete_of_a_pre_09_id_names_the_old_layout() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::at(temp.path());
    let old = temp.path().join("old.jsonl");
    std::fs::write(&old, "{}\n").unwrap();
    let err = store
        .delete(&SessionId::new("old"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("pre-0.9 log at"), "{err}");
    assert_eq!(store.prune(0).unwrap(), 0);
    assert!(old.exists());
}
