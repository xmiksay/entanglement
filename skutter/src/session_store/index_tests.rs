use super::*;
use crate::session_store::journal::header;
use crate::session_store::line::encode;
use entanglement_core::{InMsg, OutEvent};
use entanglement_runtime::session_store::{LogPayload, LogRecord};

fn sid(s: &str) -> SessionId {
    SessionId::new(s)
}

fn started(c: u64, s: &str, parent: Option<&str>, pred: Option<&str>, root: bool) -> Entry {
    Entry::Started {
        c,
        ts: 1000 + c,
        session: sid(s),
        parent: parent.map(sid),
        predecessor: pred.map(sid),
        root,
    }
}

fn moved(c: u64, s: &str, parent: &str) -> Entry {
    Entry::Moved {
        c,
        session: sid(s),
        parent: sid(parent),
    }
}

fn index(entries: &[Entry]) -> Index {
    let mut all = vec![header(&sid("r1"), 0)];
    all.extend_from_slice(entries);
    Index::from_entries(&sid("r1"), &all).unwrap()
}

/// r1 ─ compacted into ─ r2; sub-agent k started under r1, moved to r2;
/// j under k.
fn compacted() -> Vec<Entry> {
    vec![
        started(1, "r1", None, None, true),
        started(3, "k", Some("r1"), None, false),
        started(5, "j", Some("k"), None, false),
        started(8, "r2", None, Some("r1"), true),
        moved(9, "k", "r2"),
    ]
}

#[test]
fn head_is_the_root_no_successor_names() {
    let ix = index(&compacted());
    assert_eq!(ix.head(), Some(sid("r2")));
    assert!(ix.is_compacted_away(&sid("r1")));
    assert!(!ix.is_compacted_away(&sid("r2")));
    assert!(
        !ix.is_compacted_away(&sid("k")),
        "only roots are compacted away"
    );
    assert_eq!(ix.successor(&sid("r1")), Some(sid("r2")));
    assert_eq!(ix.last_c, 9);
}

#[test]
fn latest_edge_wins_by_c_whatever_the_fold_order() {
    let mut entries = compacted();
    let in_order = index(&entries);
    entries.reverse();
    let reversed = index(&entries);
    // A resume's later `started` of r2, and r1's start folded last.
    entries.push(started(12, "r2", None, None, true));
    entries.rotate_left(1);
    let shuffled = index(&entries);
    for ix in [in_order, reversed, shuffled] {
        assert_eq!(ix.parent(&sid("k")), Some(&sid("r2")));
        assert_eq!(ix.children(&sid("r2")), [sid("k")]);
        assert!(ix.children(&sid("r1")).is_empty());
        assert_eq!(ix.head(), Some(sid("r2")));
        assert_eq!(ix.sessions(), [sid("r1"), sid("k"), sid("j"), sid("r2")]);
        assert_eq!(ix.started_ts(&sid("k")), Some(1003), "lowest-c start");
        assert_eq!(ix.started_ts(&sid("r2")), Some(1008));
        assert_eq!(ix.successor(&sid("r1")), Some(sid("r2")), "its predecessor");
        assert_eq!(ix.parent_c(&sid("k")), Some(9), "the move's c");
        assert_eq!(ix.parent_c(&sid("j")), Some(5), "its start's c");
    }
}

#[test]
fn a_moved_folded_first_pins_nothing() {
    let ix = index(&[
        moved(9, "k", "r2"),
        started(8, "r2", None, Some("r1"), true),
        started(3, "k", Some("r1"), None, false),
        started(1, "r1", None, None, true),
    ]);
    assert_eq!(ix.started_ts(&sid("k")), Some(1003));
    assert_eq!(ix.sessions(), [sid("r1"), sid("k"), sid("r2")]);
    assert_eq!(ix.head(), Some(sid("r2")));
    // Only a `moved` so far: no start time, ordered last.
    let only_moved = index(&[started(1, "r1", None, None, true), moved(2, "x", "r1")]);
    assert_eq!(only_moved.started_ts(&sid("x")), None);
    assert_eq!(only_moved.sessions(), [sid("r1"), sid("x")]);
}

#[test]
fn a_repeated_start_is_idempotent() {
    let mut entries = compacted();
    // `k` resumed later: same parent as its latest edge, no new structure.
    entries.push(started(12, "k", Some("r2"), None, false));
    entries.push(started(13, "r2", None, None, true));
    let ix = index(&entries);
    assert_eq!(ix.sessions(), [sid("r1"), sid("k"), sid("j"), sid("r2")]);
    assert_eq!(ix.started_ts(&sid("k")), Some(1003), "first start kept");
    assert_eq!(ix.head(), Some(sid("r2")));
    assert!(ix.is_compacted_away(&sid("r1")), "predecessor kept");
}

