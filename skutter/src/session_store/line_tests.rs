use super::*;
use entanglement_core::{OutEvent, SessionId};
use entanglement_runtime::session_store::LogPayload;

fn rec(seq: u64) -> LogRecord {
    let s = SessionId::new("s");
    LogRecord::new(
        s.clone(),
        LogPayload::Out(OutEvent::Done { session: s, seq }),
    )
}

fn write_lines(path: &Path, cs: impl IntoIterator<Item = u64>) {
    let mut body = Vec::new();
    for c in cs {
        body.extend(encode(c, &rec(c)).unwrap());
    }
    std::fs::write(path, body).unwrap();
}

#[test]
fn encode_leads_with_c_and_round_trips() {
    let line = encode(42, &rec(7)).unwrap();
    let text = std::str::from_utf8(&line).unwrap();
    assert!(text.starts_with("{\"c\":42,\"ts\":"), "{text}");
    assert!(text.ends_with("}\n"));
    let back = decode(text.trim_end()).unwrap();
    assert_eq!(back.c, 42);
    assert!(matches!(
        back.record.payload,
        LogPayload::Out(OutEvent::Done { seq: 7, .. })
    ));
}

/// The `c` framing rides on `LogRecord` ignoring an unknown field; if it
/// ever starts refusing one, every conversation log stops loading.
#[test]
fn log_record_ignores_the_unknown_c_field() {
    let mut v = serde_json::to_value(rec(1)).unwrap();
    v.as_object_mut()
        .unwrap()
        .insert("c".into(), serde_json::json!(9));
    LogRecord::from_value(v).expect("LogRecord must ignore `c`");
}

#[test]
fn a_line_without_c_is_corrupt() {
    let plain = serde_json::to_string(&rec(1)).unwrap();
    assert!(matches!(decode(&plain), Err(RecordError::Corrupt(_))));
    let text = String::from_utf8(encode(1, &rec(1)).unwrap()).unwrap();
    let bad_c = text.replacen("\"c\":1", "\"c\":\"one\"", 1);
    assert!(matches!(
        decode(bad_c.trim_end()),
        Err(RecordError::Corrupt(_))
    ));
}

#[test]
fn read_file_tolerates_a_torn_tail_and_refuses_a_hole() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("s.jsonl");
    write_lines(&path, 1..=2);
    let mut body = std::fs::read(&path).unwrap();
    body.extend_from_slice(b"{\"c\":3,\"ts\"");
    std::fs::write(&path, &body).unwrap();
    let cs: Vec<_> = read_file(&path).unwrap().iter().map(|l| l.c).collect();
    assert_eq!(cs, [1, 2]);

    body.extend_from_slice(b"\n");
    body.extend(encode(4, &rec(4)).unwrap());
    std::fs::write(&path, &body).unwrap();
    let err = read_file(&path).unwrap_err();
    assert!(
        format!("{err:#}").contains("Interior corruption"),
        "{err:#}"
    );
    assert!(format!("{err:#}").contains("s.jsonl"), "names the file");
}

#[test]
fn scan_tail_returns_only_lines_past_the_mark() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("s.jsonl");
    // Enough lines to span several read blocks.
    write_lines(&path, 1..=400);
    let cs: Vec<_> = scan_tail(&path, 395).unwrap().iter().map(|l| l.c).collect();
    assert_eq!(cs, [396, 397, 398, 399, 400]);
    assert!(scan_tail(&path, 400).unwrap().is_empty());
    assert_eq!(scan_tail(&path, 0).unwrap().len(), 400);
}

#[test]
fn scan_tail_skips_a_torn_tail_but_not_a_hole() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("s.jsonl");
    write_lines(&path, 1..=3);
    let mut body = std::fs::read(&path).unwrap();
    body.extend_from_slice(b"{\"c\":4,");
    std::fs::write(&path, &body).unwrap();
    let cs: Vec<_> = scan_tail(&path, 1).unwrap().iter().map(|l| l.c).collect();
    assert_eq!(cs, [2, 3]);

    body.extend_from_slice(b"\n");
    body.extend(encode(5, &rec(5)).unwrap());
    std::fs::write(&path, &body).unwrap();
    assert!(scan_tail(&path, 1).is_err());
}

/// A crash between a line's bytes and its newline: the line decodes but
/// the next writer cuts it, so a catch-up must not count it either.
#[test]
fn scan_tail_skips_a_decodable_line_missing_its_newline() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("s.jsonl");
    write_lines(&path, 1..=2);
    let mut body = std::fs::read(&path).unwrap();
    let mut third = encode(3, &rec(3)).unwrap();
    third.pop();
    body.extend(third);
    std::fs::write(&path, &body).unwrap();
    let cs: Vec<_> = scan_tail(&path, 0).unwrap().iter().map(|l| l.c).collect();
    assert_eq!(cs, [1, 2]);
}

#[test]
fn scan_tail_of_an_empty_file_is_empty() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("s.jsonl");
    std::fs::write(&path, "").unwrap();
    assert!(scan_tail(&path, 0).unwrap().is_empty());
}

/// A crash between a line's bytes and its newline: `read_file` agrees with
/// `scan_tail` and the writer's repair that the line does not count.
#[test]
fn read_file_skips_a_decodable_line_missing_its_newline() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("s.jsonl");
    write_lines(&path, 1..=2);
    let mut body = std::fs::read(&path).unwrap();
    let mut third = encode(3, &rec(3)).unwrap();
    third.pop();
    body.extend(third);
    std::fs::write(&path, &body).unwrap();
    let cs: Vec<_> = read_file(&path).unwrap().iter().map(|l| l.c).collect();
    assert_eq!(cs, [1, 2]);
}

/// A tail torn inside a multibyte character is a torn tail, not an I/O
/// error; invalid UTF-8 on a terminated line is interior corruption.
#[test]
fn a_tail_torn_mid_character_is_tolerated_but_bad_utf8_inside_is_not() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("s.jsonl");
    write_lines(&path, 1..=2);
    let mut body = std::fs::read(&path).unwrap();
    // The first byte of "é" (0xC3 0xA9), then the crash.
    body.extend_from_slice(b"{\"c\":3,\"x\":\"\xC3");
    std::fs::write(&path, &body).unwrap();
    assert_eq!(read_file(&path).unwrap().len(), 2);
    assert_eq!(scan_tail(&path, 0).unwrap().len(), 2);

    body.extend_from_slice(b"\n");
    body.extend(encode(4, &rec(4)).unwrap());
    std::fs::write(&path, &body).unwrap();
    for err in [
        read_file(&path).unwrap_err(),
        scan_tail(&path, 0).unwrap_err(),
    ] {
        assert!(
            format!("{err:#}").contains("Interior corruption"),
            "{err:#}"
        );
    }
}

#[test]
fn split_lines_separates_the_unterminated_rest() {
    assert_eq!(split_lines(b""), (Vec::<&[u8]>::new(), &b""[..]));
    assert_eq!(
        split_lines(b"a\n\nb\n"),
        (vec![&b"a"[..], b"", b"b"], &b""[..])
    );
    assert_eq!(split_lines(b"a\nb"), (vec![&b"a"[..]], &b"b"[..]));
    assert_eq!(split_lines(b"torn"), (Vec::<&[u8]>::new(), &b"torn"[..]));
}
