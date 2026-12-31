use super::*;
use crate::session_store::layout::Layout;
use crate::session_store::line::read_file;
use crate::session_store::lock::{lock_holder, Holder, Locked};
use entanglement_core::InMsg;

pub(super) fn sid(s: &str) -> SessionId {
    SessionId::new(s)
}

pub(super) fn start(s: &str, parent: Option<&str>, root: bool) -> LogRecord {
    LogRecord::new(
        sid(s),
        LogPayload::Out(OutEvent::SessionStarted {
            session: sid(s),
            parent: parent.map(sid),
            predecessor: None,
            agent: "general".into(),
            mode: "build".into(),
            model: None,
            root,
            ts: 1,
            user: None,
        }),
    )
}

pub(super) fn prompt(s: &str) -> LogRecord {
    LogRecord::new(
        sid(s),
        LogPayload::In(InMsg::prompt(sid(s), "hi".to_string())),
    )
}

pub(super) fn cs(layout: &Layout, conv: &str, s: &str) -> Vec<u64> {
    let path = layout.session_file(&sid(conv), &sid(s)).unwrap();
    read_file(&path).unwrap().iter().map(|l| l.c).collect()
}

pub(super) fn setup() -> (tempfile::TempDir, Layout) {
    let temp = tempfile::tempdir().unwrap();
    let layout = Layout::new(temp.path());
    (temp, layout)
}

#[test]
fn c_runs_across_files_and_the_journal_indexes_starts() {
    let (_t, layout) = setup();
    let mut w = ConvWriter::open(&layout, &sid("r")).unwrap();
    assert!(layout.dirty_marker(&sid("r")).unwrap().exists());
    assert_eq!(w.append(&sid("r"), &start("r", None, true)).unwrap(), 1);
    assert_eq!(w.append(&sid("r"), &prompt("r")).unwrap(), 2);
    assert_eq!(
        w.append(&sid("k"), &start("k", Some("r"), false)).unwrap(),
        3
    );
    assert_eq!(w.append(&sid("k"), &prompt("k")).unwrap(), 4);
    assert_eq!(w.index().children(&sid("r")), [sid("k")]);
    drop(w);
    assert!(!layout.dirty_marker(&sid("r")).unwrap().exists(), "clean");
    assert_eq!(cs(&layout, "r", "r"), [1, 2]);
    assert_eq!(cs(&layout, "r", "k"), [3, 4]);
    let journal = journal::read(&layout.journal(&sid("r")).unwrap(), &sid("r")).unwrap();
    let indexed: Vec<_> = journal.iter().filter_map(Entry::c).collect();
    assert_eq!(indexed, [1, 3, 4]);
    assert_eq!(journal.last(), Some(&Entry::Closed { c: 4 }), "high-water");

    // A later process carries on numbering.
    let mut w = ConvWriter::open(&layout, &sid("r")).unwrap();
    assert_eq!(w.next_c(), 5);
    assert_eq!(w.append(&sid("r"), &prompt("r")).unwrap(), 5);
}

#[test]
fn a_second_writer_is_refused_while_the_first_holds_the_lock() {
    let (_t, layout) = setup();
    let w = ConvWriter::open(&layout, &sid("r")).unwrap();
    let lock = layout.lock_file(&sid("r")).unwrap();
    assert_eq!(lock_holder(&lock).unwrap(), Holder::ThisProcess);
    let err = ConvWriter::open(&layout, &sid("r")).expect_err("locked");
    let locked = err.downcast_ref::<Locked>().expect("Locked");
    assert!(locked.here, "{err:#}");
    assert!(
        layout.dirty_marker(&sid("r")).unwrap().exists(),
        "the refused open must not clean the holder's marker"
    );
    drop(w);
    assert_eq!(lock_holder(&lock).unwrap(), Holder::Nobody);
    ConvWriter::open(&layout, &sid("r")).unwrap();
}

