//! The writing side of one conversation (#1106): `c` allocation, the
//! cross-process lock ([`super::lock`], advisory — read its caveats), the
//! `.dirty` marker, repair after an unclean death, and the open session
//! files.
//!
//! One [`ConvWriter`] per conversation per process, driven by the single
//! persistence task, so every write is serial and only the last one can be
//! torn. Durability matches the old store: no fsync.
//!
//! `.dirty` exists while a writer has the conversation open; its content is
//! empty, or `stale` once a journal append failed and the in-process rebuild
//! did not repair it — readers then fold the session files instead of the
//! journal, and the next writer rebuilds it.

use std::collections::{HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use entanglement_core::{OutEvent, SessionId};
use entanglement_runtime::session_store::{LogPayload, LogRecord};

use super::index::Index;
use super::journal::{self, Entry, Journal};
use super::layout::{session_file_name, session_files, sessions_dir, Layout};
use super::line::encode;
use super::lock::{take_lock, WriteLock};
use super::repair::contiguity_cut;
use super::tail::{append_line, repair_torn_tail};

/// Session files kept open at once per conversation; the least recently
/// written is closed past it (a long conversation spawns many sub-agents).
pub const OPEN_FILES_CAP: usize = 32;

const STALE: &[u8] = b"stale\n";

/// Whether the `.dirty` marker at `path` says the journal is stale.
pub fn dirty_is_stale(path: &Path) -> bool {
    std::fs::read(path).is_ok_and(|b| b.starts_with(b"stale"))
}

pub struct ConvWriter {
    conv: SessionId,
    dir: PathBuf,
    dirty: PathBuf,
    journal_path: PathBuf,
    lock: WriteLock,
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
    /// A journal append failed and the rebuild did not fix it yet: the
    /// journal misses an entry, so `.dirty` stays (marked `stale`) and the
    /// next open rebuilds.
    stale: bool,
    /// The journal already ends in `Closed` at this `c`: a writer that wrote
    /// nothing does not repeat it.
    closed_at: Option<u64>,
    #[cfg(test)]
    fail_journal: bool,
}

impl std::fmt::Debug for ConvWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConvWriter")
            .field("conv", &self.conv)
            .field("next_c", &self.next_c)
            .field("stale", &self.stale)
            .finish_non_exhaustive()
    }
}

