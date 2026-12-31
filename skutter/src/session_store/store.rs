//! [`SessionStore`]: where one project's session logs live (#747), laid out
//! as a directory per conversation (#1106, [`super::layout`]).

use anyhow::{Context, Result};
use entanglement_core::SessionId;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use super::layout::Layout;
use super::life::Life;
use super::line::{read_file, Line};
use super::locate::{find_on_disk, Locator};
use super::writer::ConvWriter;
use super::{safe_cwd_name, LogRecord};

/// One project's session-log directory: a `conv/<conv_id>/` directory per
/// conversation, plus the runtime's `tmp/` scratch dir.
///
/// Injected rather than re-resolved from the data dir at every call (#747), so
/// a test (or an embedder keeping its logs elsewhere) pins its own directory
/// and never reads, writes or prunes the developer's real session logs. The
/// in-tree heads use [`SessionStore::for_cwd`], the
/// `<data_dir>/entanglement/sessions/<safe cwd>` layout.
///
/// Clones share one in-process state ([`Conversations`]), so the heads build
/// one store at boot and clone it into the sink, backups, history and the TUI.
#[derive(Clone, Debug)]
pub struct SessionStore {
    /// `None` when the platform has no data dir (or [`unavailable`]): every
    /// operation then fails with the same "cannot determine data directory"
    /// error it always did, at use time, rather than making construction
    /// fallible for every head.
    ///
    /// [`unavailable`]: Self::unavailable
    dir: Option<PathBuf>,
    shared: Arc<Mutex<Conversations>>,
}

/// The conversation layout's in-process state (#1106), shared by every clone
/// so the sink, resume, history and backups of one process see the same
/// placements and the same open writers.
#[derive(Debug, Default)]
pub struct Conversations {
    /// Session → conversation placement and rows held before their start.
    pub locator: Locator,
    /// This process's open writer per conversation (each holds its flock).
    pub writers: HashMap<SessionId, ConvWriter>,
    /// The [`Life`] of each conversation whose writer is closed, handed back
    /// to the next writer. Kept for the process (a few ids per conversation
    /// it wrote), dropped only by a delete.
    lives: HashMap<SessionId, Life>,
}

impl Conversations {
    /// The open writer of `conv`, opened (locked) if this process has none
    /// yet; `true` when this call opened it. Only a conversation a start
    /// just created (`create`) may be made on disk: any other must still be
    /// there ([`ConvWriter::reopen`]).
    pub fn writer(
        &mut self,
        layout: &Layout,
        conv: &SessionId,
        create: bool,
    ) -> Result<(&mut ConvWriter, bool)> {
        let opened = !self.writers.contains_key(conv);
        if opened {
            let mut writer = if create {
                ConvWriter::open(layout, conv)?
            } else {
                ConvWriter::reopen(layout, conv)?
            };
            writer.life = self.lives.remove(conv).unwrap_or_default();
            self.writers.insert(conv.clone(), writer);
        }
        let writer = self
            .writers
            .get_mut(conv)
            .expect("invariant: inserted above");
        Ok((writer, opened))
    }

    /// Close `conv`'s writer when nothing live writes there
    /// ([`ConvWriter::idle`]) — called after every append, so a writer a late
    /// record reopened closes again: a long-lived TUI or `serve` then keeps
    /// no lock, fd or `.dirty` on a conversation nothing writes, so another
    /// skutter can resume or delete it. `true` when closed.
    pub fn release_if_idle(&mut self, conv: &SessionId) -> bool {
        if !self.writers.get(conv).is_some_and(ConvWriter::idle) {
            return false;
        }
        drop(self.take_writer(conv));
        true
    }

    /// Remove `conv`'s writer for closing, keeping its [`Life`] for the next
    /// one. The caller drops it (a close writes the journal).
    pub fn take_writer(&mut self, conv: &SessionId) -> Option<ConvWriter> {
        let mut writer = self.writers.remove(conv)?;
        self.lives
            .insert(conv.clone(), std::mem::take(&mut writer.life));
        Some(writer)
    }

    /// Drop everything cached about the deleted conversation `conv`.
    pub fn forget_conversation(&mut self, conv: &SessionId) {
        self.lives.remove(conv);
        self.locator.forget_conversation(conv);
    }
}

/// Two handles are the same store when they name the same directory; the
/// shared state is a cache of it.
impl PartialEq for SessionStore {
    fn eq(&self, other: &Self) -> bool {
        self.dir == other.dir
    }
}

impl Eq for SessionStore {}

impl SessionStore {
    /// One store per working directory under `base`:
    /// `<base>/<safe_cwd_name(cwd)>` (`skutter`'s `base` is
    /// `<data_dir>/entanglement/sessions`). Resolves only the path; nothing is
    /// created until first use.
    pub fn for_cwd(base: &Path, cwd: &Path) -> Self {
        Self::at(base.join(safe_cwd_name(cwd)))
    }