/// A resume re-announces a sub-agent under the parent it already had: not
/// a join — `parent_c` stays at the move that brought it there, whatever
/// the fold order. A start under another parent is one.
#[test]
fn a_restart_under_the_same_parent_keeps_the_join() {
    let mut entries = compacted();
    entries.push(started(12, "k", Some("r2"), None, false));
    let mut reversed = entries.clone();
    reversed.reverse();
    for ix in [index(&entries), index(&reversed)] {
        assert_eq!(ix.parent(&sid("k")), Some(&sid("r2")));
        assert_eq!(ix.parent_c(&sid("k")), Some(9), "joined at the move");
    }
    entries.push(moved(14, "k", "r1"));
    entries.push(started(16, "k", Some("r2"), None, false));
    assert_eq!(index(&entries).parent_c(&sid("k")), Some(16), "rejoined");
}

#[test]
fn subtree_follows_latest_edges() {
    let ix = index(&compacted());
    assert_eq!(
        ix.subtree(&sid("r2")),
        [sid("r1"), sid("k"), sid("j"), sid("r2")]
    );
    assert_eq!(ix.subtree(&sid("r1")), [sid("r1")]);
    assert_eq!(ix.subtree(&sid("k")), [sid("k"), sid("j")]);
}

/// The head's sub-tree keeps its compacted-away predecessors and what never
/// moved off them — a sub-agent that ended before the compaction, and a
/// compacted sub-agent's own predecessor — as the old root file did.
#[test]
fn subtree_of_the_head_keeps_compacted_away_predecessors() {
    let mut entries = compacted();
    entries.extend([
        started(2, "dead", Some("r1"), None, false),
        started(4, "k1", Some("k"), None, false),
        started(6, "k2", Some("k"), Some("k1"), false),
    ]);
    let ix = index(&entries);
    let tree = ix.subtree(&sid("r2"));
    for s in ["r1", "dead", "k", "k1", "k2", "j", "r2"] {
        assert!(tree.contains(&sid(s)), "{s} missing from {tree:?}");
    }
    assert_eq!(tree.len(), 7);
    assert!(
        !ix.subtree(&sid("r1")).contains(&sid("r2")),
        "a predecessor's tree has no successor"
    );
}

#[test]
fn a_cycle_does_not_loop() {
    let ix = index(&[
        started(1, "r1", None, None, true),
        started(2, "a", Some("r1"), None, false),
        started(3, "b", Some("a"), None, false),
        moved(4, "a", "b"),
    ]);
    assert_eq!(ix.subtree(&sid("a")), [sid("a"), sid("b")]);
}

#[test]
fn gaps_names_and_fork_source_are_kept() {
    let mut entries = compacted();
    entries.extend([
        Entry::Named {
            c: 2,
            session: sid("r1"),
            name: "old".into(),
        },
        Entry::Named {
            c: 10,
            session: sid("r2"),
            name: "new".into(),
        },
        Entry::Named {
            c: 11,
            session: sid("k"),
            name: "a sub-agent's own name".into(),
        },
        Entry::Gap {
            c: 14,
            dropped: 3,
            sessions: vec![sid("r2"), sid("k")],
        },
        Entry::ForkedFrom {
            c: 15,
            session: sid("r1"),
            from: sid("elsewhere"),
        },
    ]);
    let ix = index(&entries);
    assert_eq!(ix.name(), Some("new"), "a later sub-agent name is its own");
    assert_eq!(ix.gaps(), [sid("k"), sid("r2")]);
    assert_eq!(ix.forked_from(), Some(&sid("elsewhere")));
}

#[test]
fn a_header_for_another_conversation_is_refused() {
    let entries = [header(&sid("other"), 0)];
    assert!(Index::from_entries(&sid("r1"), &entries).is_err());
}

#[test]
fn lines_after_finds_unindexed_tails_across_files() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let sessions = crate::session_store::layout::sessions_dir(dir);
    std::fs::create_dir(&sessions).unwrap();
    let write = |name: &str, cs: &[u64]| {
        let mut body = Vec::new();
        for &c in cs {
            let rec = LogRecord::new(
                sid(name),
                LogPayload::In(InMsg::prompt(sid(name), format!("p{c}"))),
            );
            body.extend(encode(c, &rec).unwrap());
        }
        std::fs::write(sessions.join(format!("{name}.jsonl")), body).unwrap();
    };
    write("r", &[1, 2, 5, 7]);
    write("k", &[3, 4, 6]);
    std::fs::write(dir.join("journal.jsonl"), "not read\n").unwrap();
    // Prompts are not structural: none is decoded, the top `c` still read.
    let tail = lines_after(dir, 4).unwrap();
    assert!(tail.lines.is_empty());
    assert_eq!(tail.top, 7);
    assert_eq!(lines_after(dir, 7).unwrap().top, 0);

    // A `started` past the mark is an entry the journal is missing.
    let start = LogRecord::new(
        sid("n"),
        LogPayload::Out(OutEvent::SessionStarted {
            session: sid("n"),
            parent: Some(sid("r")),
            predecessor: None,
            agent: "general".into(),
            mode: "build".into(),
            model: None,
            root: false,
            ts: 1,
            user: None,
        }),
    );
    std::fs::write(sessions.join("n.jsonl"), encode(8, &start).unwrap()).unwrap();
    let missing: Vec<_> = lines_after(dir, 7)
        .unwrap()
        .lines
        .iter()
        .filter_map(Entry::for_line)
        .collect();
    assert!(matches!(missing.as_slice(), [Entry::Started { c: 8, .. }]));
}
