//! One line of a conversation's session file (#1106): the runtime's
//! [`LogRecord`] JSON with a leading `c`, the conversation sequence number —
//! `{"c":42,"ts":…,"session":"…","payload":{…}}`.
//!
//! `c` orders records across a conversation's files; within one file it
//! rises line by line. A line without it is corrupt: every writer of this
//! layout sets it.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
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

/// `bytes` split into its `\n`-terminated lines (terminator dropped) and the
/// unterminated rest — a torn tail when non-empty. Splitting bytes, not
/// text, keeps a tail torn inside a multibyte character from failing the
/// whole read.
pub(crate) fn split_lines(bytes: &[u8]) -> (Vec<&[u8]>, &[u8]) {
    let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let (whole, rest) = bytes.split_at(end);
    let lines = whole
        .split(|&b| b == b'\n')
        .take(whole.iter().filter(|&&b| b == b'\n').count())
        .collect();
    (lines, rest)
}

/// Warn about a torn tail [`split_lines`] left over, if any.
pub(crate) fn warn_torn_tail(path: &Path, rest: &[u8]) {
    if !rest.trim_ascii().is_empty() {
        tracing::warn!(
            "Tolerating a torn final line in {} (likely a crash mid-append): {}",
            path.display(),
            String::from_utf8_lossy(rest)
        );
    }
}

/// Every line of the session file at `path`, under the store's read contract,
/// the same as [`scan_tail`] and the writer's tail repair: a final line
/// without its `\n` is torn (a crash mid-append) and skipped with a warning,
/// even if it decodes; every terminated line must decode, else it is interior
/// corruption and fails the read, naming the file.
pub fn read_file(path: &Path) -> Result<Vec<Line>> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("Failed to read session file: {}", path.display()))?;
    let (raw_lines, rest) = split_lines(&bytes);
    let mut lines = Vec::new();
    for raw in raw_lines {
        let corrupt = || format!("Interior corruption in session file {}", path.display());
        let text = std::str::from_utf8(raw).with_context(corrupt)?;
        if text.trim().is_empty() {
            continue;
        }
        match decode(text) {
            Ok(line) => lines.push(line),
            Err(e @ RecordError::Unsupported) => {
                return Err(anyhow::Error::new(e))
                    .with_context(|| format!("cannot load {}", path.display()));
            }
            Err(e) => {
                return Err(anyhow::Error::new(e))
                    .with_context(|| format!("{} (bad line: {text})", corrupt()))
            }
        }
    }
    warn_torn_tail(path, rest);
    Ok(lines)
}

/// What [`scan_tail`] found past its mark: the highest `c` there (0 when
/// none) and the lines it kept, oldest first.
#[derive(Debug, Default)]
pub struct Tail {
    pub top: u64,
    pub lines: Vec<Line>,
}

/// The lines of `path` with `c > after` that `keep` accepts, read backwards
/// from the end and stopping at the first line at or below `after` — what a
/// reader does to catch up a journal whose last entry is `after`. A line
/// `keep` refuses is not decoded, only its leading `c` read; a line whose
/// `c` does not read that way is decoded in full. A final line without its
/// `\n` is torn and skipped even if it decodes — the writer's first append
/// cuts it ([`super::tail::repair_torn_tail`]), so it must not count; any
/// other undecodable line that is decoded (invalid UTF-8 included) is an
/// error.
pub fn scan_tail(path: &Path, after: u64, keep: impl Fn(&[u8]) -> bool) -> Result<Tail> {
    let mut file = File::open(path)
        .with_context(|| format!("Failed to open session file: {}", path.display()))?;
    let mut tail = Tail::default();
    let mut first = true;
    for raw in ReverseLines::new(&mut file)? {
        let raw =
            raw.with_context(|| format!("Failed to read session file: {}", path.display()))?;
        let torn_tail = std::mem::take(&mut first) && !raw.ends_with(b"\n");
        if torn_tail {
            continue;
        }
        if let Some(c) = peek_c(&raw).filter(|_| !keep(&raw)) {
            if c <= after {
                break;
            }
            tail.top = tail.top.max(c);
            continue;
        }
        let corrupt = || format!("Interior corruption in session file {}", path.display());
        let text = std::str::from_utf8(&raw).with_context(corrupt)?.trim_end();
        if text.is_empty() {
            continue;
        }
        match decode(text) {
            Ok(line) if line.c <= after => break,
            Ok(line) => {
                tail.top = tail.top.max(line.c);
                tail.lines.push(line);
            }
            Err(e) => return Err(anyhow::Error::new(e)).with_context(corrupt),
        }
    }
    tail.lines.reverse();
    Ok(tail)
}

/// The `c` a line this layout wrote leads with (`{"c":42,…`, see
/// [`encode`]), read without decoding the rest.
fn peek_c(raw: &[u8]) -> Option<u64> {
    let rest = raw.strip_prefix(b"{\"c\":")?;
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || rest.get(digits) != Some(&b',') {
        return None;
    }
    std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()
}

/// Whether `raw` may be a line the journal indexes ([`super::journal::Entry::for_record`]):
/// a gap, or a start, move, meta change or fork. A cheap test on the
/// compact JSON's tags — a payload that only quotes one inside a string
/// has its quotes escaped, so it never matches; a false match is merely
/// decoded and dropped by the caller.
pub fn maybe_structural(raw: &[u8]) -> bool {
    const TAGS: &[&[u8]] = &[
        b"\"direction\":\"gap\"",
        b"\"kind\":\"session_started\"",
        b"\"kind\":\"parent_changed\"",
        b"\"kind\":\"session_meta_changed\"",
        b"\"kind\":\"session_forked\"",
    ];
    TAGS.iter()
        .any(|tag| raw.windows(tag.len()).any(|w| w == *tag))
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
    type Item = io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            // A line starts after the last `\n` that is not the buffer's own
            // final byte (that one ends the line we are about to yield).
            let search = self.buf.len().saturating_sub(1);
            if let Some(i) = self.buf[..search].iter().rposition(|&b| b == b'\n') {
                return Some(Ok(self.buf.split_off(i + 1)));
            }
            if self.pos == 0 {
                if self.buf.is_empty() {
                    return None;
                }
                return Some(Ok(std::mem::take(&mut self.buf)));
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
#[path = "line_tests.rs"]
mod tests;
