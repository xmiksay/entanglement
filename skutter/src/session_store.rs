//! The on-disk session store (#932): a directory per conversation under the
//! project's data dir, a JSONL file per session and a journal (#1106), its
//! listing, resume and retention. The
//! record types and the pure resume helpers stay in the library
//! (`entanglement_runtime::session_store`); callers import them from there.

use anyhow::{Context, Result};
use std::path::Path;

use entanglement_runtime::session_store::*;

mod id;
pub mod index;
pub mod journal;
pub mod layout;
mod legacy;
pub mod line;
mod listing;
pub mod locate;
pub mod lock;
mod repair;
mod resume;
mod resume_check;
mod retention;
mod revive;
mod sink;
mod store;
mod succession;
mod tail;
pub mod writer;
pub use id::path_component;
pub use listing::{first_prompt_snippet, ConversationMeta};
pub use resume::Loaded;
pub use resume_check::{check_for_resume, resume_with_mode, Fallback, LaunchMode, ResumeCheck};
pub use revive::revived_with;
pub use sink::SinkWrite;
pub use store::{Conversations, SessionStore};
pub use succession::compacted_branch;

/// Sanitizes a path for safe filesystem use.
///
/// Replaces `/` and `\` with `-`, trims leading `-`.
/// Leaves all other bytes as-is (including spaces and Unicode).
///
/// # Known limitation
///
/// This is not collision-proof. Two distinct paths can map to the same folder
/// (e.g., `/a-b` and `/a/b`). A future hash-suffix disambiguator can be added
/// without breaking reads.
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use skutter::session_store::safe_cwd_name;
/// assert_eq!(safe_cwd_name(Path::new("/mnt/nvme/agent")), "mnt-nvme-agent");
/// assert_eq!(safe_cwd_name(Path::new("/a-b")), "a-b");
/// assert_eq!(safe_cwd_name(Path::new("C:\\Users\\test")), "C:-Users-test");
/// ```
pub fn safe_cwd_name(cwd: &Path) -> String {
    let path_str = cwd.to_string_lossy();
    let mut result = path_str.replace(['/', '\\'], "-");
    result = result.trim_start_matches('-').to_string();
    result
}

/// Reads all records from a session log at `path` written without the
/// store's `c` framing — an exported or hand-made fixture; the store's own
/// files read through [`SessionStore::read`].
///
/// Distinguishes a crash-truncated *tail* (tolerated) from *interior*
/// corruption (surfaced as an error) — see #104. A final line without its
/// `\n` is the expected result of a crash mid-`append`, so it is skipped with
/// a warning even if it parses — the next append cuts it
/// ([`tail::repair_torn_tail`]), so it must not count now either. The file is
/// split on `\n` bytes before decoding, so a tail torn inside a multibyte
/// character is still just a torn tail. An unparseable terminated line with
/// any parseable line after it is a hole (partial write, bit flip) that replay
/// would silently fold over into a wrong `Context`, so it aborts the read
/// instead; one with nothing after it is tolerated like a torn tail. Blank
/// lines are noise and are ignored without affecting tail/interior detection.
///
/// A pre-0.9 log is refused whole with a [`RecordError::Unsupported`] in the
/// error chain (ADR-0275).
///
/// Gap tombstones ([`LogPayload::Gap`]) parse cleanly and are returned like any
/// other record; [`integrity_gap`] inspects them so resume can refuse.
pub fn read_path(path: &Path) -> Result<Vec<LogRecord>> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("Failed to read session file: {}", path.display()))?;
    let (lines, rest) = line::split_lines(&bytes);
    let mut records = Vec::new();
    // An unparseable line is only tolerable as the file's tail. Hold it here
    // until we know whether another (non-blank) line follows: if one does, the
    // held line was interior corruption, not a truncated tail.
    let mut pending_corrupt: Option<String> = None;

    for raw in lines {
        let line = String::from_utf8_lossy(raw);
        if line.trim().is_empty() {
            continue;
        }
        if let Some(bad) = pending_corrupt.take() {
            return Err(anyhow::anyhow!(
                "Interior corruption in session file {}: unparseable line followed by more \
                 records — the log has a hole and cannot be safely replayed (bad line: {})",
                path.display(),
                bad
            ));
        }
        let decoded = match std::str::from_utf8(raw) {
            Ok(text) => LogRecord::decode(text),
            Err(_) => {
                pending_corrupt = Some(line.into_owned());
                continue;
            }
        };
        match decoded {
            Ok(record) => records.push(record),
            // Not corruption: a whole log this release does not resume
            // (ADR-0275), refused with its own reason, tail or not. The
            // `RecordError` stays in the chain for a caller to downcast.
            Err(e @ RecordError::Unsupported) => {
                return Err(anyhow::Error::new(e))
                    .with_context(|| format!("cannot load {}", path.display()));
            }
            Err(RecordError::Corrupt(_)) => pending_corrupt = Some(line.into_owned()),
        }
    }

    if let Some(bad) = pending_corrupt {
        line::warn_torn_tail(path, bad.as_bytes());
    }
    line::warn_torn_tail(path, rest);

    Ok(records)
}

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests_delete_prune;
#[cfg(test)]
mod tests_listing;
#[cfg(test)]
mod tests_log;
#[cfg(test)]
mod tests_meta;
#[cfg(test)]
mod tests_sessions;
