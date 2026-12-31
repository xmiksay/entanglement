//! Tests for `SessionStore::delete` and `SessionStore::prune`
//! (Issue 4, Phases 4.1 + 4.2) over conversation directories (#1108).

use super::*;
use entanglement_core::OutEvent;
use entanglement_core::SessionId;
use std::fs::File;
use std::path::{Path, PathBuf};

use std::time::{Duration, SystemTime};

/// Start root `id` in `store` — a conversation of its own — and return its
/// conversation directory.
fn write_session_file(store: &SessionStore, id: &SessionId) -> PathBuf {
    let record = LogRecord::new(
        id.clone(),
        LogPayload::Out(OutEvent::SessionStarted {
            session: id.clone(),
            parent: None,
            predecessor: None,
            agent: "build".to_string(),
            mode: "build".into(),
            model: None,
            root: true,
            ts: 1000,
            user: None,
        }),
    );
    store.append(id, &record).expect("append should succeed");
    let path = store.session_file(id).expect("session_file should succeed");
    path.parent().unwrap().parent().unwrap().to_path_buf()
}

/// Backdate a file's (or a whole directory tree's) mtime by `days` days,
/// simulating a stale session log. Uses `std::fs::File::set_modified`
/// (stable since 1.75).
fn backdate(path: &Path, days: u64) {
    if path.is_dir() {
        for entry in std::fs::read_dir(path).unwrap().flatten() {
            backdate(&entry.path(), days);
        }
    }
    let old = SystemTime::now() - Duration::from_secs(days * 86_400);
    File::open(path)
        .and_then(|f| f.set_modified(old))
        .unwrap_or_else(|e| panic!("set_modified({}) failed: {e}", path.display()));
}

#[test]
fn delete_removes_a_session_file() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());
    let id = SessionId::new("doomed");

    let path = write_session_file(&store, &id);
    assert!(path.exists(), "file should exist before delete");

    store.delete(&id).expect("delete should succeed");

    assert!(!path.exists(), "file should be gone after delete");
}

#[test]
fn delete_errors_on_a_missing_file() {
    // A missing file is a real error (not silent success) so a stale UI row
    // or a double-`d` press is surfaced rather than swallowed.
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());
    let id = SessionId::new("never-existed");

    let err = store.delete(&id).unwrap_err();
    assert!(
        format!("{err:#}").contains("no session log"),
        "error should say there is no log: {err:#}"
    );
}

#[test]
fn delete_only_removes_the_named_session() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());
    let keep = SessionId::new("keep");
    let drop_id = SessionId::new("drop");

    let keep_path = write_session_file(&store, &keep);
    let drop_path = write_session_file(&store, &drop_id);

    store.delete(&drop_id).expect("delete should succeed");

    assert!(!drop_path.exists(), "dropped file gone");
    assert!(keep_path.exists(), "sibling file untouched");

    // Listing reflects the survivor only.
    let sessions = store.list_conversations().expect("list should succeed");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, keep);
}

#[test]
fn prune_removes_only_stale_files() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());

    let fresh = SessionId::new("fresh");
    let stale = SessionId::new("stale");
    let fresh_path = write_session_file(&store, &fresh);
    let stale_path = write_session_file(&store, &stale);

    // Backdate the stale one by 60 days; prune at a 30-day threshold.
    backdate(&stale_path, 60);

    let removed = store.prune(30).expect("prune should succeed");
    assert_eq!(removed, 1, "exactly the stale file");
    assert!(!stale_path.exists(), "stale file pruned");
    assert!(fresh_path.exists(), "fresh file kept");
}

#[test]
fn prune_with_zero_threshold_removes_everything() {
    // A 0-day retention is "delete everything older than now" — boundary check
    // that the cutoff math doesn't accidentally keep files at/just-before now.
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());

    let a = SessionId::new("a");
    let b = SessionId::new("b");
    let a_path = write_session_file(&store, &a);
    let b_path = write_session_file(&store, &b);
    // Backdate both by 1 day so they're unambiguously older than a 0-day cutoff.
    backdate(&a_path, 1);
    backdate(&b_path, 1);

    let removed = store.prune(0).expect("prune should succeed");
    assert_eq!(removed, 2);
    assert!(!a_path.exists());
    assert!(!b_path.exists());
}

