//! Opening a [`ConvWriter`]: lock, repair, journal catch-up, `.dirty`.

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use entanglement_core::SessionId;

use super::super::index::Index;
use super::super::journal::{self, Entry, Journal};
use super::super::layout::{session_files, Layout};
use super::super::lock::{take_lock, WriteLock};
use super::super::repair::contiguity_cut;
use super::{now_ms, ConvWriter, OPEN_FILES_CAP};

impl ConvWriter {
    /// Take conversation `conv` for writing: lock it (a
    /// [`Locked`](super::super::lock::Locked) error if this or another process has
    /// it), refuse a newer release's journal, repair it if its last writer
    /// died uncleanly, bring its journal up to date and mark it dirty.
    ///
    /// `.dirty` is created last, once nothing can fail: a failed open leaves
    /// none of its own behind (a dead writer's marker stays, for the next
    /// open to repair).
    pub fn open(layout: &Layout, conv: &SessionId) -> Result<Self> {
        Self::open_with(layout, conv, true)
    }

    /// [`open`](Self::open) for a conversation that must already be on disk
    /// (a session placed in it before, or found there): one deleted or
    /// pruned meanwhile is an error, never silently re-created with only
    /// the records that follow.
    pub fn reopen(layout: &Layout, conv: &SessionId) -> Result<Self> {
        Self::open_with(layout, conv, false)
    }

    fn open_with(layout: &Layout, conv: &SessionId, create: bool) -> Result<Self> {
        let dir = if create {
            layout.create_conv_dir(conv)?
        } else {
            ensure_on_disk(layout, conv)?
        };
        let lock = take_lock(&layout.lock_file(conv)?, conv)?;
        if !create {
            // Again under the lock: a delete or prune holds it across the
            // removal, so this answer stays true while we write.
            ensure_on_disk(layout, conv)?;
        }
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
            live: HashSet::new(),
            gap_end: None,
            idle: false,
            #[cfg(test)]
            fail_journal: false,
            #[cfg(test)]
            crashed: false,
        })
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

/// `conv`'s directory, when it holds a journal or a session file — else the
/// conversation is gone (deleted or pruned) and must not be re-created.
fn ensure_on_disk(layout: &Layout, conv: &SessionId) -> Result<PathBuf> {
    let dir = layout.conv_dir(conv)?;
    if layout.journal(conv)?.is_file() || !session_files(&dir)?.is_empty() {
        return Ok(dir);
    }
    anyhow::bail!(
        "conversation `{conv}` is no longer on disk (deleted or pruned by another skutter?); \
         not re-creating it with only the records that follow"
    )
}
