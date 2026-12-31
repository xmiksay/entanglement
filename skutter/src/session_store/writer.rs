//! The writing side of one conversation (#1106): `c` allocation, the
//! cross-process lock, the `.dirty` marker, repair after an unclean death,
//! and the open session files.
//!
//! One [`ConvWriter`] per conversation per process, driven by the single
//! persistence task, so every write is serial and only the last one can be
//! torn. Durability matches the old store: no fsync.

use std::collections::{HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use entanglement_core::{OutEvent, SessionId};
use entanglement_runtime::session_store::{LogPayload, LogRecord};

use super::index::{lines_after, Index};
use super::journal::{self, Entry, Journal};
use super::layout::{session_file_name, session_files, Layout};
use super::line::{decode, encode};
use super::tail::{append_line, repair_torn_tail};

/// Session files kept open at once per conversation; the least recently
/// written is closed past it (a long conversation spawns many sub-agents).
pub const OPEN_FILES_CAP: usize = 32;

/// Another process holds the conversation's lock. Downcast an open error to
/// this to tell "open in another skutter" from an I/O failure.
#[derive(Debug)]
pub struct Locked {
    pub conv: SessionId,
}

impl std::fmt::Display for Locked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "conversation {} is open in another skutter", self.conv)
    }
}

impl std::error::Error for Locked {}

pub struct ConvWriter {
    conv: SessionId,
    dir: PathBuf,
    dirty: PathBuf,
    /// Holds the exclusive flock for the writer's whole life; closing the
    /// file (on drop, or by the OS when the process dies) releases it.
    _lock: fd_lock::RwLock<File>,
    journal: Journal,
    index: Index,
    next_c: u64,
    /// Most recently written last.
    files: VecDeque<(SessionId, File)>,
    files_cap: usize,
    /// Files whose tail this writer has checked once.
    checked: HashSet<SessionId>,
    /// Sessions this process appended to — where a `Gap` fans out.
    touched: HashSet<SessionId>,
}

impl ConvWriter {
    /// Take conversation `conv` for writing: lock it (a [`Locked`] error if
    /// another process has it), repair it if its last writer died
    /// uncleanly, bring its journal up to date and mark it dirty.
    pub fn open(layout: &Layout, conv: &SessionId) -> Result<Self> {
        let dir = layout.create_conv_dir(conv)?;
        let lock = take_lock(&layout.lock_file(conv)?, conv)?;
        let dirty = layout.dirty_marker(conv)?;
        let journal_path = layout.journal(conv)?;
        // Holding the lock, a `.dirty` marker can only be a dead writer's.
        let unclean = dirty.exists();
        if unclean {
            contiguity_cut(&dir)?;
        }
        File::create(&dirty).with_context(|| format!("Failed to create {}", dirty.display()))?;
        let entries = load_journal(&dir, &journal_path, conv, unclean)?;
        let mut index = Index::from_entries(conv, &entries)?;
        let mut journal = Journal::open(&journal_path, conv, now_ms())?;
        let journal_c = index.last_c;
        let mut next_c = journal_c + 1;
        for line in lines_after(&dir, journal_c)? {
            next_c = next_c.max(line.c + 1);
            if let Some(entry) = Entry::for_line(&line) {
                index.fold(&entry)?;
                journal.append(&entry)?;
            }
        }
        Ok(Self {
            conv: conv.clone(),
            dir,
            dirty,
            _lock: lock,
            journal,
            index,
            next_c,
            files: VecDeque::new(),
            files_cap: OPEN_FILES_CAP,
            checked: HashSet::new(),
            touched: HashSet::new(),
        })
    }

