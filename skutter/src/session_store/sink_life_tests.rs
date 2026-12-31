//! The sink's writer lifetime (B1/B2 of the #1106 review): a conversation's
//! writer closes once its last live session ends and reopens on the next
//! record; a conversation removed meanwhile is never re-created.

use super::*;
use crate::session_store::lock::{lock_holder, Holder};
use crate::session_store::test_support::{ended, gap, prompt, sid, started};

fn store() -> (tempfile::TempDir, SessionStore) {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::at(temp.path());
    (temp, store)
}

fn open(store: &SessionStore, conv: &str) -> bool {
    store.conversations().writers.contains_key(&sid(conv))
}

#[test]
fn the_writer_closes_when_its_last_live_session_ends() {
    let (_t, store) = store();
    let (p, layout) = (sid("p"), store.layout().unwrap());
    for r in [started("p", None, None), started("k", Some("p"), None)] {
        store.sink_append(&p, &r).unwrap();
    }
    store.sink_append(&p, &ended("k")).unwrap();
    assert!(open(&store, "p"), "p is still live");
    store.sink_append(&p, &ended("p")).unwrap();
    assert!(!open(&store, "p"), "nothing live: closed");
    assert!(!layout.dirty_marker(&p).unwrap().exists());
    assert_eq!(
        lock_holder(&layout.lock_file(&p).unwrap()).unwrap(),
        Holder::Nobody
    );
}

#[test]
fn a_record_after_the_close_reopens_and_continues_the_count() {
    let (_t, store) = store();
    let p = sid("p");
    for r in [started("p", None, None), ended("p")] {
        store.sink_append(&p, &r).unwrap();
    }
    assert!(!open(&store, "p"));
    let write = store.sink_append(&p, &prompt("p", "late")).unwrap();
    assert!(write.opened, "reopened");
    let cs: Vec<u64> = super::super::line::read_file(&store.session_file(&p).unwrap())
        .unwrap()
        .iter()
        .map(|l| l.c)
        .collect();
    assert_eq!(cs, [1, 2, 3]);
    store.close_writers([&p]);
}

#[test]
fn an_ended_conversation_deletes_in_the_same_process() {
    let (_t, store) = store();
    let p = sid("p");
    for r in [started("p", None, None), prompt("p", "hi"), ended("p")] {
        store.sink_append(&p, &r).unwrap();
    }
    store.delete(&p).expect("no writer left open");
    assert!(!store.layout().unwrap().conv_dir(&p).unwrap().exists());
}

/// Another skutter pruned the conversation while this one had it closed:
/// a late record is an error (the tap's degraded path), never a fresh
/// journal-less directory holding only what follows.
#[test]
fn a_conversation_removed_while_closed_is_not_recreated() {
    let (_t, store) = store();
    let p = sid("p");
    for r in [started("p", None, None), ended("p")] {
        store.sink_append(&p, &r).unwrap();
    }
    let dir = store.layout().unwrap().conv_dir(&p).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let err = store.sink_append(&p, &prompt("p", "late")).unwrap_err();
    assert!(format!("{err:#}").contains("no longer on disk"), "{err:#}");
    assert!(!dir.exists());
}

/// The tap writes one `Gap` per root; a root and its successor in one
/// conversation would fan the same lines out twice.
#[test]
fn back_to_back_tap_gaps_fan_out_once() {
    let (_t, store) = store();
    let p = sid("p");
    for r in [started("p", None, None), started("s", None, Some("p"))] {
        store.sink_append(&p, &r).unwrap();
    }
    store.sink_append(&p, &gap("p", 2)).unwrap();
    store.sink_append(&sid("s"), &gap("s", 3)).unwrap();
    for s in ["p", "s"] {
        let gaps = store
            .read(&sid(s))
            .unwrap()
            .iter()
            .filter(|r| matches!(r.payload, LogPayload::Gap { .. }))
            .count();
        assert_eq!(gaps, 1, "{s}");
    }
    store.close_writers([&p]);
}