#[test]
fn a_failed_write_takes_no_c() {
    let (_t, layout) = setup();
    let mut w = ConvWriter::open(&layout, &sid("r")).unwrap();
    w.append(&sid("r"), &prompt("r")).unwrap();
    // A directory where the session file should be: the open fails.
    let bad = layout.session_file(&sid("r"), &sid("bad")).unwrap();
    std::fs::create_dir(&bad).unwrap();
    assert!(w.append(&sid("bad"), &prompt("bad")).is_err());
    assert_eq!(w.append(&sid("r"), &prompt("r")).unwrap(), 2, "c reused");
}

#[test]
fn a_journal_behind_its_files_is_caught_up_on_open() {
    let (_t, layout) = setup();
    let mut w = ConvWriter::open(&layout, &sid("r")).unwrap();
    w.append(&sid("r"), &start("r", None, true)).unwrap();
    w.append(&sid("k"), &start("k", Some("r"), false)).unwrap();
    w.append(&sid("k"), &prompt("k")).unwrap();
    drop(w);
    // A crash between the session-file line and its journal entry.
    let path = layout.journal(&sid("r")).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let keep: String = text.lines().take(2).map(|l| format!("{l}\n")).collect();
    std::fs::write(&path, keep).unwrap();

    let w = ConvWriter::open(&layout, &sid("r")).unwrap();
    assert_eq!(w.index().parent(&sid("k")), Some(&sid("r")));
    assert_eq!(w.next_c(), 4);
    let indexed: Vec<_> = journal::read(&path, &sid("r"))
        .unwrap()
        .iter()
        .filter_map(Entry::c)
        .collect();
    assert_eq!(indexed, [1, 2], "the missing entry is appended");
}

#[test]
fn an_unreadable_journal_is_rebuilt() {
    let (_t, layout) = setup();
    let mut w = ConvWriter::open(&layout, &sid("r")).unwrap();
    w.append(&sid("r"), &start("r", None, true)).unwrap();
    drop(w);
    let path = layout.journal(&sid("r")).unwrap();
    std::fs::write(&path, "garbage\nmore garbage\n").unwrap();
    let w = ConvWriter::open(&layout, &sid("r")).unwrap();
    assert_eq!(w.index().head(), Some(sid("r")));
    assert!(journal::read(&path, &sid("r")).is_ok());
}

/// A writer died mid-flight: `c` 5 never hit disk, so 6 (written after it
/// by the serial tap) cannot be trusted and is cut; the torn tail goes too.
#[test]
fn an_unclean_death_cuts_every_file_at_the_first_missing_c() {
    let (_t, layout) = setup();
    let conv = sid("r");
    let dir = layout.create_conv_dir(&conv).unwrap();
    let write = |s: &str, cs: &[u64], torn: bool| {
        let mut body = Vec::new();
        for &c in cs {
            let rec = if c == 1 {
                start("r", None, true)
            } else if c == 3 {
                start("k", Some("r"), false)
            } else {
                prompt(s)
            };
            body.extend(encode(c, &rec).unwrap());
        }
        if torn {
            body.extend_from_slice(b"{\"c\":7,\"ts");
        }
        std::fs::write(sessions_dir(&dir).join(format!("{s}.jsonl")), body).unwrap();
    };
    write("r", &[1, 2, 4], false);
    write("k", &[3, 6], true);
    std::fs::write(layout.dirty_marker(&conv).unwrap(), "").unwrap();

    let w = ConvWriter::open(&layout, &conv).unwrap();
    assert_eq!(cs(&layout, "r", "r"), [1, 2, 4]);
    assert_eq!(cs(&layout, "r", "k"), [3]);
    assert_eq!(w.next_c(), 5);
    assert_eq!(w.index().children(&sid("r")), [sid("k")], "journal rebuilt");
    let k = std::fs::read(layout.session_file(&conv, &sid("k")).unwrap()).unwrap();
    assert!(k.ends_with(b"\n"));
}