#[test]
fn prune_with_large_threshold_keeps_everything() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());

    let id = SessionId::new("keeper");
    let path = write_session_file(&store, &id);
    // Even backdated by a year, a 3650-day (10-year) threshold keeps it.
    backdate(&path, 365);

    let removed = store.prune(3650).expect("prune should succeed");
    assert_eq!(removed, 0);
    assert!(path.exists());
}

#[test]
fn prune_never_touches_files_outside_conversation_dirs() {
    // A stray file, a pre-0.9 root log and the old `backups/` directory are
    // left alone — only reported elsewhere, never removed (#1108).
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());
    let dir = store.dir().expect("session dir");

    let junk = dir.join("notes.txt");
    let legacy = dir.join("old-root.jsonl");
    let old_backups = dir.join("backups/old-root");
    std::fs::write(&junk, "hello").expect("write");
    std::fs::write(&legacy, "{}\n").expect("write");
    std::fs::create_dir_all(&old_backups).expect("mkdir");
    backdate(&dir, 365);

    let removed = store.prune(1).expect("prune should succeed");
    assert_eq!(removed, 0);
    assert!(junk.exists() && legacy.exists() && old_backups.exists());
}

#[test]
fn prune_does_not_walk_sibling_project_dirs() {
    // Prune scope is the store's own dir only (Issue 4 spec). A sibling
    // project's session dir under the same base must not be touched.
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path().join("this-project"));
    store.dir().expect("session dir");
    let other_project = temp.path().join("some-other-project");
    std::fs::create_dir_all(&other_project).expect("mkdir");
    let other_log = other_project.join("stranger.jsonl");
    std::fs::write(&other_log, "{}\n").expect("write");
    backdate(&other_log, 365);

    let removed = store.prune(1).expect("prune should succeed");
    assert_eq!(removed, 0);
    assert!(other_log.exists(), "sibling project dir untouched");
}

#[test]
fn for_cwd_keys_the_store_by_the_cwd_under_the_base() {
    let store = SessionStore::for_cwd(Path::new("/data/sessions"), Path::new("/some/project"));
    assert_eq!(
        store,
        SessionStore::at("/data/sessions/some-project"),
        "one store per working directory under the base"
    );
}

/// Prune stays stat-only and goes by the newest file of a conversation: a
/// moved sub-agent still writing keeps its whole conversation, a
/// conversation another process holds is skipped, and every file here is
/// unparseable garbage — nothing is read.
#[test]
fn prune_goes_by_the_newest_file_and_skips_a_locked_conversation() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());
    let layout = store.layout().unwrap();
    let ids = ["fresh-kid", "locked", "stale"].map(SessionId::new);
    for conv in &ids {
        let dir = layout.create_conv_dir(conv).unwrap();
        for s in ["root", "kid"] {
            let path = layout.session_file(conv, &SessionId::new(s)).unwrap();
            std::fs::write(&path, "not a log record\n").unwrap();
        }
        backdate(&dir, 40);
    }
    let kid = layout
        .session_file(&ids[0], &SessionId::new("kid"))
        .unwrap();
    File::options()
        .append(true)
        .open(&kid)
        .and_then(|f| f.set_modified(SystemTime::now()))
        .unwrap();
    let lock = layout.lock_file(&ids[1]).unwrap();
    std::fs::write(&lock, "").unwrap();
    let mut other = fd_lock::RwLock::new(File::open(&lock).unwrap());
    let _guard = other.try_write().unwrap();

    assert_eq!(store.prune(30).unwrap(), 1);
    assert!(layout.conv_dir(&ids[0]).unwrap().exists(), "fresh file");
    assert!(layout.conv_dir(&ids[1]).unwrap().exists(), "locked");
    assert!(!layout.conv_dir(&ids[2]).unwrap().exists(), "stale");
}

