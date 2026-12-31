//! One line of a conversation's session file (#1106): the runtime's
//! [`LogRecord`] JSON with a leading `c`, the conversation sequence number —
//! `{"c":42,"ts":…,"session":"…","payload":{…}}`.
//!
//! `c` orders records across a conversation's files; within one file it
//! rises line by line. A line without it is corrupt: every writer of this
//! layout sets it.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result};
use entanglement_runtime::session_store::{LogRecord, RecordError};
use serde::de::Error as _;

/// A decoded line: its sequence number and record.
#[derive(Debug, Clone)]
pub struct Line {
    pub c: u64,
    pub record: LogRecord,
}

/// `record` framed with `c`, newline included.
pub fn encode(c: u64, record: &LogRecord) -> Result<Vec<u8>> {
    let body = serde_json::to_vec(record).context("Failed to serialize log record")?;
    // Splicing keeps the record's own field order (a `Value` round trip
    // would sort every nested key); a record is always a non-empty object.
    let rest = body
        .strip_prefix(b"{")
        .filter(|rest| rest != b"}")
        .context("a log record serializes to a non-empty JSON object")?;
    let mut line = format!("{{\"c\":{c},").into_bytes();
    line.extend_from_slice(rest);
    line.push(b'\n');
    Ok(line)
}

/// Decode one line. `LogRecord` ignores the unknown `c` field, so the value
/// is handed over as read (pinned by a test).
pub fn decode(line: &str) -> Result<Line, RecordError> {
    let value: serde_json::Value = serde_json::from_str(line).map_err(RecordError::Corrupt)?;
    let c = value
        .get("c")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| RecordError::Corrupt(serde_json::Error::custom("missing `c`")))?;
    Ok(Line {
        c,
        record: LogRecord::from_value(value)?,
    })
}

/// Every line of the session file at `path`, under the store's read contract:
/// a torn final line (a crash mid-append) is skipped with a warning, an
/// undecodable line with a decodable one after it is interior corruption and
/// fails the read, naming the file.
pub fn read_file(path: &Path) -> Result<Vec<Line>> {
    let file = File::open(path)
        .with_context(|| format!("Failed to open session file: {}", path.display()))?;
    let mut lines = Vec::new();
    let mut held_bad: Option<String> = None;
    for raw in BufReader::new(file).lines() {
        let raw =
            raw.with_context(|| format!("Failed to read session file: {}", path.display()))?;
        if raw.trim().is_empty() {
            continue;
        }
        if let Some(bad) = held_bad.take() {
            anyhow::bail!(
                "Interior corruption in session file {}: an undecodable line is followed by \
                 more records (bad line: {bad})",
                path.display()
            );
        }
        match decode(&raw) {
            Ok(line) => lines.push(line),
            Err(e @ RecordError::Unsupported) => {
                return Err(anyhow::Error::new(e))
                    .with_context(|| format!("cannot load {}", path.display()));
            }
            Err(RecordError::Corrupt(_)) => held_bad = Some(raw),
        }
    }
    if let Some(bad) = held_bad {
        tracing::warn!(
            "Tolerating a torn final line in {} (likely a crash mid-append): {bad}",
            path.display()
        );
    }
    Ok(lines)
}

/// The lines of `path` with `c > after`, oldest first, read backwards from the
/// end so only the tail past `after` is decoded — what a reader does to catch
/// up a journal whose last entry is `after`. A final line without its `\n` is
/// torn and skipped even if it decodes — the writer's first append cuts it
/// ([`super::tail::repair_torn_tail`]), so it must not count; any other
/// undecodable line is an error.
pub fn scan_tail(path: &Path, after: u64) -> Result<Vec<Line>> {
    let mut file = File::open(path)
        .with_context(|| format!("Failed to open session file: {}", path.display()))?;
    let mut out = Vec::new();
    let mut first = true;
    for raw in ReverseLines::new(&mut file)? {
        let raw =
            raw.with_context(|| format!("Failed to read session file: {}", path.display()))?;
        let torn_tail = std::mem::take(&mut first) && !raw.ends_with('\n');
        let text = raw.trim_end();
        if torn_tail || text.is_empty() {
            continue;
        }
        match decode(text) {
            Ok(line) if line.c <= after => break,
            Ok(line) => out.push(line),
            Err(e) => {
                return Err(anyhow::Error::new(e)).with_context(|| {
                    format!("Interior corruption in session file {}", path.display())
                })
            }
        }
    }
    out.reverse();
    Ok(out)
}

/// A file's lines from last to first, each with its `\n` if it had one,
/// read in blocks from the end.
struct ReverseLines<'a> {
    file: &'a mut File,
    /// Bytes not yet read lie in `0..pos`.
    pos: u64,
    /// Bytes read but not yet yielded: the start of the file's text past `pos`.
    buf: Vec<u8>,
}

impl<'a> ReverseLines<'a> {
    const BLOCK: u64 = 8192;

    fn new(file: &'a mut File) -> io::Result<Self> {
        let pos = file.metadata()?.len();
        Ok(Self {
            file,
            pos,
            buf: Vec::new(),
        })
    }
}

impl Iterator for ReverseLines<'_> {
    type Item = io::Result<String>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            // A line starts after the last `\n` that is not the buffer's own
            // final byte (that one ends the line we are about to yield).
            let search = self.buf.len().saturating_sub(1);
            if let Some(i) = self.buf[..search].iter().rposition(|&b| b == b'\n') {
                let line = self.buf.split_off(i + 1);
                return Some(Ok(String::from_utf8_lossy(&line).into_owned()));
            }
            if self.pos == 0 {
                if self.buf.is_empty() {
                    return None;
                }
                let line = std::mem::take(&mut self.buf);
                return Some(Ok(String::from_utf8_lossy(&line).into_owned()));
            }
            let start = self.pos.saturating_sub(Self::BLOCK);
            let mut block = vec![0u8; (self.pos - start) as usize];
            let read = self
                .file
                .seek(SeekFrom::Start(start))
                .and_then(|_| self.file.read_exact(&mut block));
            if let Err(e) = read {
                return Some(Err(e));
            }
            block.extend_from_slice(&self.buf);
            self.buf = block;
            self.pos = start;
        }
    }
}

#[cfg(test)]
mod tests {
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
}
