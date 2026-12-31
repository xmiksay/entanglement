//! A conversation's write lock (#1106): an exclusive `flock` on its `.lock`
//! file, plus this process's registry of the locks it holds.
//!
//! `flock` is advisory and per open file description, which leaves gaps the
//! registry closes or the caller must know about:
//!
//! - Advisory: only skutter's writers take it; anything else (an editor, a
//!   `rm`) is not stopped.
//! - Over NFS, Linux emulates `flock` with POSIX byte-range locks, which are
//!   per process: a second writer *in this process* would be granted the
//!   lock there. The registry refuses it everywhere instead, so one
//!   process never has two writers of one conversation, whatever the
//!   filesystem.
//! - A filesystem without lock support answers `ENOLCK`: that is an open
//!   failure (an I/O error with context), never taken for "unlocked" or
//!   "locked elsewhere".

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use entanglement_core::SessionId;

/// The lock files this process holds, canonical paths. A probe consults it
/// before `flock`, so it can tell this process's own writer from another
/// process's.
static HELD: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

fn with_held<R>(f: impl FnOnce(&mut HashSet<PathBuf>) -> R) -> R {
    // A registry poisoned by a panic elsewhere is still a consistent set.
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    f(held.get_or_insert_with(HashSet::new))
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The conversation is already being written. Downcast an open error to
/// this to tell "open in another skutter" (`here == false`) from a second
/// writer in this process (a bug) and from an I/O failure.
#[derive(Debug)]
pub struct Locked {
    pub conv: SessionId,
    /// This process holds it, not another one.
    pub here: bool,
}

impl std::fmt::Display for Locked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.here {
            write!(f, "conversation {} already has a writer here", self.conv)
        } else {
            write!(f, "conversation {} is open in another skutter", self.conv)
        }
    }
}

impl std::error::Error for Locked {}

/// Who holds a conversation's lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holder {
    Nobody,
    ThisProcess,
    OtherProcess,
}

/// The held lock. Dropping it (or the process dying) releases it.
#[derive(Debug)]
pub struct WriteLock {
    /// Holds the exclusive flock for the lock's whole life; closing the file
    /// releases it.
    _file: fd_lock::RwLock<File>,
    path: PathBuf,
}

impl Drop for WriteLock {
    fn drop(&mut self) {
        with_held(|held| held.remove(&self.path));
    }
}

/// Take the lock at `path` for conversation `conv`, creating the file:
/// [`Locked`] if this or another process holds it.
pub(crate) fn take_lock(path: &Path, conv: &SessionId) -> Result<WriteLock> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("Failed to open lock file: {}", path.display()))?;
    let canonical = canonical(path);
    // Registered before `flock` so a same-process race cannot both pass;
    // undone below if `flock` refuses.
    if !with_held(|held| held.insert(canonical.clone())) {
        return Err(anyhow::Error::new(Locked {
            conv: conv.clone(),
            here: true,
        }));
    }
    let mut lock = fd_lock::RwLock::new(file);
    // The guard would unlock on drop; the lock must outlive this call and is
    // released when the file closes instead.
    let taken = lock.try_write().map(std::mem::forget);
    let refused = match taken {
        Ok(()) => {
            return Ok(WriteLock {
                _file: lock,
                path: canonical,
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => anyhow::Error::new(Locked {
            conv: conv.clone(),
            here: false,
        }),
        Err(e) => anyhow::Error::new(e).context(format!("Failed to lock {}", path.display())),
    };
    with_held(|held| held.remove(&canonical));
    Err(refused)
}

/// Who holds the lock at `lock_path`. A missing lock file is unheld. This
/// process's own writers answer from the registry without touching `flock`;
/// otherwise the probe briefly takes a shared lock, so a writer opening at
/// that instant can see a spurious [`Locked`] — callers probe only for a
/// user-facing refusal (delete, prune, resume), never on the write path.
pub fn lock_holder(lock_path: &Path) -> Result<Holder> {
    let file = match OpenOptions::new().read(true).open(lock_path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Holder::Nobody),
        Err(e) => return Err(e).with_context(|| format!("Failed to open {}", lock_path.display())),
    };
    if with_held(|held| held.contains(&canonical(lock_path))) {
        return Ok(Holder::ThisProcess);
    }
    let lock = fd_lock::RwLock::new(file);
    let probe = lock.try_read().map(drop);
    match probe {
        Ok(()) => Ok(Holder::Nobody),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(Holder::OtherProcess),
        Err(e) => Err(e).with_context(|| format!("Failed to probe {}", lock_path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sid(s: &str) -> SessionId {
        SessionId::new(s)
    }

    #[test]
    fn a_missing_lock_file_is_not_held() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(
            lock_holder(&temp.path().join(".lock")).unwrap(),
            Holder::Nobody
        );
    }

    #[test]
    fn this_process_is_told_apart_from_another() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".lock");
        let lock = take_lock(&path, &sid("c")).unwrap();
        assert_eq!(lock_holder(&path).unwrap(), Holder::ThisProcess);
        let again = take_lock(&path, &sid("c")).unwrap_err();
        assert!(again.downcast_ref::<Locked>().is_some_and(|l| l.here));
        drop(lock);
        assert_eq!(lock_holder(&path).unwrap(), Holder::Nobody);

        // Another process: an flock this process's registry does not know.
        let mut other = fd_lock::RwLock::new(File::open(&path).unwrap());
        let guard = other.try_write().unwrap();
        assert_eq!(lock_holder(&path).unwrap(), Holder::OtherProcess);
        let refused = take_lock(&path, &sid("c")).unwrap_err();
        let locked = refused.downcast_ref::<Locked>().expect("Locked");
        assert!(!locked.here);
        assert!(locked.to_string().contains("another skutter"));
        drop(guard);
        drop(take_lock(&path, &sid("c")).expect("free again, registry undone"));
    }
}
