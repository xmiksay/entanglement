//! Where a conversation's files live (#1106):
//!
//! ```text
//! <store>/conv/<conv_id>/journal.jsonl
//!                       /sessions/<session_id>.jsonl   one per session
//!                       /backups/             per-conversation file backups
//!                       /.lock                flock target of the writer
//!                       /.dirty               present while a writer has it open
//! <store>/trash/<conv_id>-<pid>-<n>/          a conversation being removed
//! ```
//!
//! `conv_id` is the id of the conversation's first root. Every id is checked
//! by [`path_component`] before it becomes a name here. Session files live in
//! their own `sessions/` directory, so no session id (`journal`, say) can
//! collide with the conversation's own files.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use entanglement_core::SessionId;

use super::id::path_component;

pub const CONV_DIR: &str = "conv";
pub const TRASH_DIR: &str = "trash";
pub const JOURNAL: &str = "journal.jsonl";
pub const LOCK: &str = ".lock";
pub const DIRTY: &str = ".dirty";
pub const BACKUPS: &str = "backups";
pub const SESSIONS: &str = "sessions";
const LOG_EXT: &str = "jsonl";

/// The conversation layout under one store directory. Paths only — nothing
/// is created here except by [`Layout::create_conv_dir`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    store: PathBuf,
}

/// What the pre-0.9 layout left directly under the store: root logs and the
/// old per-root `backups/`. Never read or modified — only reported.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Legacy {
    pub logs: usize,
    pub backups: bool,
}

impl Legacy {
    pub fn is_empty(&self) -> bool {
        self.logs == 0 && !self.backups
    }
}

impl Layout {
    pub fn new(store: impl Into<PathBuf>) -> Self {
        Self {
            store: store.into(),
        }
    }

    /// The store directory itself.
    pub fn store(&self) -> &Path {
        &self.store
    }

    /// Where the pre-0.9 layout kept root `session`'s log:
    /// `<store>/<session>.jsonl`. Only ever checked for, never opened.
    pub fn legacy_log(&self, session: &SessionId) -> Result<PathBuf> {
        Ok(self.store.join(session_file_name(session)?))
    }

    /// `<store>/conv`, the parent of every conversation directory.
    pub fn conv_root(&self) -> PathBuf {
        self.store.join(CONV_DIR)
    }

    /// `<store>/trash`, where a delete or prune moves a conversation before
    /// removing it — outside `conv/`, so nothing that lists or opens
    /// conversations sees it.
    pub fn trash_root(&self) -> PathBuf {
        self.store.join(TRASH_DIR)
    }

    pub fn conv_dir(&self, conv: &SessionId) -> Result<PathBuf> {
        Ok(self.conv_root().join(path_component(conv)?))
    }

    /// The conversation directory (and its `sessions/`), created if missing.
    pub fn create_conv_dir(&self, conv: &SessionId) -> Result<PathBuf> {
        let dir = self.conv_dir(conv)?;
        let sessions = sessions_dir(&dir);
        std::fs::create_dir_all(&sessions).with_context(|| {
            format!("Failed to create conversation dir: {}", sessions.display())
        })?;
        Ok(dir)
    }

    pub fn session_file(&self, conv: &SessionId, session: &SessionId) -> Result<PathBuf> {
        Ok(sessions_dir(&self.conv_dir(conv)?).join(session_file_name(session)?))
    }

    pub fn journal(&self, conv: &SessionId) -> Result<PathBuf> {
        Ok(self.conv_dir(conv)?.join(JOURNAL))
    }

    pub fn lock_file(&self, conv: &SessionId) -> Result<PathBuf> {
        Ok(self.conv_dir(conv)?.join(LOCK))
    }

    pub fn dirty_marker(&self, conv: &SessionId) -> Result<PathBuf> {
        Ok(self.conv_dir(conv)?.join(DIRTY))
    }

    pub fn backups_dir(&self, conv: &SessionId) -> Result<PathBuf> {
        Ok(self.conv_dir(conv)?.join(BACKUPS))
    }

    /// Every conversation directory's id, sorted. A missing `conv/` is no
    /// conversation; a name that is not a valid id (hand-made) is skipped.
    pub fn conversations(&self) -> Result<Vec<SessionId>> {
        let root = self.conv_root();
        let entries = match std::fs::read_dir(&root) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("Failed to list {}", root.display())),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.with_context(|| format!("Failed to list {}", root.display()))?;
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(SessionId::new) else {
                continue;
            };
            if path_component(&name).is_ok() {
                out.push(name);
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// The pre-0.9 layout's leftovers directly under the store.
    pub fn legacy(&self) -> Result<Legacy> {
        let entries = match std::fs::read_dir(&self.store) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Legacy::default()),
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to list {}", self.store.display()))
            }
        };
        let mut legacy = Legacy::default();
        for entry in entries.flatten() {
            let path = entry.path();
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if is_dir && entry.file_name() == BACKUPS {
                legacy.backups = true;
            } else if !is_dir && has_log_ext(&path) {
                legacy.logs += 1;
            }
        }
        Ok(legacy)
    }
}

