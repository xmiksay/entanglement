//! Keeping a JSONL log's tail whole across a crash or a failed write.
//!
//! Records are appended one line at a time by one task, so only the last
//! write can be torn. Left alone, the next append lands after the torn bytes
//! and turns a tolerated torn *tail* into *interior* corruption that refuses
//! the whole log on resume. So a writer repairs the tail the first time it
//! opens a file in a process, and rolls a failed append back.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// A log file an append can be rolled back on — `File`, or a test double
/// that fails mid-write.
pub(crate) trait LogFile: Write {
    fn len(&self) -> io::Result<u64>;
    fn truncate(&self, len: u64) -> io::Result<()>;
}

impl LogFile for File {
    fn len(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn truncate(&self, len: u64) -> io::Result<()> {
        self.set_len(len)
    }
}

/// Write `line` (newline included) in full, or leave the file as it was: a
/// short write is cut back to the pre-write length so the next append starts
/// on a line boundary. An error means the caller must treat the tail as
/// unchecked again (repair it on its next open): the rollback may have been
/// skipped or failed.
///
/// The rollback only cuts when the file is exactly as long as our own partial
/// write left it. The conversation layout has one writer per file under a
/// flock, but two processes may still append to one pre-0.9 root file; there
/// a length that moved means another process's line landed after ours, and
/// cutting back to `before` would delete it. The torn bytes are then left for
/// the next open's tail repair instead.
pub(crate) fn append_line(file: &mut impl LogFile, line: &[u8]) -> io::Result<()> {
    debug_assert!(line.ends_with(b"\n"), "a log line ends in a newline");
    let before = file.len()?;
    let mut written = 0usize;
    let result = loop {
        if written == line.len() {
            break file.flush();
        }
        match file.write(&line[written..]) {
            Ok(0) => break Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => break Err(e),
        }
    };
    let Err(e) = result else {
        return Ok(());
    };
    let undo = match file.len() {
        Ok(len) if len == before + written as u64 => file.truncate(before),
        Ok(len) => Err(io::Error::other(format!(
            "the file grew to {len} bytes, not the {} our partial line left: \
             another writer appended, the rollback is skipped",
            before + written as u64
        ))),
        Err(e) => Err(e),
    };
    match undo {
        Ok(()) => Err(e),
        Err(undo) => Err(io::Error::new(
            e.kind(),
            format!("{e}; rolling the partial line back also failed: {undo}"),
        )),
    }
}

/// Cut `file` back to its last newline if it does not end in one (a torn
/// final line from a crash mid-append). Returns the bytes removed. `file`
/// must be readable; the cut is logged because it drops data.
pub(crate) fn repair_torn_tail(file: &mut File, path: &Path) -> io::Result<u64> {
    let len = file.metadata()?.len();
    if len == 0 || last_byte(file, len)? == b'\n' {
        return Ok(0);
    }
    let keep = last_newline_end(file, len)?;
    // Narrows (cannot close) the race with another process appending to a
    // pre-0.9 root file between our stat and the cut: a file that grew is
    // left for a later check rather than cut back over the new line.
    if file.metadata()?.len() != len {
        return Ok(0);
    }
    file.set_len(keep)?;
    tracing::warn!(
        "session log {}: cut a torn final line ({} bytes) left by an interrupted write",
        path.display(),
        len - keep
    );
    Ok(len - keep)
}

fn last_byte(file: &mut File, len: u64) -> io::Result<u8> {
    let mut b = [0u8; 1];
    file.seek(SeekFrom::Start(len - 1))?;
    file.read_exact(&mut b)?;
    Ok(b[0])
}

/// The length that keeps everything up to and including the last `\n`
/// (0 when there is none), scanning backwards in blocks so a long torn line
/// is not read whole.
fn last_newline_end(file: &mut File, len: u64) -> io::Result<u64> {
    const BLOCK: u64 = 8192;
    let mut buf = vec![0u8; BLOCK as usize];
    let mut end = len;
    while end > 0 {
        let start = end.saturating_sub(BLOCK);
        let chunk = &mut buf[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(chunk)?;
        if let Some(i) = chunk.iter().rposition(|&b| b == b'\n') {
            return Ok(start + i as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::path::PathBuf;

    fn open(path: &Path) -> File {
        OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)
            .unwrap()
    }

    #[test]
    fn a_torn_tail_is_cut_to_the_last_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, "{\"a\":1}\n{\"b\":2}\n{\"c\":").unwrap();
        let removed = repair_torn_tail(&mut open(&path), &path).unwrap();
        assert_eq!(removed, 5);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"a\":1}\n{\"b\":2}\n"
        );
    }

    #[test]
    fn a_whole_file_without_a_newline_is_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        // Longer than one scan block, so the backwards scan crosses blocks.
        std::fs::write(&path, "x".repeat(20_000)).unwrap();
        assert_eq!(repair_torn_tail(&mut open(&path), &path).unwrap(), 20_000);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }

    #[test]
    fn a_clean_or_empty_file_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        assert_eq!(repair_torn_tail(&mut open(&path), &path).unwrap(), 0);
        std::fs::write(&path, "{}\n").unwrap();
        assert_eq!(repair_torn_tail(&mut open(&path), &path).unwrap(), 0);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}\n");
    }

    #[test]
    fn a_newline_far_back_across_blocks_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let body = format!("{{}}\n{}", "y".repeat(10_000));
        std::fs::write(&path, body).unwrap();
        repair_torn_tail(&mut open(&path), &path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}\n");
    }

    /// A real file that accepts `budget` more bytes, then fails — a disk
    /// filling up mid-line.
    struct Short(File, usize);

    impl Write for Short {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.1 == 0 {
                return Err(io::Error::other("disk full"));
            }
            let n = buf.len().min(self.1);
            self.1 -= n;
            self.0.write(&buf[..n])
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    impl LogFile for Short {
        fn len(&self) -> io::Result<u64> {
            self.0.len()
        }
        fn truncate(&self, len: u64) -> io::Result<()> {
            self.0.truncate(len)
        }
    }

    /// Another process appended after our partial line: cutting back to the
    /// pre-write length would delete its line, so the rollback is skipped.
    #[test]
    fn a_rollback_is_skipped_when_another_writer_appended() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, "{\"a\":1}\n").unwrap();
        /// Writes two bytes, then another process appends and the disk fills.
        struct Racy(File, PathBuf, bool);
        impl Write for Racy {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if std::mem::replace(&mut self.2, true) {
                    let mut other = OpenOptions::new().append(true).open(&self.1)?;
                    other.write_all(b"{\"o\":1}\n")?;
                    return Err(io::Error::other("disk full"));
                }
                self.0.write(&buf[..2])
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl LogFile for Racy {
            fn len(&self) -> io::Result<u64> {
                self.0.len()
            }
            fn truncate(&self, len: u64) -> io::Result<()> {
                self.0.truncate(len)
            }
        }
        let mut f = Racy(open(&path), path.clone(), false);
        let err = append_line(&mut f, b"{\"b\":2}\n").unwrap_err();
        assert!(err.to_string().contains("rollback is skipped"), "{err}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("{\"o\":1}"),
            "the other line survives: {text}"
        );
    }

    #[test]
    fn a_failed_append_is_rolled_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, "{\"a\":1}\n").unwrap();
        let mut f = Short(open(&path), 4);
        assert!(append_line(&mut f, b"{\"b\":2}\n").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\":1}\n");
        // The next append lands on a line boundary.
        f.1 = usize::MAX;
        append_line(&mut f, b"{\"c\":3}\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"a\":1}\n{\"c\":3}\n"
        );
    }
}
