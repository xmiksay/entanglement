//! The writer's journal upkeep: a lost append, the high-water mark, failed
//! opens, a newer release's journal, and the lock-free read path beside it.

use super::tests::{cs, prompt, setup, sid, start};
use super::*;
use crate::session_store::layout::{session_files, Layout};

fn started_cs(layout: &Layout, conv: &str) -> Vec<u64> {
    journal::read(&layout.journal(&sid(conv)).unwrap(), &sid(conv))
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            Entry::Started { c, .. } => Some(*c),
            _ => None,
        })
        .collect()
}

/// A failed append must not be overtaken: the writer rebuilds the journal
/// from the files at once, so the entry is there and the close is clean.
#[test]
fn a_lost_journal_append_is_rebuilt_in_place() {
    let (_t, layout) = setup();
    let mut w = ConvWriter::open(&layout, &sid("r")).unwrap();
    w.append(&sid("r"), &start("r", None, true)).unwrap();
    w.fail_journal_appends(true);
    w.append(&sid("k"), &start("k", Some("r"), false)).unwrap();
    w.fail_journal_appends(false);
    w.append(&sid("j"), &start("j", Some("k"), false)).unwrap();
    drop(w);
    assert!(!layout.dirty_marker(&sid("r")).unwrap().exists());
    assert_eq!(started_cs(&layout, "r"), [1, 2, 3]);
}

/// The rebuild fails too: `.dirty` stays, marked stale, so readers fold the
/// files and the next open rebuilds — the lost `started` is never skipped.
#[test]
fn a_journal_that_stays_stale_keeps_dirty_for_the_next_open() {
    let (_t, layout) = setup();
    let conv = sid("r");
    let mut w = ConvWriter::open(&layout, &conv).unwrap();
    w.append(&conv, &start("r", None, true)).unwrap();
    // The journal path turns into a non-empty dir: the rebuild's rename fails.
    let path = layout.journal(&conv).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("x"), "").unwrap();
    w.fail_journal_appends(true);
    w.append(&sid("k"), &start("k", Some("r"), false)).unwrap();
    w.append(&conv, &prompt("r")).unwrap();
    drop(w);
    let dirty = layout.dirty_marker(&conv).unwrap();
    assert!(dirty_is_stale(&dirty), "stale marker kept");

    let ix = Index::load(&layout, &conv).unwrap();
    assert_eq!(ix.children(&conv), [sid("k")], "readers fold the files");
    assert_eq!(ix.last_c, 3);

    std::fs::remove_dir_all(&path).unwrap();
    let w = ConvWriter::open(&layout, &conv).unwrap();
    assert_eq!(w.index().children(&conv), [sid("k")]);
    assert_eq!(w.next_c(), 4);
    assert!(!dirty_is_stale(&dirty), "a fresh marker");
    drop(w);
    assert_eq!(started_cs(&layout, "r"), [1, 2]);
}

/// After a clean close the catch-up only checks each file's last line, yet
/// still finds a line past the mark.
#[test]
fn the_high_water_mark_bounds_the_catch_up() {
    let (_t, layout) = setup();
    let conv = sid("r");
    let mut w = ConvWriter::open(&layout, &conv).unwrap();
    w.append(&conv, &start("r", None, true)).unwrap();
    w.append(&conv, &prompt("r")).unwrap();
    drop(w);
    let w = ConvWriter::open(&layout, &conv).unwrap();
    assert_eq!(w.next_c(), 3);
    drop(w);
    let entries = journal::read(&layout.journal(&conv).unwrap(), &conv).unwrap();
    let closes = entries
        .iter()
        .filter(|e| matches!(e, Entry::Closed { .. }))
        .count();
    assert_eq!(closes, 1, "an idle writer does not repeat the mark");

    // A line past the mark (a hand copy, say) is still indexed.
    let file = layout.session_file(&conv, &sid("k")).unwrap();
    std::fs::write(&file, encode(3, &start("k", Some("r"), false)).unwrap()).unwrap();
    assert_eq!(
        Index::load(&layout, &conv).unwrap().children(&conv),
        [sid("k")]
    );
    let w = ConvWriter::open(&layout, &conv).unwrap();
    assert_eq!(w.index().children(&conv), [sid("k")]);
    assert_eq!(w.next_c(), 4);
}

