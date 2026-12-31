//! Deleting a conversation and pruning old ones (#1108): both remove whole
//! conversation directories (backups included) and refuse one a writer has
//! open, holding its lock across the removal. Pre-0.9 files directly under the store are never touched.

use std::path::Path;
use std::time::SystemTime;

use anyhow::{bail, Context, Result};
use entanglement_core::SessionId;

use super::index::Index;
use super::layout::{Layout, LOCK};
use super::lock::{try_lock, Locked};
use super::SessionStore;

impl SessionStore {
    /// Delete the conversation `id` names — its own id or its head's — with
    /// its backups. **The caller must not pass a live session id**: the store
    /// has no notion of the TUI's live set; the modal that does guards it.
    ///
    /// # Errors
    ///
    /// When no conversation is found (a stale UI row is surfaced, not
    /// ignored), when `id` is any other session of one, when a writer has it
    /// open, or when the removal fails.
    pub fn delete(&self, id: &SessionId) -> Result<()> {
        let layout = self.require_layout()?;
        let conv = if layout.conv_dir(id)?.is_dir() {
            id.clone()
        } else {
            let conv = self
                .conversation_of(id)?
                .with_context(|| format!("no session log for `{id}`"))?;
            let head = Index::load(&layout, &conv)?.head();
            if head.as_ref() != Some(id) {
                bail!("session `{id}` is part of conversation `{conv}`; delete that instead");
            }
            conv
        };
        // Held across the removal: a writer (here or in another skutter)
        // cannot open the conversation under it, and one that opened its
        // `.lock` before finds it gone once it gets the lock.
        let _lock = match try_lock(&layout.lock_file(&conv)?, &conv) {
            Ok(lock) => lock,
            Err(e) => match e.downcast_ref::<Locked>() {
                Some(Locked { here: true, .. }) => {
                    bail!("conversation `{conv}` is open in this skutter")
                }
                Some(Locked { here: false, .. }) => {
                    bail!("conversation `{conv}` is open in another skutter")
                }
                None => return Err(e),
            },
        };
        let dir = layout.conv_dir(&conv)?;
        std::fs::remove_dir_all(&dir)
            .with_context(|| format!("Failed to delete conversation: {}", dir.display()))?;
        self.conversations().locator.forget(&conv);
        Ok(())
    }

    /// Remove every conversation whose newest file is older than
    /// `retention_days` (Issue 4, Phase 4.2). Scope is **this store's
    /// directory only** — for [`for_cwd`](Self::for_cwd) the current
    /// project's. Stat-only: no file is read. A conversation a writer holds
    /// is skipped, and an unreadable entry is logged and skipped — startup
    /// must not fail because pruning couldn't happen. Returns the count
    /// removed.
    pub fn prune(&self, retention_days: u64) -> Result<usize> {
        let layout = self.require_layout()?;
        let cutoff = SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(retention_days * 86_400))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut removed = 0usize;
        for conv in layout.conversations()? {
            match prune_one(&layout, &conv, cutoff) {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(e) => tracing::warn!("session prune: skipping {conv}: {e:#}"),
            }
        }
        Ok(removed)
    }
}

/// Remove `conv` when nothing in it is newer than `cutoff` and no writer
/// holds it; `true` when removed.
fn prune_one(layout: &Layout, conv: &SessionId, cutoff: SystemTime) -> Result<bool> {
    let dir = layout.conv_dir(conv)?;
    if newest_mtime(&dir)? > cutoff {
        return Ok(false);
    }
    // Held across the removal, like `delete`; a writer anywhere skips it.
    let _lock = match try_lock(&layout.lock_file(conv)?, conv) {
        Ok(lock) => lock,
        Err(e) if e.downcast_ref::<Locked>().is_some() => return Ok(false),
        Err(e) => return Err(e),
    };
    // Again under the lock: a writer may have appended since the first look.
    if newest_mtime(&dir)? > cutoff {
        return Ok(false);
    }
    std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
    tracing::info!("session prune: removed stale {}", dir.display());
    Ok(true)
}

/// The newest mtime of the entries of `dir` and of those one level below
/// its subdirectories (`sessions/`, `backups/`) — every file an append or a
/// backup touches. The directory itself and its `.lock` are left out: taking
/// the lock (which may create the file) must not make a conversation look
/// fresh to the re-check under it.
fn newest_mtime(dir: &Path) -> Result<SystemTime> {
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified());
    let mut newest = SystemTime::UNIX_EPOCH;
    let entries = std::fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))?;
    for entry in entries.flatten() {
        if entry.file_name() == LOCK {
            continue;
        }
        let path = entry.path();
        if let Ok(t) = mtime(&path) {
            newest = newest.max(t);
        }
        if path.is_dir() {
            for sub in std::fs::read_dir(&path)?.flatten() {
                if let Ok(t) = mtime(&sub.path()) {
                    newest = newest.max(t);
                }
            }
        }
    }
    Ok(newest)
}