/// `<dir>/sessions`, where conversation dir `dir` keeps its session files.
pub fn sessions_dir(dir: &Path) -> PathBuf {
    dir.join(SESSIONS)
}

/// `<session>.jsonl`.
pub fn session_file_name(session: &SessionId) -> Result<String> {
    Ok(format!("{}.{LOG_EXT}", path_component(session)?))
}

/// Every session file in conversation dir `dir`: `(session, path)`, sorted by
/// id. A missing `sessions/` is none; anything that is not a `*.jsonl` file is
/// skipped.
pub fn session_files(dir: &Path) -> Result<Vec<(SessionId, PathBuf)>> {
    let sessions = sessions_dir(dir);
    let entries = match std::fs::read_dir(&sessions) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("Failed to list {}", sessions.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("Failed to list {}", sessions.display()))?;
        let path = entry.path();
        if !has_log_ext(&path) || !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        out.push((SessionId::new(stem), path));
    }
    out.sort_by(|a, b| a.0 .0.cmp(&b.0 .0));
    Ok(out)
}

fn has_log_ext(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()) == Some(LOG_EXT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sid(s: &str) -> SessionId {
        SessionId::new(s)
    }

    #[test]
    fn paths_nest_under_the_conversation_dir() {
        let layout = Layout::new("/store");
        let c = sid("c1");
        assert_eq!(layout.conv_dir(&c).unwrap(), Path::new("/store/conv/c1"));
        assert_eq!(
            layout.session_file(&c, &sid("s2")).unwrap(),
            Path::new("/store/conv/c1/sessions/s2.jsonl")
        );
        assert_eq!(
            layout.journal(&c).unwrap(),
            Path::new("/store/conv/c1/journal.jsonl")
        );
        assert_eq!(
            layout.lock_file(&c).unwrap(),
            Path::new("/store/conv/c1/.lock")
        );
        assert_eq!(
            layout.dirty_marker(&c).unwrap(),
            Path::new("/store/conv/c1/.dirty")
        );
        assert_eq!(
            layout.backups_dir(&c).unwrap(),
            Path::new("/store/conv/c1/backups")
        );
    }

    #[test]
    fn every_path_refuses_an_escaping_id() {
        let layout = Layout::new("/store");
        assert!(layout.conv_dir(&sid("..")).is_err());
        assert!(layout.session_file(&sid("c"), &sid("../x")).is_err());
        assert!(layout.journal(&sid("a/b")).is_err());
        assert!(layout.create_conv_dir(&sid("")).is_err());
    }

    #[test]
    fn conversations_lists_valid_dirs_only() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout::new(temp.path());
        assert!(layout.conversations().unwrap().is_empty(), "no conv/ yet");
        layout.create_conv_dir(&sid("b")).unwrap();
        layout.create_conv_dir(&sid("a")).unwrap();
        std::fs::write(layout.conv_root().join("stray.jsonl"), "").unwrap();
        assert_eq!(layout.conversations().unwrap(), [sid("a"), sid("b")]);
    }

    #[test]
    fn session_files_list_only_the_sessions_dir() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout::new(temp.path());
        let c = sid("c");
        let dir = layout.conv_dir(&c).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        assert!(session_files(&dir).unwrap().is_empty(), "no sessions/ yet");
        layout.create_conv_dir(&c).unwrap();
        for name in ["journal.jsonl", ".lock", ".dirty"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        std::fs::create_dir(dir.join("backups")).unwrap();
        for s in ["s2", "s1", "journal"] {
            std::fs::write(layout.session_file(&c, &sid(s)).unwrap(), "").unwrap();
        }
        std::fs::write(sessions_dir(&dir).join("x.txt"), "").unwrap();
        let files: Vec<_> = session_files(&dir)
            .unwrap()
            .into_iter()
            .map(|(s, _)| s)
            .collect();
        // A session named `journal` is a session, not the journal.
        assert_eq!(files, [sid("journal"), sid("s1"), sid("s2")]);
        assert_ne!(
            layout.session_file(&c, &sid("journal")).unwrap(),
            layout.journal(&c).unwrap()
        );
    }

    #[test]
    fn legacy_counts_top_level_logs_and_old_backups() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout::new(temp.path());
        assert!(layout.legacy().unwrap().is_empty());
        // The new layout and the scratch dir are not legacy.
        layout.create_conv_dir(&sid("c")).unwrap();
        std::fs::create_dir(temp.path().join("tmp")).unwrap();
        assert!(layout.legacy().unwrap().is_empty());
        std::fs::write(temp.path().join("r1.jsonl"), "").unwrap();
        std::fs::write(temp.path().join("r2.jsonl"), "").unwrap();
        std::fs::create_dir(temp.path().join("backups")).unwrap();
        assert_eq!(
            layout.legacy().unwrap(),
            Legacy {
                logs: 2,
                backups: true
            }
        );
    }

    #[test]
    fn a_missing_store_has_no_legacy() {
        let layout = Layout::new("/definitely/not/here");
        assert!(layout.legacy().unwrap().is_empty());
        assert!(layout.conversations().unwrap().is_empty());
    }
}
