//! Deleting a conversation and pruning old ones (#1108): both remove whole
//! conversation directories (backups included) and refuse one a writer has
//! open. Holding its lock, the directory is first renamed into the store's
//! `trash/` ([`remove_locked`]) and only then removed: a writer waiting on
//! the lock finds the conversation already gone, rather than its `.lock`
//! unlinked mid-removal and re-created beside files not yet removed.
//! Pre-0.9 files directly under the store are never touched
//! ([`super::legacy`]).

use std::path::Path;
use std::time::SystemTime;

use anyhow::{bail, Context, Result};
use entanglement_core::SessionId;

use super::id::path_component;
use super::index::Index;
use super::layout::{Layout, LOCK};
use super::lock::{try_lock, Locked};
use super::SessionStore;

impl SessionStore {
    /// Delete the conversation `id` names — its own id or its head's — with
    /// its backups, when no other check applies: for a caller with no live
    /// sessions of its own (tests, a fresh CLI process).
    pub fn delete(&self, id: &SessionId) -> Result<()> {
        self.delete_unless_live(id, |_| false)
    }

    /// Delete the conversation `id` names — its own id or its head's — with
    /// its backups (#1108). Refused while any of its sessions is `live` in
    /// the caller (the TUI's live set: a view a deletion would orphan), while
    /// this process's writer holds it, and while another skutter does.
    ///
    /// # Errors
    ///
    /// When no conversation is found (a stale UI row is surfaced, not
    /// ignored), when `id` is any other session of one, when it is live or
    /// open as above, or when the removal fails.
    pub fn delete_unless_live(
        &self,
        id: &SessionId,
        live: impl Fn(&SessionId) -> bool,
    ) -> Result<()> {
        let layout = self.require_layout()?;
        let conv = if layout.conv_dir(id)?.is_dir() {
            id.clone()
        } else {
            let conv = self
                .conversation_of(id)?
                .ok_or_else(|| self.missing_session(id))?;
            let head = Index::load(&layout, &conv)?.head();
            if head.as_ref() != Some(id) {
                bail!("session `{id}` is part of conversation `{conv}`; delete that instead");
            }
            conv
        };
        let index = Index::load(&layout, &conv)?;
        if let Some(s) = index.sessions().into_iter().find(|s| live(s)) {
            bail!("conversation `{conv}` is open in this skutter (live session `{s}`)");
        }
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
        remove_locked(&layout, &conv).context("Failed to delete conversation")?;
        // The file-backup tracker may still name it for a session id; such a
        // session writes nothing again, so that entry is left to the process.
        self.conversations().forget_conversation(&conv);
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
        clear_trash(&layout);
        let mut removed = 0usize;
        for conv in layout.conversations()? {
            match prune_one(&layout, &conv, cutoff) {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(e) => tracing::warn!("session prune: skipping {conv}: {e:#}"),
            }
        }
        // Old-layout files are never pruned (#1108): only noted.
        if let Ok(Some(notice)) = layout.legacy().map(|l| l.notice(layout.store())) {
            tracing::debug!("session prune: {notice}");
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
        Err(e) if e.downcast_ref::<Locked>().is_some() => {
            tracing::debug!("session prune: skipping {conv}: open in a skutter");
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    // Again under the lock: a writer may have appended since the first look.
    if newest_mtime(&dir)? > cutoff {
        return Ok(false);
    }
    remove_locked(layout, conv)?;
    tracing::info!("session prune: removed stale {}", dir.display());
    Ok(true)
}

/// Remove conversation `conv`, whose lock the caller holds: renamed into
/// `trash/` first (one atomic step, the `.lock` with it), then removed. A
/// failed removal leaves a tombstone the next [`clear_trash`] finishes.
fn remove_locked(layout: &Layout, conv: &SessionId) -> Result<()> {
    let dir = layout.conv_dir(conv)?;
    let trash = layout.trash_root();
    std::fs::create_dir_all(&trash).with_context(|| format!("creating {}", trash.display()))?;
    let tomb = trash.join(format!(
        "{}-{}-{}",
        path_component(conv)?,
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::rename(&dir, &tomb)
        .with_context(|| format!("moving {} to {}", dir.display(), tomb.display()))?;
    std::fs::remove_dir_all(&tomb).with_context(|| format!("removing {}", tomb.display()))
}

/// Finish removals a crash or an I/O error left in `trash/`. Nothing opens
/// a tombstone, so removing one another skutter is removing too is safe;
/// a failure is only logged.
fn clear_trash(layout: &Layout) {
    let Ok(entries) = std::fs::read_dir(layout.trash_root()) else {
        return;
    };
    for entry in entries.flatten() {
        if let Err(e) = std::fs::remove_dir_all(entry.path()) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("session prune: {}: {e}", entry.path().display());
            }
        }
    }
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