    /// A store with nowhere to keep logs: every operation fails (listing
    /// nothing, naming no scratch dir) — a head that was never given one.
    pub fn unavailable() -> Self {
        Self {
            dir: None,
            shared: Arc::default(),
        }
    }

    /// A store rooted directly at `dir` (created on first use).
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: Some(dir.into()),
            shared: Arc::default(),
        }
    }

    /// The store's directory, creating it if missing.
    pub fn dir(&self) -> Result<PathBuf> {
        let dir = self
            .dir
            .clone()
            .context("Failed to determine data directory")?;
        if !dir.exists() {
            std::fs::create_dir_all(&dir).with_context(|| {
                format!("Failed to create session directory: {}", dir.display())
            })?;
        }
        Ok(dir)
    }

    /// The per-project scratch directory (`<dir>/tmp`), creating it if
    /// missing. A runtime-owned, always-writable home — outside the project
    /// repo and outside every watched definition tree — for tool artifacts that
    /// would otherwise pollute the workdir and re-trigger the definitions
    /// watcher.
    pub fn scratch_dir(&self) -> Result<PathBuf> {
        let dir = self.dir()?.join("tmp");
        if !dir.exists() {
            std::fs::create_dir_all(&dir).with_context(|| {
                format!("Failed to create scratch directory: {}", dir.display())
            })?;
        }
        Ok(dir)
    }

    /// The conversation layout under this store, or `None` for
    /// [`unavailable`](Self::unavailable) — persistence is off.
    pub fn layout(&self) -> Option<Layout> {
        self.dir.clone().map(Layout::new)
    }

    /// [`layout`](Self::layout), or the "cannot determine data directory"
    /// error every operation of an unavailable store fails with.
    pub(crate) fn require_layout(&self) -> Result<Layout> {
        self.layout().context("Failed to determine data directory")
    }

    /// Conversation `conv`'s file-backup directory (#731, ADR-0212):
    /// `conv/<conv>/backups`, holding the prior content of every file its
    /// sessions' `write`/`edit`/`apply_patch` calls replaced. Not created
    /// here; it lives and dies with the conversation's directory.
    pub fn backups_dir(&self, conv: &SessionId) -> Result<PathBuf> {
        self.require_layout()?.backups_dir(conv)
    }

    /// The shared conversation state: the locator and this process's open
    /// writers. Held across a writer's I/O, so keep the guard short.
    pub fn conversations(&self) -> MutexGuard<'_, Conversations> {
        // The state is a cache: a panic while holding it leaves nothing
        // half-updated worth refusing over.
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The conversation `session` belongs to: this process's placement, else
    /// the conversation directory holding its file. A miss is not cached
    /// (readers ask about sessions other processes may write).
    pub fn conversation_of(&self, session: &SessionId) -> Result<Option<SessionId>> {
        if let Some(conv) = self.conversations().locator.known(session) {
            return Ok(Some(conv.clone()));
        }
        find_on_disk(&self.require_layout()?, session)
    }

    /// The path of `session`'s own file, in whichever conversation holds it.
    pub fn session_file(&self, session: &SessionId) -> Result<PathBuf> {
        let layout = self.require_layout()?;
        let conv = self
            .conversation_of(session)?
            .with_context(|| format!("no session log for `{session}` in {}", self.where_()))?;
        layout.session_file(&conv, session)
    }

    /// Every record of `session`'s own file, in written order — a torn tail
    /// is tolerated, interior corruption fails the read
    /// ([`read_file`](super::line::read_file)).
    pub fn read(&self, session: &SessionId) -> Result<Vec<LogRecord>> {
        let path = self.session_file(session)?;
        Ok(read_file(&path)?.into_iter().map(|l| l.record).collect())
    }

    /// Every line of conversation `conv`'s session files, merged by `c` — the
    /// conversation's whole history in tap order.
    pub fn read_lines(&self, conv: &SessionId) -> Result<Vec<Line>> {
        let dir = self.require_layout()?.conv_dir(conv)?;
        let mut lines = Vec::new();
        for (_, path) in super::layout::session_files(&dir)? {
            lines.extend(read_file(&path)?);
        }
        lines.sort_by_key(|l| l.c);
        Ok(lines)
    }

    /// [`read_lines`](Self::read_lines) as records.
    pub fn read_conversation(&self, conv: &SessionId) -> Result<Vec<LogRecord>> {
        Ok(self
            .read_lines(conv)?
            .into_iter()
            .map(|l| l.record)
            .collect())
    }

    fn where_(&self) -> String {
        self.dir
            .as_deref()
            .map_or_else(|| "no data directory".into(), |d| d.display().to_string())
    }
}
