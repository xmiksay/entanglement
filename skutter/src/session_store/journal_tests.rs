use super::*;
use crate::session_store::line::encode;
use crate::session_store::lock::take_lock;
use entanglement_core::InMsg;

fn sid(s: &str) -> SessionId {
    SessionId::new(s)
}

fn started(s: &str, parent: Option<&str>, predecessor: Option<&str>, root: bool) -> OutEvent {
    OutEvent::SessionStarted {
        session: sid(s),
        parent: parent.map(sid),
        predecessor: predecessor.map(sid),
        agent: "general".into(),
        mode: "build".into(),
        model: None,
        root,
        ts: 1,
        user: None,
    }
}

fn line(c: u64, s: &str, payload: LogPayload) -> Line {
    Line {
        c,
        record: LogRecord {
            ts: 100 + c,
            session: sid(s),
            payload,
        },
    }
}

#[test]
fn the_closed_mark_round_trips_and_is_never_derived_from_a_line() {
    let closed = Entry::Closed { c: 7 };
    let text = serde_json::to_string(&closed).unwrap();
    assert_eq!(text, "{\"kind\":\"closed\",\"c\":7}");
    assert_eq!(serde_json::from_str::<Entry>(&text).unwrap(), closed);
    assert_eq!(closed.c(), Some(7));
}

#[test]
fn structural_lines_map_to_entries() {
    let l = line(
        3,
        "k",
        LogPayload::Out(started("k", Some("r"), None, false)),
    );
    assert_eq!(
        Entry::for_line(&l),
        Some(Entry::Started {
            c: 3,
            ts: 103,
            session: sid("k"),
            parent: Some(sid("r")),
            predecessor: None,
            root: false,
        })
    );
    let moved = OutEvent::ParentChanged {
        session: sid("k"),
        parent: sid("r2"),
    };
    assert_eq!(
        Entry::for_line(&line(4, "k", LogPayload::Out(moved))),
        Some(Entry::Moved {
            c: 4,
            session: sid("k"),
            parent: sid("r2")
        })
    );
    assert_eq!(
        Entry::for_line(&line(5, "k", LogPayload::Gap { dropped: 2 })),
        Some(Entry::Gap {
            c: 5,
            dropped: 2,
            sessions: vec![sid("k")]
        })
    );
    let forked = OutEvent::SessionForked {
        session: sid("f"),
        seq: 1,
        forked_from: sid("r"),
        at_turn: None,
        context: Vec::new(),
    };
    assert_eq!(
        Entry::for_line(&line(6, "f", LogPayload::Out(forked))),
        Some(Entry::ForkedFrom {
            c: 6,
            session: sid("f"),
            from: sid("r")
        })
    );
}

#[test]
fn a_meta_change_is_indexed_only_when_it_sets_a_name() {
    let named = OutEvent::SessionMetaChanged {
        session: sid("r"),
        name: Some("fix the bug".into()),
        action: None,
    };
    assert_eq!(
        Entry::for_line(&line(1, "r", LogPayload::Out(named))),
        Some(Entry::Named {
            c: 1,
            session: sid("r"),
            name: "fix the bug".into()
        })
    );
    let action_only = OutEvent::SessionMetaChanged {
        session: sid("r"),
        name: None,
        action: Some("reading".into()),
    };
    assert_eq!(
        Entry::for_line(&line(2, "r", LogPayload::Out(action_only))),
        None
    );
    let prompt = LogPayload::In(InMsg::prompt(sid("r"), "hi".to_string()));
    assert_eq!(Entry::for_line(&line(3, "r", prompt)), None);
}

#[test]
fn open_writes_the_header_once_and_read_returns_it_first() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("journal.jsonl");
    let mut j = Journal::open(&path, &sid("c"), 7).unwrap();
    j.append(&Entry::Moved {
        c: 1,
        session: sid("k"),
        parent: sid("c"),
    })
    .unwrap();
    drop(j);
    Journal::open(&path, &sid("c"), 8).unwrap();
    let entries = read(&path, &sid("c")).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0], header(&sid("c"), 7));
    assert_eq!(entries[1].c(), Some(1));
}

