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

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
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

/// Waits between a writer's attempts at a lock another process holds
/// (≈200 ms in all): a [`lock_holder`] probe or a delete/prune holds it only
/// for an instant, and a writer refused by one would drop a record and leave
/// a `Gap` that makes the conversation unresumable.
const RETRY_WAITS_MS: &[u64] = &[10, 20, 40, 60, 70];

/// After a writer's retries all failed, how long further takes of that lock
/// try once only: the holder is a real writer in another skutter, and every
/// record the tap retries during the outage must not stall on the waits.
const REFUSED_FOR: Duration = Duration::from_secs(2);

static REFUSED: Mutex<Option<HashMap<PathBuf, Instant>>> = Mutex::new(None);

fn with_refused<R>(f: impl FnOnce(&mut HashMap<PathBuf, Instant>) -> R) -> R {
    let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
    f(refused.get_or_insert_with(HashMap::new))
}

/// Take the lock at `path` for conversation `conv` for writing, creating
/// the file: [`Locked`] if this process holds it, or another one still does
/// after a few short waits ([`RETRY_WAITS_MS`]).
pub(crate) fn take_lock(path: &Path, conv: &SessionId) -> Result<WriteLock> {
    let key = path.to_path_buf();
    let recently_refused = with_refused(|r| {
        r.retain(|_, at| at.elapsed() < REFUSED_FOR);
        r.contains_key(&key)
    });
    let waits = if recently_refused {
        &[][..]
    } else {
        RETRY_WAITS_MS
    };
    let mut waits = waits.iter();
    loop {
        match try_lock(path, conv) {
            Ok(lock) => {
                with_refused(|r| r.remove(&key));
                return Ok(lock);
            }
            Err(e) if e.downcast_ref::<Locked>().is_some_and(|l| !l.here) => {
                let Some(ms) = waits.next() else {
                    with_refused(|r| r.insert(key, Instant::now()));
                    return Err(e);
                };
                wait(Duration::from_millis(*ms));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Sleep `d` on the calling thread. The sink appends on a tokio worker:
/// on the multi-thread runtime the wait is announced with `block_in_place`
/// so the worker's other tasks move elsewhere meanwhile. A current-thread
/// runtime cannot do that (it would panic) and simply blocks for the
/// ≤ 200 ms of [`RETRY_WAITS_MS`].
fn wait(d: Duration) {
    use tokio::runtime::{Handle, RuntimeFlavor};
    let multi =
        Handle::try_current().is_ok_and(|h| h.runtime_flavor() == RuntimeFlavor::MultiThread);
    if multi {
        tokio::task::block_in_place(|| std::thread::sleep(d));
    } else {
        std::thread::sleep(d);
    }
}

/// One attempt at the lock at `path`, creating the file: [`Locked`] if this
/// or another process holds it. A delete or prune takes it this way and
/// holds it across the removal, so no writer opens the conversation under
/// it.
///
/// The lock is only granted on the file the path still names: a lock taken
/// on a file a delete or prune unlinked meanwhile (this process opened it
/// before the removal) guards nothing, so it is dropped and the path
/// re-opened — re-created, or a missing directory's open error.
pub(crate) fn try_lock(path: &Path, conv: &SessionId) -> Result<WriteLock> {
    // Bounded: each round means a whole directory was removed under us.
    for _ in 0..8 {
        if let Some(lock) = lock_once(path, conv)? {
            return Ok(lock);
        }
    }
    bail!(
        "the lock file {} keeps being replaced; is something removing the conversation?",
        path.display()
    )
}

/// `None` when the lock was granted on a file the path no longer names.
fn lock_once(path: &Path, conv: &SessionId) -> Result<Option<WriteLock>> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("Failed to open lock file: {}", path.display()))?;
    let ident = file_ident(&file);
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
            let lock = WriteLock {
                _file: lock,
                path: canonical,
            };
            // Checked holding the lock: a remover holds it across the
            // unlink, so a path still naming this file now stays so.
            let current = std::fs::metadata(path).ok().map(|m| meta_ident(&m));
            return Ok((current.is_some() && current == ident).then_some(lock));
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

fn file_ident(file: &File) -> Option<(u64, u64)> {
    file.metadata().ok().map(|m| meta_ident(&m))
}

#[cfg(unix)]
fn meta_ident(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

/// Elsewhere an open file cannot be unlinked, so the path still names it.
#[cfg(not(unix))]
fn meta_ident(_meta: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// Who holds the lock at `lock_path`. A missing lock file is unheld. This
/// process's own writers answer from the registry without touching `flock`;
/// otherwise the probe briefly takes a shared lock — a writer opening at
/// that instant waits it out ([`take_lock`] retries). Callers probe only for
/// a user-facing answer (resume), never on the write path; a delete or prune
/// takes the lock itself ([`try_lock`]).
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

    /// Another process's brief hold (a `lock_holder` probe, a prune that
    /// skipped) is waited out, not reported as `Locked`.
    #[test]
    fn a_writer_waits_out_a_brief_holder() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".lock");
        std::fs::write(&path, "").unwrap();
        let file = File::open(&path).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let mut other = fd_lock::RwLock::new(file);
            let guard = other.try_write().unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(30));
            drop(guard);
        });
        rx.recv().unwrap();
        drop(take_lock(&path, &sid("c")).expect("taken after the wait"));
        holder.join().unwrap();
    }

    /// The retry wait runs on a multi-thread runtime's worker (where it
    /// steps aside with `block_in_place`) and on a current-thread runtime
    /// (where that would panic) alike.
    #[test]
    fn a_writer_waits_on_either_runtime_flavor() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".lock");
        std::fs::write(&path, "").unwrap();
        let mut other = fd_lock::RwLock::new(File::open(&path).unwrap());
        let guard = other.try_write().unwrap();
        for multi in [true, false] {
            let rt = if multi {
                tokio::runtime::Builder::new_multi_thread().build()
            } else {
                tokio::runtime::Builder::new_current_thread().build()
            }
            .unwrap();
            let p = path.clone();
            let refused = rt.block_on(async move {
                tokio::spawn(async move { take_lock(&p, &sid("c")).is_err() })
                    .await
                    .unwrap()
            });
            assert!(refused, "still held elsewhere (multi: {multi})");
            // Waited again on the next flavor, not skipped as just refused.
            with_refused(|r| r.remove(&path));
        }
        drop(guard);
    }

    /// A pruner holds the lock across the removal: a writer that opened the
    /// `.lock` before it gets the lock only on the unlinked file, which is
    /// refused — the conversation is not written (nor re-created) after it
    /// is gone.
    #[test]
    fn a_lock_on_a_removed_conversation_is_not_granted() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("conv");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join(".lock");
        std::fs::write(&path, "").unwrap();
        let file = File::open(&path).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let pruner = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                let mut other = fd_lock::RwLock::new(file);
                let guard = other.try_write().unwrap();
                tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(30));
                std::fs::remove_dir_all(&dir).unwrap();
                drop(guard);
            })
        };
        rx.recv().unwrap();
        assert!(take_lock(&path, &sid("c")).is_err());
        pruner.join().unwrap();
        assert!(!dir.exists(), "not re-created");
    }
}