    pub fn conv(&self) -> &SessionId {
        &self.conv
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    /// The `c` the next successful write takes.
    pub fn next_c(&self) -> u64 {
        self.next_c
    }

    /// Append `record` to `session`'s file under the next `c`, then index it.
    /// A failed write leaves the file as it was and takes no `c`. A failed
    /// journal append is only logged: the journal is a cache the next open
    /// catches up from the session files.
    pub fn append(&mut self, session: &SessionId, record: &LogRecord) -> Result<u64> {
        let c = self.write_line(session, record)?;
        if let Some(entry) = Entry::for_record(c, record) {
            self.index_entry(&entry);
        }
        if let LogPayload::Out(
            OutEvent::SessionEnded { session: s, .. }
            | OutEvent::SessionHibernated { session: s, .. },
        ) = &record.payload
        {
            self.close(s);
        }
        Ok(c)
    }

    /// A `Gap` of `dropped` records written into every session file this
    /// process appended to, each line under its own `c` and naming its
    /// file's session, plus one journal entry for all of them. Every file is
    /// tried; the first failure is returned after the rest.
    pub fn append_gap(&mut self, dropped: u64) -> Result<()> {
        let mut last_c = None;
        let mut written = Vec::new();
        let mut failure = None;
        let mut touched: Vec<_> = self.touched.iter().cloned().collect();
        touched.sort_by(|a, b| a.0.cmp(&b.0));
        for session in touched {
            let record = LogRecord::new(session.clone(), LogPayload::Gap { dropped });
            match self.write_line(&session, &record) {
                Ok(c) => {
                    last_c = Some(c);
                    written.push(session);
                }
                Err(e) => {
                    failure.get_or_insert(e);
                }
            }
        }
        // The entry takes the last line's `c`, so a reopen's catch-up (past
        // the journal's last `c`) does not index the fan-out again.
        if let Some(c) = last_c {
            self.index_entry(&Entry::Gap {
                c,
                dropped,
                sessions: written,
            });
        }
        failure.map_or(Ok(()), Err)
    }

    /// Close `session`'s file handle (it ended or hibernated); a later
    /// write reopens it.
    pub fn close(&mut self, session: &SessionId) {
        self.files.retain(|(s, _)| s != session);
    }

    pub fn open_files(&self) -> usize {
        self.files.len()
    }

    #[cfg(test)]
    pub(crate) fn set_open_files_cap(&mut self, cap: usize) {
        self.files_cap = cap.max(1);
    }

    fn write_line(&mut self, session: &SessionId, record: &LogRecord) -> Result<u64> {
        let c = self.next_c;
        let line = encode(c, record)?;
        let path = self.dir.join(session_file_name(session)?);
        let file = self.file(session, &path)?;
        append_line(file, &line)
            .with_context(|| format!("Failed to write to session file: {}", path.display()))?;
        self.next_c += 1;
        self.touched.insert(session.clone());
        Ok(c)
    }

    fn index_entry(&mut self, entry: &Entry) {
        if let Err(e) = self.index.fold(entry) {
            tracing::warn!(conv = %self.conv, "conversation index: {e:#}");
        }
        if let Err(e) = self.journal.append(entry) {
            tracing::warn!(conv = %self.conv, "conversation journal behind its files: {e:#}");
        }
    }

    /// `session`'s open file, opened (and its tail checked, once) if needed.
    fn file(&mut self, session: &SessionId, path: &Path) -> Result<&mut File> {
        if let Some(i) = self.files.iter().position(|(s, _)| s == session) {
            let entry = self
                .files
                .remove(i)
                .expect("invariant: index from position");
            self.files.push_back(entry);
        } else {
            let mut file = OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(path)
                .with_context(|| format!("Failed to open session file: {}", path.display()))?;
            if self.checked.insert(session.clone()) {
                repair_torn_tail(&mut file, path).with_context(|| {
                    format!("Failed to repair session file tail: {}", path.display())
                })?;
            }
            if self.files.len() >= self.files_cap {
                self.files.pop_front();
            }
            self.files.push_back((session.clone(), file));
        }
        let (_, file) = self.files.back_mut().expect("invariant: just pushed");
        Ok(file)
    }
}

/// A clean shutdown: the files end on line boundaries and the journal is
/// caught up, so the next writer may skip the contiguity scan.
impl Drop for ConvWriter {
    fn drop(&mut self) {
        self.files.clear();
        if let Err(e) = std::fs::remove_file(&self.dirty) {
            tracing::warn!("could not remove {}: {e}", self.dirty.display());
        }
    }
}

/// Whether another holder has the lock at `lock_path` (another process, or
/// a writer in this one). A missing lock file is unlocked.
pub fn held_elsewhere(lock_path: &Path) -> Result<bool> {
    let file = match OpenOptions::new().write(true).open(lock_path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("Failed to open {}", lock_path.display())),
    };
    let mut lock = fd_lock::RwLock::new(file);
    let probe = lock.try_write().map(drop);
    match probe {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(true),
        Err(e) => Err(e).with_context(|| format!("Failed to probe {}", lock_path.display())),
    }
}

