use super::*;
use crate::session_store::line::read_file;
use crate::session_store::lock::Locked;
use crate::session_store::test_support::{gap, moved, prompt, prompts, sid, started};
use std::fs::File;

fn store() -> (tempfile::TempDir, SessionStore) {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::at(temp.path());
    (temp, store)
}

fn cs(store: &SessionStore, session: &str) -> Vec<u64> {
    let path = store.session_file(&sid(session)).unwrap();
    read_file(&path).unwrap().iter().map(|l| l.c).collect()
}

#[test]
fn rows_before_a_start_are_held_then_written_ahead_of_it() {
    let (_t, store) = store();
    let r = sid("r");
    let held = store.sink_append(&r, &prompt("r", "first")).unwrap();
    assert_eq!(held, SinkWrite::default(), "held, nothing written");
    assert!(store.session_file(&r).is_err());
    let write = store.sink_append(&r, &started("r", None, None)).unwrap();
    assert_eq!(write.conv, Some(r.clone()));
    let records = store.read(&r).unwrap();
    assert_eq!(prompts(&records), ["first"]);
    assert!(matches!(
        records[1].payload,
        LogPayload::Out(OutEvent::SessionStarted { .. })
    ));
    assert_eq!(cs(&store, "r"), [1, 2], "`c` taken at write time");
    store.close_writers([&r]);
}

#[test]
fn rows_dropped_from_the_hold_leave_a_gap_in_the_session_file() {
    let (_t, store) = store();
    let r = sid("r");
    for n in 0..=super::super::locate::HELD_CAP {
        store
            .sink_append(&r, &prompt("r", &format!("p{n}")))
            .unwrap();
    }
    store.sink_append(&r, &started("r", None, None)).unwrap();
    let records = store.read(&r).unwrap();
    assert!(
        matches!(records[0].payload, LogPayload::Gap { dropped: 1 }),
        "{:?}",
        records[0]
    );
    assert_eq!(prompts(&records).first().map(String::as_str), Some("p1"));
    store.close_writers([&r]);
}

#[test]
fn adopted_pointers_are_dropped() {
    let (_t, store) = store();
    let r = sid("r");
    store.append(&r, &started("r", None, None)).unwrap();
    let pointer = LogRecord::new(sid("k"), LogPayload::Adopted { from: sid("old") });
    assert_eq!(
        store.sink_append(&r, &pointer).unwrap(),
        SinkWrite::default()
    );
    assert_eq!(store.read_conversation(&r).unwrap().len(), 1);
}

#[test]
fn a_tap_gap_fans_out_to_every_file_this_process_wrote() {
    let (_t, store) = store();
    let p = sid("p");
    for r in [
        started("p", None, None),
        started("k", Some("p"), None),
        started("s", None, Some("p")),
        moved("k", "s"),
    ] {
        store.sink_append(&p, &r).unwrap();
    }
    // The tap routes its gap to a root, under that root's id.
    store.sink_append(&sid("s"), &gap("s", 4)).unwrap();
    for s in ["p", "k", "s"] {
        let records = store.read(&sid(s)).unwrap();
        let last = records.last().unwrap();
        assert_eq!(last.session, sid(s), "the line names its file's session");
        assert!(
            matches!(last.payload, LogPayload::Gap { dropped: 4 }),
            "{s}"
        );
    }
    store.close_writers([&p]);
    let err = store.load_for_resume(&p, |_| true).unwrap_err();
    assert!(format!("{err:#}").contains("dropped"), "{err:#}");
}

#[test]
fn rows_of_a_session_go_to_the_conversation_it_started_in() {
    let (_t, store) = store();
    let (p, s) = (sid("p"), sid("s"));
    store.append(&p, &started("p", None, None)).unwrap();
    store.append(&p, &started("k", Some("p"), None)).unwrap();
    // A successor joins its predecessor's conversation, even routed under
    // its own id; a sub-agent's row before its start follows the tap root.
    store.append(&s, &started("s", None, Some("p"))).unwrap();
    store.append(&s, &prompt("j", "early")).unwrap();
    store.append(&s, &started("j", Some("s"), None)).unwrap();
    for id in ["k", "s", "j"] {
        assert_eq!(store.conversation_of(&sid(id)).unwrap(), Some(p.clone()));
    }
    assert!(!store.layout().unwrap().conv_dir(&s).unwrap().exists());
    assert_eq!(prompts(&store.read(&sid("j")).unwrap()), ["early"]);
}

#[test]
fn a_conversation_locked_elsewhere_fails_the_write() {
    let (_t, store) = store();
    let r = sid("r");
    store.append(&r, &started("r", None, None)).unwrap();
    let lock = store.layout().unwrap().lock_file(&r).unwrap();
    let mut other = fd_lock::RwLock::new(File::open(&lock).unwrap());
    let guard = other.try_write().unwrap();
    let err = store.sink_append(&r, &prompt("r", "x")).unwrap_err();
    assert!(
        err.downcast_ref::<Locked>().is_some_and(|l| !l.here),
        "{err:#}"
    );
    drop(guard);
    store.append(&r, &prompt("r", "x")).unwrap();
}

#[test]
fn closing_a_writer_marks_the_conversation_clean() {
    let (_t, store) = store();
    let r = sid("r");
    let layout = store.layout().unwrap();
    let write = store.sink_append(&r, &started("r", None, None)).unwrap();
    assert!(write.opened);
    assert!(layout.dirty_marker(&r).unwrap().exists(), "open: dirty");
    store.close_writers([&r]);
    assert!(!layout.dirty_marker(&r).unwrap().exists(), "closed: clean");
    assert!(store.conversations().writers.is_empty());
}