#[test]
fn open_cuts_a_torn_tail_and_read_tolerates_one() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("journal.jsonl");
    Journal::open(&path, &sid("c"), 1).unwrap();
    let mut body = std::fs::read(&path).unwrap();
    body.extend_from_slice(b"{\"kind\":\"mov");
    std::fs::write(&path, &body).unwrap();
    assert_eq!(
        read(&path, &sid("c")).unwrap().len(),
        1,
        "torn tail skipped"
    );
    Journal::open(&path, &sid("c"), 1).unwrap();
    assert!(std::fs::read_to_string(&path).unwrap().ends_with("}\n"));
}

#[test]
fn read_refuses_a_bad_header_and_interior_corruption() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("journal.jsonl");
    std::fs::write(
        &path,
        "{\"kind\":\"moved\",\"c\":1,\"session\":\"k\",\"parent\":\"c\"}\n",
    )
    .unwrap();
    assert!(read(&path, &sid("c")).is_err(), "no header");

    Journal::open(&temp.path().join("other.jsonl"), &sid("x"), 1).unwrap();
    assert!(read(&temp.path().join("other.jsonl"), &sid("c")).is_err());

    std::fs::write(
        &path,
        "{\"kind\":\"conversation\",\"version\":2,\"id\":\"c\",\"ts\":1}\n",
    )
    .unwrap();
    let err = read(&path, &sid("c")).unwrap_err();
    assert!(format!("{err:#}").contains("version 2"), "{err:#}");
    assert!(
        err.downcast_ref::<NewerJournal>().is_some(),
        "typed: {err:#}"
    );
    assert!(check_version(&path).is_err());
    std::fs::write(
        &path,
        "{\"kind\":\"conversation\",\"version\":0,\"id\":\"c\",\"ts\":1}\n",
    )
    .unwrap();
    let older = read(&path, &sid("c")).unwrap_err();
    assert!(
        older.downcast_ref::<NewerJournal>().is_none(),
        "older is rebuilt"
    );
    check_version(&path).unwrap();
    check_version(&temp.path().join("missing.jsonl")).unwrap();

    std::fs::remove_file(&path).unwrap();
    let mut j = Journal::open(&path, &sid("c"), 1).unwrap();
    drop(j.append(&Entry::Moved {
        c: 1,
        session: sid("k"),
        parent: sid("c"),
    }));
    let mut body = std::fs::read_to_string(&path).unwrap();
    body.insert_str(body.find('\n').unwrap() + 1, "garbage\n");
    std::fs::write(&path, body).unwrap();
    assert!(read(&path, &sid("c")).is_err(), "interior garbage");
}

#[test]
fn rebuild_regenerates_the_journal_from_session_files_in_c_order() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let sessions = crate::session_store::layout::sessions_dir(dir);
    std::fs::create_dir(&sessions).unwrap();
    let write = |name: &str, lines: Vec<Line>| {
        let mut body = Vec::new();
        for l in lines {
            body.extend(encode(l.c, &l.record).unwrap());
        }
        std::fs::write(sessions.join(format!("{name}.jsonl")), body).unwrap();
    };
    let prompt = |s: &str| LogPayload::In(InMsg::prompt(sid(s), "hi".to_string()));
    write(
        "r",
        vec![
            line(1, "r", LogPayload::Out(started("r", None, None, true))),
            line(2, "r", prompt("r")),
            line(5, "r", LogPayload::Gap { dropped: 1 }),
        ],
    );
    write(
        "k",
        vec![
            line(
                3,
                "k",
                LogPayload::Out(started("k", Some("r"), None, false)),
            ),
            line(4, "k", prompt("k")),
        ],
    );
    let path = dir.join(JOURNAL_NAME);
    let lock = take_lock(&dir.join(".lock"), &sid("r")).unwrap();
    let entries = rebuild(dir, &path, &sid("r"), 9, &lock).unwrap();
    let cs: Vec<_> = entries.iter().map(Entry::c).collect();
    assert_eq!(cs, [None, Some(1), Some(3), Some(5)]);
    assert_eq!(
        read(&path, &sid("r")).unwrap(),
        entries,
        "written as returned"
    );
    assert!(!dir.join("journal.jsonl.tmp").exists());
}

const JOURNAL_NAME: &str = crate::session_store::layout::JOURNAL;
