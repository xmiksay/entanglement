use super::*;
use crate::session_store::test_support::{gap, moved, prompt, prompts, sid, started};
use std::fs::File;

/// Conversation `p`: root `p` with sub-agents `a` (ended under `p`) and `k`,
/// compacted into `s1` (taking `k` along), then into `s2`; `k`'s and the
/// roots' prompts interleave so only `c` orders the merged stream.
fn compacted_conversation(store: &SessionStore) {
    let p = sid("p");
    for r in [
        started("p", None, None),
        prompt("p", "p-1"),
        started("a", Some("p"), None),
        prompt("a", "a-1"),
        started("k", Some("p"), None),
        prompt("k", "k-1"),
        started("s1", None, Some("p")),
        moved("k", "s1"),
        prompt("s1", "s1-1"),
        prompt("k", "k-2"),
        started("s2", None, Some("s1")),
        moved("k", "s2"),
        prompt("s2", "s2-1"),
    ] {
        store.append(&p, &r).unwrap();
    }
}

fn store() -> (tempfile::TempDir, SessionStore) {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::at(temp.path());
    (temp, store)
}

#[test]
fn the_conversation_id_and_the_head_both_resume_the_head() {
    let (_t, store) = store();
    compacted_conversation(&store);
    for id in ["p", "s2"] {
        let (head, records, _) = store.load_for_resume(&sid(id), |_| true).unwrap();
        assert_eq!(head, sid("s2"), "{id}");
        // Every session of the set, merged in tap order.
        assert_eq!(
            prompts(&records),
            ["p-1", "a-1", "k-1", "s1-1", "k-2", "s2-1"],
            "{id}"
        );
    }
}

#[test]
fn a_compacted_away_root_names_the_head() {
    let (_t, store) = store();
    compacted_conversation(&store);
    let err = store.load_for_resume(&sid("s1"), |_| true).unwrap_err();
    assert!(
        format!("{err:#}").contains("compacted into `s2`"),
        "{err:#}"
    );
}

#[test]
fn a_sub_agent_is_refused_naming_its_conversation() {
    let (_t, store) = store();
    compacted_conversation(&store);
    let err = store.load_for_resume(&sid("k"), |_| true).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("sub-agent of conversation `p`"), "{msg}");
    assert!(msg.contains("resume `s2`"), "{msg}");
}

#[test]
fn a_gap_in_any_file_of_the_set_refuses_naming_it() {
    let (_t, store) = store();
    compacted_conversation(&store);
    // Another process (no file written there yet): the gap lands in the
    // routed file only, not fanned out over this process's.
    let other = SessionStore::at(store.dir().unwrap());
    other.append(&sid("p"), &gap("a", 3)).unwrap();
    let err = store.load_for_resume(&sid("p"), |_| true).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("a.jsonl") && msg.contains("3 record(s)"),
        "{msg}"
    );
}

#[test]
fn interior_corruption_refuses_naming_the_file() {
    let (_t, store) = store();
    compacted_conversation(&store);
    let path = store.session_file(&sid("k")).unwrap();
    let mut bytes = b"{not json}\n".to_vec();
    bytes.extend(std::fs::read(&path).unwrap());
    std::fs::write(&path, bytes).unwrap();
    let err = store.load_for_resume(&sid("p"), |_| true).unwrap_err();
    assert!(format!("{err:#}").contains("k.jsonl"), "{err:#}");
}

#[test]
fn a_conversation_open_in_another_process_is_refused() {
    let (_t, store) = store();
    compacted_conversation(&store);
    let lock = store
        .require_layout()
        .unwrap()
        .lock_file(&sid("p"))
        .unwrap();
    // Another process: an flock this process's registry does not know.
    let mut other = fd_lock::RwLock::new(File::open(&lock).unwrap());
    let guard = other.try_write().unwrap();
    let err = store.load_for_resume(&sid("s2"), |_| true).unwrap_err();
    assert!(format!("{err:#}").contains("another skutter"), "{err:#}");
    drop(guard);
    assert!(store.load_for_resume(&sid("s2"), |_| true).is_ok());
}

#[test]
fn unknown_and_pre_0_9_ids_say_which() {
    let (temp, store) = store();
    let err = store.load_for_resume(&sid("nope"), |_| true).unwrap_err();
    assert!(format!("{err:#}").contains("no session log"), "{err:#}");
    std::fs::write(temp.path().join("old.jsonl"), "{}\n").unwrap();
    let err = store.load_for_resume(&sid("old"), |_| true).unwrap_err();
    assert!(format!("{err:#}").contains("pre-0.9"), "{err:#}");
    assert!(temp.path().join("old.jsonl").exists(), "left untouched");
}

#[test]
fn a_lost_journal_is_folded_from_the_files() {
    let (_t, store) = store();
    compacted_conversation(&store);
    let journal = store.require_layout().unwrap().journal(&sid("p")).unwrap();
    std::fs::remove_file(journal).unwrap();
    let (head, records, _) = store.load_for_resume(&sid("p"), |_| true).unwrap();
    assert_eq!(head, sid("s2"));
    assert_eq!(prompts(&records).len(), 6);
}
