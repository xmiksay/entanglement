//! A conversation's journal (#1106): one line per structural fact — who
//! started under whom, who moved, where a gap is, the name, the fork source
//! — each carrying the `c` of the session-file line it indexes.
//!
//! It is a cache, never the source of truth: the writer appends an entry
//! after the session-file line it describes, so a crash can leave the
//! journal behind its files (a reader catches up with
//! [`super::line::scan_tail`]) but never ahead; [`rebuild`] regenerates it
//! from the session files whole, only under the conversation's write lock.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{bail, Context, Result};
use entanglement_core::{OutEvent, SessionId};
use entanglement_runtime::session_store::{LogPayload, LogRecord};
use serde::{Deserialize, Serialize};

use super::layout::session_files;
use super::line::{read_file, Line};
use super::lock::WriteLock;
use super::tail::{append_line, repair_torn_tail};

/// The journal format this release writes and reads.
pub const VERSION: u32 = 1;

/// The journal was written by a newer release. Never rebuilt over or cut:
/// the conversation is that release's, and this one leaves it alone.
#[derive(Debug)]
pub struct NewerJournal {
    pub version: u32,
}

impl std::fmt::Display for NewerJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "conversation journal is format version {}; this release reads {VERSION} \
             — open it with a newer skutter",
            self.version
        )
    }
}

impl std::error::Error for NewerJournal {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    /// The first line: which format, which conversation.
    Conversation {
        version: u32,
        id: SessionId,
        ts: u64,
    },
    /// A `SessionStarted` — again on every resume of the session.
    Started {
        c: u64,
        ts: u64,
        session: SessionId,
        parent: Option<SessionId>,
        predecessor: Option<SessionId>,
        root: bool,
    },
    /// A `ParentChanged`: `session` now lives under `parent`.
    Moved {
        c: u64,
        session: SessionId,
        parent: SessionId,
    },
    /// A `Gap` tombstone written into each of `sessions`' files.
    Gap {
        c: u64,
        dropped: u64,
        sessions: Vec<SessionId>,
    },
    /// A `SessionMetaChanged` that set `session`'s display name.
    Named {
        c: u64,
        session: SessionId,
        name: String,
    },
    /// A `SessionForked`: `session` is a copy of `from`'s history.
    ForkedFrom {
        c: u64,
        session: SessionId,
        from: SessionId,
    },
    /// A writer closed cleanly with every line up to `c` indexed: the
    /// conversation's high-water mark, so the next open's catch-up reads only
    /// each file's last line. No structure of its own.
    Closed { c: u64 },
}

impl Entry {
    /// The indexed line's `c`; `None` for the header.
    pub fn c(&self) -> Option<u64> {
        match self {
            Self::Conversation { .. } => None,
            Self::Started { c, .. }
            | Self::Moved { c, .. }
            | Self::Gap { c, .. }
            | Self::Named { c, .. }
            | Self::ForkedFrom { c, .. }
            | Self::Closed { c } => Some(*c),
        }
    }

    /// The journal entry a written session-file line calls for, if any.
    pub fn for_line(line: &Line) -> Option<Self> {
        Self::for_record(line.c, &line.record)
    }

    /// The journal entry `record`, written at `c`, calls for, if any.
    pub fn for_record(c: u64, record: &LogRecord) -> Option<Self> {
        match &record.payload {
            LogPayload::Gap { dropped } => Some(Self::Gap {
                c,
                dropped: *dropped,
                sessions: vec![record.session.clone()],
            }),
            LogPayload::Out(ev) => Self::for_event(c, record.ts, ev),
            _ => None,
        }
    }

    fn for_event(c: u64, ts: u64, ev: &OutEvent) -> Option<Self> {
        Some(match ev {
            OutEvent::SessionStarted {
                session,
                parent,
                predecessor,
                root,
                ..
            } => Self::Started {
                c,
                ts,
                session: session.clone(),
                parent: parent.clone(),
                predecessor: predecessor.clone(),
                root: *root,
            },
            OutEvent::ParentChanged { session, parent } => Self::Moved {
                c,
                session: session.clone(),
                parent: parent.clone(),
            },
            OutEvent::SessionMetaChanged {
                session,
                name: Some(name),
                ..
            } => Self::Named {
                c,
                session: session.clone(),
                name: name.clone(),
            },
            OutEvent::SessionForked {
                session,
                forked_from,
                ..
            } => Self::ForkedFrom {
                c,
                session: session.clone(),
                from: forked_from.clone(),
            },
            _ => return None,
        })
    }
}

/// The header line for conversation `id`.
pub fn header(id: &SessionId, ts: u64) -> Entry {
    Entry::Conversation {
        version: VERSION,
        id: id.clone(),
        ts,
    }
}

/// An open journal file, appended to by the conversation's writer.
pub struct Journal {
    file: File,
}