#[test]
fn delete_takes_the_head_or_the_conversation_id_only() {
    use crate::session_store::test_support::started;
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());
    let p = SessionId::new("p");
    for r in [
        started("p", None, None),
        started("k", Some("p"), None),
        started("s", None, Some("p")),
    ] {
        store.append(&p, &r).unwrap();
    }
    for id in ["k", "p-not-head"] {
        assert!(store.delete(&SessionId::new(id)).is_err(), "{id}");
    }
    store
        .delete(&SessionId::new("s"))
        .expect("the head deletes");
    assert!(!store.layout().unwrap().conv_dir(&p).unwrap().exists());
    assert!(store.list_conversations().unwrap().is_empty());
}

#[test]
fn delete_refuses_a_conversation_open_in_this_or_another_process() {
    use crate::session_store::test_support::started;
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());
    let p = SessionId::new("p");
    // A sink's write keeps the writer open.
    store.sink_append(&p, &started("p", None, None)).unwrap();
    let err = store.delete(&p).unwrap_err();
    assert!(
        format!("{err:#}").contains("open in this skutter"),
        "{err:#}"
    );
    store.close_writers([&p]);
    let lock = store.layout().unwrap().lock_file(&p).unwrap();
    let mut other = fd_lock::RwLock::new(File::open(&lock).unwrap());
    let guard = other.try_write().unwrap();
    let err = store.delete(&p).unwrap_err();
    assert!(format!("{err:#}").contains("another skutter"), "{err:#}");
    drop(guard);
    store.delete(&p).expect("free again");
}

/// Prune takes each conversation's lock itself: one a writer here holds is
/// skipped however old its files look, and it prunes once the writer closed.
#[test]
fn prune_skips_a_conversation_this_process_writes() {
    use crate::session_store::test_support::started;
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());
    let p = SessionId::new("p");
    store.sink_append(&p, &started("p", None, None)).unwrap();
    let dir = store.layout().unwrap().conv_dir(&p).unwrap();
    backdate(&dir, 40);
    assert_eq!(store.prune(30).unwrap(), 0);
    assert!(dir.exists());
    store.close_writers([&p]);
    backdate(&dir, 40);
    assert_eq!(store.prune(30).unwrap(), 1);
    assert!(!dir.exists());
}

/// Removal renames the conversation into `trash/` under its lock before
/// removing it: a writer that opened the old `.lock` before finds no
/// conversation (never a fresh `.lock` beside half-removed files), and every
/// placement into it is forgotten.
#[test]
fn delete_tombstones_the_conversation_and_forgets_its_sessions() {
    use crate::session_store::lock::try_lock;
    use crate::session_store::test_support::{ended, started};
    use crate::session_store::writer::ConvWriter;
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());
    let (p, k) = (SessionId::new("p"), SessionId::new("k"));
    for r in [
        started("p", None, None),
        started("k", Some("p"), None),
        ended("k"),
        ended("p"),
    ] {
        store.sink_append(&p, &r).unwrap();
    }
    let layout = store.layout().unwrap();
    let lock = layout.lock_file(&p).unwrap();
    let early = File::open(&lock).unwrap();
    store.delete(&p).expect("delete");
    drop(early);
    assert!(!layout.conv_dir(&p).unwrap().exists());
    let trash: Vec<_> = std::fs::read_dir(layout.trash_root()).unwrap().collect();
    assert!(trash.is_empty(), "the tombstone is removed too");
    assert!(
        try_lock(&lock, &p).is_err(),
        "no lock on a removed conversation"
    );
    assert!(ConvWriter::reopen(&layout, &p).is_err());
    assert!(!layout.conv_dir(&p).unwrap().exists(), "not re-created");
    assert!(store.conversations().locator.known(&k).is_none());
}

/// A removal a crash cut short leaves a tombstone; the next prune clears it.
#[test]
fn prune_clears_stale_tombstones() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());
    let layout = store.layout().unwrap();
    let tomb = layout.trash_root().join("x-1-2");
    std::fs::create_dir_all(tomb.join("sessions")).unwrap();
    std::fs::write(tomb.join("sessions/x.jsonl"), "{}\n").unwrap();
    assert_eq!(
        store.prune(30).unwrap(),
        0,
        "a tombstone is no conversation"
    );
    assert!(!tomb.exists());
}
