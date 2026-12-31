use super::test_support::started;
use super::*;
use entanglement_core::SessionId;
use entanglement_core::{InMsg, OutEvent};
use std::fs::OpenOptions;
use std::io::Write;

#[test]
fn dir_is_created_on_first_use() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path().join("a/b"));
    let dir = store.dir().expect("dir should succeed");
    assert!(dir.is_dir(), "store dir should be created");
    assert_eq!(
        store.scratch_dir().expect("scratch"),
        temp.path().join("a/b/tmp")
    );
}

#[test]
fn safe_cwd_name_replaces_slashes() {
    assert_eq!(
        safe_cwd_name(Path::new("/mnt/nvme/agent")),
        "mnt-nvme-agent"
    );
    assert_eq!(safe_cwd_name(Path::new("/a/b/c")), "a-b-c");
}

#[test]
fn safe_cwd_name_trims_leading_dash() {
    assert_eq!(safe_cwd_name(Path::new("/a-b")), "a-b");
    assert_eq!(safe_cwd_name(Path::new("///a")), "a");
}

#[test]
fn safe_cwd_name_handles_windows_paths() {
    assert_eq!(safe_cwd_name(Path::new("C:\\Users\\test")), "C:-Users-test");
}

#[test]
fn safe_cwd_name_preserves_spaces_and_unicode() {
    assert_eq!(safe_cwd_name(Path::new("/my path")), "my path");
    assert_eq!(safe_cwd_name(Path::new("/héllo/wørld")), "héllo-wørld");
}

#[test]
fn append_and_read_roundtrip() {
    let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
    let store = SessionStore::at(temp_dir.path());
    let session_id = SessionId::new("test-session");

    let record1 = LogRecord::new(
        session_id.clone(),
        LogPayload::In(InMsg::prompt(session_id.clone(), "hello".to_string())),
    );

    let record2 = LogRecord::new(
        session_id.clone(),
        LogPayload::Out(OutEvent::Done {
            session: session_id.clone(),
            seq: 1,
        }),
    );

    store
        .append(&session_id, &started("test-session", None, None))
        .expect("append should succeed");
    store
        .append(&session_id, &record1)
        .expect("append should succeed");
    store
        .append(&session_id, &record2)
        .expect("append should succeed");

    let records = store.read(&session_id).expect("read should succeed");
    assert_eq!(records.len(), 3);
    assert!(records.iter().all(|r| r.session == session_id));
    let records = &records[1..];

    match &records[0].payload {
        LogPayload::In(InMsg::Prompt { content, .. }) => {
            assert_eq!(entanglement_core::content_text(content), "hello")
        }
        _ => panic!("Expected Prompt"),
    }

    match &records[1].payload {
        LogPayload::Out(OutEvent::Done { .. }) => {}
        _ => panic!("Expected Done"),
    }
}

/// A terminated line that does not decode is corruption even last: only an
/// unterminated tail is a crash's torn write (the writer cuts it), so the
/// conversation layout no longer tolerates a bad final line (#1106).
#[test]
fn read_refuses_a_corrupt_terminated_last_line() {
    let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
    let store = SessionStore::at(temp_dir.path());
    let session_id = SessionId::new("test-corrupt");

    store
        .append(&session_id, &started("test-corrupt", None, None))
        .expect("append should succeed");

    let path = store
        .session_file(&session_id)
        .expect("session_file should succeed");
    let mut file = OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("Failed to open file");
    writeln!(file, "{{invalid json}}").expect("Failed to write corrupt line");
    writeln!(file).expect("Failed to write empty line");

    let err = store.read(&session_id).expect_err("corrupt line");
    assert!(
        format!("{err:#}").contains("Interior corruption"),
        "{err:#}"
    );
}

#[test]
fn read_tolerates_truncated_tail_line() {
    let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
    let store = SessionStore::at(temp_dir.path());
    let session_id = SessionId::new("test-tail");

    store
        .append(&session_id, &started("test-tail", None, None))
        .expect("append should succeed");
    store
        .append(
            &session_id,
            &LogRecord::new(
                session_id.clone(),
                LogPayload::In(InMsg::prompt(session_id.clone(), "kept".to_string())),
            ),
        )
        .expect("append should succeed");

    // Simulate a crash mid-append: a partial final line, no trailing newline.
    let path = store
        .session_file(&session_id)
        .expect("session_file should succeed");
    let mut file = OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("Failed to open file");
    write!(file, "{{\"ts\":123,\"sess").expect("Failed to write truncated line");
    drop(file);

    let records = store
        .read(&session_id)
        .expect("truncated tail is tolerated");
    assert_eq!(records.len(), 2);
}

#[test]
fn read_rejects_interior_corruption() {
    let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
    let store = SessionStore::at(temp_dir.path());
    let session_id = SessionId::new("test-interior");

    for record in [
        started("test-interior", None, None),
        LogRecord::new(
            session_id.clone(),
            LogPayload::Out(OutEvent::Done {
                session: session_id.clone(),
                seq: 1,
            }),
        ),
    ] {
        store
            .append(&session_id, &record)
            .expect("append should succeed");
    }

    // Garbage in the middle, followed by a valid record → a hole, not a
    // truncated tail.
    let path = store
        .session_file(&session_id)
        .expect("session_file should succeed");
    let text = std::fs::read_to_string(&path).expect("read");
    let (first, rest) = text.split_once('\n').expect("two lines");
    std::fs::write(&path, format!("{first}\n{{ not json\n{rest}")).expect("write");

    let err = store
        .read(&session_id)
        .expect_err("interior corruption must error");
    assert!(
        err.to_string().contains("Interior corruption"),
        "unexpected error: {err}"
    );
}