fn take_lock(path: &Path, conv: &SessionId) -> Result<fd_lock::RwLock<File>> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("Failed to open lock file: {}", path.display()))?;
    let mut lock = fd_lock::RwLock::new(file);
    // The guard would unlock on drop; the lock must outlive this call and is
    // released when the file closes instead.
    let taken = lock.try_write().map(std::mem::forget);
    match taken {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            return Err(anyhow::Error::new(Locked { conv: conv.clone() }));
        }
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to lock {}", path.display()));
        }
    }
    Ok(lock)
}

/// The journal's entries — rebuilt from the session files after an unclean
/// death (a cut may have removed indexed lines), when it is missing beside
/// existing files, or when it does not read.
fn load_journal(dir: &Path, path: &Path, conv: &SessionId, unclean: bool) -> Result<Vec<Entry>> {
    if !path.exists() && session_files(dir)?.is_empty() {
        return Ok(vec![journal::header(conv, now_ms())]);
    }
    if !unclean && path.exists() {
        match journal::read(path, conv) {
            Ok(entries) => return Ok(entries),
            Err(e) => tracing::warn!("{e:#}; rebuilding it from the session files"),
        }
    }
    journal::rebuild(dir, path, conv, now_ms())
}

/// After an unclean death: keep only the conversation-wide prefix of `c`
/// that every write completed (`1..=k` all present), cutting each session
/// file at its first line past `k`. Serial writes make anything past the
/// first missing `c` an orphan of a lost write. Returns the lines cut.
pub fn contiguity_cut(dir: &Path) -> Result<usize> {
    let files = session_files(dir)?;
    let mut per_file = Vec::new();
    let mut all = Vec::new();
    for (_, path) in &files {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("Failed to open session file: {}", path.display()))?;
        repair_torn_tail(&mut file, path)?;
        let offsets = line_offsets(path)?;
        all.extend(offsets.iter().map(|(_, c)| *c));
        per_file.push((path, file, offsets));
    }
    all.sort_unstable();
    all.dedup();
    let keep = all
        .iter()
        .enumerate()
        .take_while(|(i, c)| **c == *i as u64 + 1)
        .count() as u64;
    let mut cut = 0;
    for (path, file, offsets) in per_file {
        let Some(at) = offsets.iter().position(|(_, c)| *c > keep) else {
            continue;
        };
        cut += offsets.len() - at;
        file.set_len(offsets[at].0)
            .with_context(|| format!("Failed to cut {}", path.display()))?;
        tracing::error!(
            "session log {}: cut {} line(s) past c={keep} left by an unclean shutdown",
            path.display(),
            offsets.len() - at
        );
    }
    Ok(cut)
}

/// Each line's start offset and `c`. An undecodable line is an error: the
/// tail was repaired just before, so it is interior corruption.
fn line_offsets(path: &Path) -> Result<Vec<(u64, u64)>> {
    let file = File::open(path)
        .with_context(|| format!("Failed to open session file: {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut out = Vec::new();
    let mut offset = 0u64;
    let mut raw = String::new();
    loop {
        raw.clear();
        let n = reader
            .read_line(&mut raw)
            .with_context(|| format!("Failed to read session file: {}", path.display()))?;
        if n == 0 {
            break;
        }
        if !raw.trim().is_empty() {
            let line = decode(raw.trim_end())
                .map_err(anyhow::Error::new)
                .with_context(|| {
                    format!("Interior corruption in session file {}", path.display())
                })?;
            out.push((offset, line.c));
        }
        offset += n as u64;
    }
    Ok(out)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