#[test]
fn a_failed_open_leaves_no_dirty_marker() {
    let (_t, layout) = setup();
    let conv = sid("r");
    layout.create_conv_dir(&conv).unwrap();
    // No journal and a session file that does not fold: the rebuild fails.
    let mut body = encode(1, &start("r", None, true)).unwrap();
    body.extend_from_slice(b"garbage\n");
    body.extend(encode(2, &prompt("r")).unwrap());
    std::fs::write(layout.session_file(&conv, &conv).unwrap(), body).unwrap();
    assert!(ConvWriter::open(&layout, &conv).is_err());
    assert!(!layout.dirty_marker(&conv).unwrap().exists());
}

/// A newer release's conversation is refused before anything is cut or
/// rebuilt.
#[test]
fn a_newer_journal_is_refused_untouched() {
    let (_t, layout) = setup();
    let conv = sid("r");
    let dir = layout.create_conv_dir(&conv).unwrap();
    let journal = "{\"kind\":\"conversation\",\"version\":2,\"id\":\"r\",\"ts\":1}\n\
                   {\"kind\":\"future\",\"c\":1}\n";
    std::fs::write(layout.journal(&conv).unwrap(), journal).unwrap();
    let file = layout.session_file(&conv, &conv).unwrap();
    let mut body = encode(1, &start("r", None, true)).unwrap();
    body.extend(encode(3, &prompt("r")).unwrap());
    std::fs::write(&file, &body).unwrap();
    // Even a dead writer's marker does not license a cut.
    std::fs::write(layout.dirty_marker(&conv).unwrap(), "").unwrap();

    let err = ConvWriter::open(&layout, &conv).unwrap_err();
    assert!(
        err.downcast_ref::<journal::NewerJournal>().is_some(),
        "{err:#}"
    );
    assert!(
        Index::load(&layout, &conv).is_err(),
        "readers refuse it too"
    );
    let journal_now = std::fs::read_to_string(layout.journal(&conv).unwrap()).unwrap();
    assert_eq!(journal_now, journal);
    assert_eq!(std::fs::read(&file).unwrap(), body);
    assert!(session_files(&dir).unwrap().len() == 1);
}

/// A gap before this process wrote anything lands in the routed session's
/// own file, not nowhere.
#[test]
fn a_gap_before_any_write_goes_to_the_routed_session() {
    let (_t, layout) = setup();
    let mut w = ConvWriter::open(&layout, &sid("r")).unwrap();
    w.append_gap(&sid("k"), 2).unwrap();
    assert_eq!(cs(&layout, "r", "k"), [1]);
    assert_eq!(w.index().gaps(), [sid("k")]);
}

/// The read path takes no lock and writes nothing, beside a live writer.
#[test]
fn index_load_reads_beside_a_live_writer() {
    let (_t, layout) = setup();
    let conv = sid("r");
    let mut w = ConvWriter::open(&layout, &conv).unwrap();
    w.append(&conv, &start("r", None, true)).unwrap();
    w.append(&sid("k"), &start("k", Some("r"), false)).unwrap();
    w.append(&sid("k"), &prompt("k")).unwrap();
    let journal = std::fs::read(layout.journal(&conv).unwrap()).unwrap();
    let ix = Index::load(&layout, &conv).unwrap();
    assert_eq!(ix.head(), Some(conv.clone()));
    assert_eq!(ix.children(&conv), [sid("k")]);
    assert_eq!(ix.last_c, 3, "caught up past the journal's last entry");
    assert_eq!(
        std::fs::read(layout.journal(&conv).unwrap()).unwrap(),
        journal
    );
    assert_eq!(
        w.append(&conv, &prompt("r")).unwrap(),
        4,
        "the writer goes on"
    );
}