/// A pre-0.9 log (a `SessionStarted` with no `mode`, ADR-0275) is refused
/// with its own reason, never read as corruption or resumed under `build`.
#[test]
fn read_refuses_a_pre_0_9_log() {
    let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
    let path = temp_dir.path().join("old.jsonl");
    let old = r#"{"ts":1,"session":"r","payload":{"direction":"out","kind":"session_started","session":"r","parent":null,"agent":"general","model":null,"root":true,"ts":1}}"#;
    let done = r#"{"ts":2,"session":"r","payload":{"direction":"out","kind":"done","session":"r","seq":1}}"#;
    // Alone (a would-be tolerated tail) or followed by more records.
    for text in [format!("{old}\n"), format!("{old}\n{done}\n")] {
        std::fs::write(&path, text).expect("write");
        let err = read_path(&path).expect_err("a pre-0.9 log is refused");
        assert!(
            matches!(
                err.downcast_ref::<RecordError>(),
                Some(RecordError::Unsupported)
            ),
            "{err:#}"
        );
        assert!(format!("{err:#}").contains("predates entanglement 0.9"));
    }
}

/// `--session ../x` (or a `ReplayFrom` naming one) must not reach a file
/// outside the store: every path the store builds from an id refuses it.
#[test]
fn an_id_that_would_escape_the_store_is_refused() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path().join("store"));
    store.dir().expect("store dir");
    for bad in ["../x", "..", "a/../../x", "..\\x"] {
        let id = SessionId::new(bad);
        let record = started(bad, None, None);
        assert!(store.append(&id, &record).is_err(), "{bad} appended");
        assert!(store.read(&id).is_err(), "{bad} read");
        assert!(store.session_file(&id).is_err(), "{bad} path");
        assert!(store.backups_dir(&id).is_err(), "{bad} backups");
        assert!(store.delete(&id).is_err(), "{bad} deleted");
    }
    assert!(!temp.path().join("x.jsonl").exists());
    let outside: Vec<_> = std::fs::read_dir(temp.path())
        .expect("read temp")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(outside, ["store"], "nothing written beside the store");
}

/// A torn final line from a crash is cut before the next process's first
/// append, so it stays a tolerated tail instead of becoming a hole that
/// refuses the whole log.
#[test]
fn the_first_append_cuts_a_torn_tail() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());
    let sid = SessionId::new("s");
    let rec = |n| {
        LogRecord::new(
            sid.clone(),
            LogPayload::Out(OutEvent::Done {
                session: sid.clone(),
                seq: n,
            }),
        )
    };
    store
        .append(&sid, &started("s", None, None))
        .expect("append");
    store.append(&sid, &rec(1)).expect("append");
    let path = store.session_file(&sid).expect("path");
    let mut file = OpenOptions::new().append(true).open(&path).expect("open");
    write!(file, "{{\"ts\":1,\"sess").expect("torn write");

    // A fresh store is a fresh process: it has not checked this file yet.
    let reopened = SessionStore::at(temp.path());
    reopened.append(&sid, &rec(2)).expect("append after crash");
    let records = reopened.read(&sid).expect("no interior corruption");
    assert_eq!(records.len(), 3);
    assert!(std::fs::read_to_string(&path)
        .expect("read")
        .ends_with('\n'));
}

/// Clones share the one open writer, and with it its once-per-file tail
/// check: a torn line written behind its back after its first append is not
/// "repaired" through a clone, so the check really runs once per file, not
/// once per handle.
#[test]
fn clones_share_the_open_writer() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = SessionStore::at(temp.path());
    let sid = SessionId::new("s");
    let first = store
        .sink_append(&sid, &started("s", None, None))
        .expect("append");
    assert!(first.opened);
    let path = store.session_file(&sid).expect("path");
    let mut file = OpenOptions::new().append(true).open(&path).expect("open");
    write!(file, "torn").expect("write");
    let rec = LogRecord::new(sid.clone(), LogPayload::Gap { dropped: 1 });
    let again = store.clone().sink_append(&sid, &rec).expect("via clone");
    assert!(!again.opened, "the clone reused the writer");
    let text = std::fs::read_to_string(&path).expect("read");
    assert!(text.contains("torn"), "a clone re-checked the tail: {text}");
    store.close_writers([&sid]);
}

/// A final line without its newline does not count even if it parses (the
/// next append cuts it); a tail torn inside a multibyte character is still
/// just a torn tail.
#[test]
fn read_path_skips_an_unterminated_final_line() {
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let path = temp_dir.path().join("s.jsonl");
    let s = SessionId::new("s");
    let rec = |text: &str| {
        let r = LogRecord::new(
            s.clone(),
            LogPayload::In(InMsg::prompt(s.clone(), text.to_string())),
        );
        serde_json::to_string(&r).expect("encode")
    };
    std::fs::write(&path, format!("{}\n{}", rec("kept"), rec("torn"))).expect("write");
    assert_eq!(read_path(&path).expect("read").len(), 1);

    let mut body = format!("{}\n", rec("kept")).into_bytes();
    body.extend_from_slice(b"{\"ts\":1,\"x\":\"\xC3");
    std::fs::write(&path, body).expect("write");
    assert_eq!(read_path(&path).expect("torn mid-character").len(), 1);
}