impl Journal {
    /// Open (creating) the journal at `path`; a new or empty one gets the
    /// header for `id`, a torn tail from a crash is cut first.
    pub fn open(path: &Path, id: &SessionId, ts: u64) -> Result<Self> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)
            .with_context(|| format!("Failed to open journal: {}", path.display()))?;
        repair_torn_tail(&mut file, path)
            .with_context(|| format!("Failed to repair journal tail: {}", path.display()))?;
        let mut journal = Self { file };
        let empty = journal.file.metadata().map(|m| m.len() == 0);
        if empty.with_context(|| format!("Failed to stat journal: {}", path.display()))? {
            journal.append(&header(id, ts))?;
        }
        Ok(journal)
    }

    pub fn append(&mut self, entry: &Entry) -> Result<()> {
        let mut line = serde_json::to_vec(entry).context("Failed to serialize journal entry")?;
        line.push(b'\n');
        append_line(&mut self.file, &line).context("Failed to append to the journal")
    }
}

/// Refuse the journal at `path` if a newer release wrote it ([`NewerJournal`]).
/// Only the header line is read; a missing or unreadable journal passes — it
/// is rebuilt, which is ours to do only when the header is not newer.
pub fn check_version(path: &Path) -> Result<()> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("Failed to open {}", path.display())),
    };
    let mut first = String::new();
    BufReader::new(file)
        .read_line(&mut first)
        .with_context(|| format!("Failed to read journal: {}", path.display()))?;
    #[derive(Deserialize)]
    struct Header {
        kind: String,
        version: u32,
    }
    match serde_json::from_str::<Header>(&first) {
        Ok(h) if h.kind == "conversation" && h.version > VERSION => {
            Err(anyhow::Error::new(NewerJournal { version: h.version }))
                .with_context(|| format!("cannot open {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Every entry of the journal at `path`, header first. A torn final line is
/// skipped. A newer release's journal is a [`NewerJournal`] error the caller
/// must pass on; an interior bad line, a missing header, another
/// conversation's header or an older version is an error the writer answers
/// by [`rebuild`]ing.
pub fn read(path: &Path, id: &SessionId) -> Result<Vec<Entry>> {
    check_version(path)?;
    let file =
        File::open(path).with_context(|| format!("Failed to open journal: {}", path.display()))?;
    let mut entries = Vec::new();
    let mut held_bad = false;
    for raw in BufReader::new(file).lines() {
        let raw = raw.with_context(|| format!("Failed to read journal: {}", path.display()))?;
        if raw.trim().is_empty() {
            continue;
        }
        if held_bad {
            bail!("Interior corruption in journal {}", path.display());
        }
        match serde_json::from_str::<Entry>(&raw) {
            Ok(entry) => entries.push(entry),
            Err(_) => held_bad = true,
        }
    }
    match entries.first() {
        Some(Entry::Conversation {
            version, id: got, ..
        }) if got == id => {
            if *version != VERSION {
                bail!(
                    "journal {} is format version {version}; this release reads {VERSION}",
                    path.display()
                );
            }
        }
        Some(Entry::Conversation { id: got, .. }) => {
            bail!(
                "journal {} belongs to conversation {got}, not {id}",
                path.display()
            )
        }
        _ => bail!("journal {} has no header", path.display()),
    }
    Ok(entries)
}

/// The journal of conversation dir `dir` regenerated from its session files:
/// the header, then one entry per indexed line in `c` order.
pub fn rebuild_entries(dir: &Path, id: &SessionId, ts: u64) -> Result<Vec<Entry>> {
    let mut lines = Vec::new();
    for (_, path) in session_files(dir)? {
        lines.extend(read_file(&path)?);
    }
    lines.sort_by_key(|l| l.c);
    let mut entries = vec![header(id, ts)];
    entries.extend(lines.iter().filter_map(Entry::for_line));
    Ok(entries)
}

/// Regenerate the journal at `path` from conversation dir `dir`, replacing
/// it atomically (a temp file renamed over it), and return its entries.
/// Writer-only: `_lock` proves the caller holds the conversation, so no other
/// writer's appends land on the inode being replaced. Readers fold
/// [`rebuild_entries`] in memory instead.
pub(crate) fn rebuild(
    dir: &Path,
    path: &Path,
    id: &SessionId,
    ts: u64,
    _lock: &WriteLock,
) -> Result<Vec<Entry>> {
    let entries = rebuild_entries(dir, id, ts)?;
    let mut body = Vec::new();
    for entry in &entries {
        body.extend(serde_json::to_vec(entry).context("Failed to serialize journal entry")?);
        body.push(b'\n');
    }
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, body)
        .with_context(|| format!("Failed to write journal: {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("Failed to replace journal: {}", path.display()))?;
    tracing::info!("rebuilt conversation journal {}", path.display());
    Ok(entries)
}

#[cfg(test)]
#[path = "journal_tests.rs"]
mod tests;