impl ConvWriter {
    /// Take conversation `conv` for writing: lock it (a
    /// [`Locked`](super::lock::Locked) error if this or another process has
    /// it), refuse a newer release's journal, repair it if its last writer
    /// died uncleanly, bring its journal up to date and mark it dirty.
    ///
    /// `.dirty` is created last, once nothing can fail: a failed open leaves
    /// none of its own behind (a dead writer's marker stays, for the next
    /// open to repair).
    pub fn open(layout: &Layout, conv: &SessionId) -> Result<Self> {
        let dir = layout.create_conv_dir(conv)?;
        let lock = take_lock(&layout.lock_file(conv)?, conv)?;
        let journal_path = layout.journal(conv)?;
        journal::check_version(&journal_path)?;
        let dirty = layout.dirty_marker(conv)?;
        // Holding the lock, a `.dirty` marker can only be a dead (or stale)
        // writer's.
        let unclean = dirty.exists();
        if unclean {
            contiguity_cut(&dir)?;
        }
        let entries = load_journal(&dir, &journal_path, conv, unclean, &lock)?;
        let mut index = Index::from_entries(conv, &entries)?;
        let mut journal = Journal::open(&journal_path, conv, now_ms())?;
        let missing = index.catch_up(&dir)?;
        for entry in &missing {
            journal.append(entry)?;
        }
        let closed_at = match entries.last() {
            Some(Entry::Closed { c }) if missing.is_empty() && *c == index.last_c => Some(*c),
            _ => None,
        };
        let next_c = index.last_c + 1;
        File::create(&dirty).with_context(|| format!("Failed to create {}", dirty.display()))?;
        Ok(Self {
            conv: conv.clone(),
            dir,
            dirty,
            journal_path,
            lock,
            journal,
            index,
            next_c,
            files: VecDeque::new(),
            files_cap: OPEN_FILES_CAP,
            checked: HashSet::new(),
            touched: HashSet::new(),
            stale: false,
            closed_at,
            #[cfg(test)]
            fail_journal: false,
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
    /// journal append does not fail the write (the line is on disk): the
    /// journal is rebuilt in place, else left marked stale for the next open.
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
    /// process appended to — or, before any, into `routed`'s (the session
    /// the tap routed the gap to) — each line under its own `c` and naming
    /// its file's session, plus one journal entry for all of them. Every
    /// file is tried; the first failure is returned after the rest.
    pub fn append_gap(&mut self, routed: &SessionId, dropped: u64) -> Result<()> {
        let mut last_c = None;
        let mut written = Vec::new();
        let mut failure = None;
        let mut targets: Vec<_> = self.touched.iter().cloned().collect();
        if targets.is_empty() {
            targets.push(routed.clone());
        }
        targets.sort_by(|a, b| a.0.cmp(&b.0));
        for session in targets {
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

    #[cfg(test)]
    pub(crate) fn fail_journal_appends(&mut self, fail: bool) {
        self.fail_journal = fail;
    }

    fn write_line(&mut self, session: &SessionId, record: &LogRecord) -> Result<u64> {
        let c = self.next_c;
        let line = encode(c, record)?;
        let path = sessions_dir(&self.dir).join(session_file_name(session)?);
        let file = self.file(session, &path)?;
        if let Err(e) = append_line(file, &line) {
            // The rollback may have failed: reopen and re-check the tail
            // before the next line lands after torn bytes.
            self.close(session);
            self.checked.remove(session);
            return Err(e)
                .with_context(|| format!("Failed to write to session file: {}", path.display()));
        }
        self.next_c += 1;
        self.touched.insert(session.clone());
        Ok(c)
    }

    /// Fold `entry` and journal it. A lost journal entry must not stay lost:
    /// a later entry would raise the journal's last `c` past it and the next
    /// catch-up (which starts there) would never see it. So a failure
    /// rebuilds the journal from the session files now, and until that
    /// works the writer is stale — `.dirty` says so and survives `Drop`.
    fn index_entry(&mut self, entry: &Entry) {
        if let Err(e) = self.index.fold(entry) {
            tracing::warn!(conv = %self.conv, "conversation index: {e:#}");
        }
        if !self.stale {
            match self.journal_append(entry) {
                Ok(()) => return,
                Err(e) => {
                    tracing::warn!(conv = %self.conv, "conversation journal append failed: {e:#}");
                    self.stale = true;
                    if let Err(e) = std::fs::write(&self.dirty, STALE) {
                        tracing::warn!("could not mark {} stale: {e}", self.dirty.display());
                    }
                }
            }
        }
        // The rebuild reads every session file, the line just written
        // included, so it covers `entry` too.
        self.rebuild_journal();
    }

    fn journal_append(&mut self, entry: &Entry) -> Result<()> {
        #[cfg(test)]
        if self.fail_journal {
            anyhow::bail!("injected journal failure");
        }
        self.journal.append(entry)
    }

    fn rebuild_journal(&mut self) {
        let rebuilt = journal::rebuild(
            &self.dir,
            &self.journal_path,
            &self.conv,
            now_ms(),
            &self.lock,
        )
        .and_then(|_| Journal::open(&self.journal_path, &self.conv, now_ms()));
        match rebuilt {
            Ok(journal) => {
                self.journal = journal;
                self.stale = false;
                if let Err(e) = File::create(&self.dirty) {
                    tracing::warn!("could not clear {}: {e}", self.dirty.display());
                }
            }
            Err(e) => tracing::warn!(
                conv = %self.conv,
                "conversation journal stays stale until the next open: {e:#}"
            ),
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
            if !self.checked.contains(session) {
                repair_torn_tail(&mut file, path).with_context(|| {
                    format!("Failed to repair session file tail: {}", path.display())
                })?;
                self.checked.insert(session.clone());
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
/// caught up, so it gets the high-water [`Entry::Closed`] (the next open's
/// catch-up reads only each file's last line) and `.dirty` goes. A stale
/// writer keeps `.dirty` so the next open rebuilds.
impl Drop for ConvWriter {
    fn drop(&mut self) {
        self.files.clear();
        if self.stale {
            tracing::warn!(
                "{} kept: the conversation journal is stale and is rebuilt on the next open",
                self.dirty.display()
            );
            return;
        }
        let last = self.next_c - 1;
        if last > 0 && self.closed_at != Some(last) {
            if let Err(e) = self.journal_append(&Entry::Closed { c: last }) {
                tracing::warn!(conv = %self.conv, "no high-water mark: {e:#}");
            }
        }
        if let Err(e) = std::fs::remove_file(&self.dirty) {
            tracing::warn!("could not remove {}: {e}", self.dirty.display());
        }
    }
}

/// The journal's entries — rebuilt from the session files after an unclean
/// death (a cut may have removed indexed lines), when it is missing beside
/// existing files, or when it does not read. A newer release's journal was
/// refused before this.
fn load_journal(
    dir: &Path,
    path: &Path,
    conv: &SessionId,
    unclean: bool,
    lock: &WriteLock,
) -> Result<Vec<Entry>> {
    if !path.exists() && session_files(dir)?.is_empty() {
        return Ok(vec![journal::header(conv, now_ms())]);
    }
    if !unclean && path.exists() {
        match journal::read(path, conv) {
            Ok(entries) => return Ok(entries),
            Err(e) => tracing::warn!("{e:#}; rebuilding it from the session files"),
        }
    }
    journal::rebuild(dir, path, conv, now_ms(), lock)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
#[path = "writer_journal_tests.rs"]
mod journal_tests;
#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