#[test]
fn a_clean_open_does_not_cut() {
    let (_t, layout) = setup();
    let conv = sid("r");
    let dir = layout.create_conv_dir(&conv).unwrap();
    // A hole without `.dirty` is left alone: only a dead writer's marker
    // triggers the scan (a reader refuses the hole later).
    let mut body = encode(1, &start("r", None, true)).unwrap();
    body.extend(encode(3, &prompt("r")).unwrap());
    std::fs::write(sessions_dir(&dir).join("r.jsonl"), body).unwrap();
    let w = ConvWriter::open(&layout, &conv).unwrap();
    assert_eq!(cs(&layout, "r", "r"), [1, 3]);
    assert_eq!(w.next_c(), 4);
}

#[test]
fn a_gap_fans_out_to_every_touched_file() {
    let (_t, layout) = setup();
    let mut w = ConvWriter::open(&layout, &sid("r")).unwrap();
    w.append(&sid("r"), &start("r", None, true)).unwrap();
    w.append(&sid("k"), &start("k", Some("r"), false)).unwrap();
    w.append_gap(&sid("r"), 4).unwrap();
    for (s, c) in [("k", 3), ("r", 4)] {
        let path = layout.session_file(&sid("r"), &sid(s)).unwrap();
        let last = read_file(&path).unwrap().pop().unwrap();
        assert_eq!(last.c, c);
        assert_eq!(
            last.record.session,
            sid(s),
            "the Gap names its file's session"
        );
        assert!(matches!(
            last.record.payload,
            LogPayload::Gap { dropped: 4 }
        ));
    }
    assert_eq!(w.index().gaps(), [sid("k"), sid("r")]);
    drop(w);
    let path = layout.journal(&sid("r")).unwrap();
    let entries = journal::read(&path, &sid("r")).unwrap();
    let gap_entries = entries
        .iter()
        .filter(|e| matches!(e, Entry::Gap { .. }))
        .count();
    assert_eq!(gap_entries, 1, "one entry for the fan-out");
    // The reopen's catch-up does not index the fan-out again.
    drop(ConvWriter::open(&layout, &sid("r")).unwrap());
    assert_eq!(journal::read(&path, &sid("r")).unwrap(), entries);
}

#[test]
fn open_files_are_capped_and_closed_on_end() {
    let (_t, layout) = setup();
    let mut w = ConvWriter::open(&layout, &sid("r")).unwrap();
    w.set_open_files_cap(2);
    for s in ["a", "b", "c", "a"] {
        w.append(&sid(s), &prompt(s)).unwrap();
        assert!(w.open_files() <= 2);
    }
    assert_eq!(cs(&layout, "r", "a"), [1, 4], "an evicted file reopens");
    let ended = LogRecord::new(
        sid("a"),
        LogPayload::Out(OutEvent::SessionEnded {
            session: sid("a"),
            ts: 1,
        }),
    );
    let before = w.open_files();
    w.append(&sid("a"), &ended).unwrap();
    assert_eq!(w.open_files(), before - 1, "SessionEnded closes the file");
}

#[test]
fn the_first_write_cuts_a_torn_tail() {
    let (_t, layout) = setup();
    let mut w = ConvWriter::open(&layout, &sid("r")).unwrap();
    w.append(&sid("r"), &prompt("r")).unwrap();
    drop(w);
    let path = layout.session_file(&sid("r"), &sid("r")).unwrap();
    let mut body = std::fs::read(&path).unwrap();
    body.extend_from_slice(b"{\"c\":2,");
    std::fs::write(&path, body).unwrap();
    let mut w = ConvWriter::open(&layout, &sid("r")).unwrap();
    assert_eq!(w.append(&sid("r"), &prompt("r")).unwrap(), 2);
    assert_eq!(cs(&layout, "r", "r"), [1, 2], "no interior corruption");
}
