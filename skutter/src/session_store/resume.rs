//! Resuming a conversation (#1107): which session an id resumes, which
//! session files that reads, and the checks before any of it reaches the
//! engine.
//!
//! An id resumes its conversation's **head** (the current main session):
//! the conversation's own id and the head's id both do. A root a compaction
//! succeeded is refused naming the head (ADR-0243: resuming it would branch
//! the lineage), and so is a sub-agent, naming its conversation — it comes
//! back with the head. The resume set is the head's sub-tree by each
//! session's latest edge plus the compacted-away predecessors and what hangs
//! under them ([`Index::subtree`]); its files are merged by `c`, the order
//! the tap wrote them in.

use std::path::Path;

use anyhow::{bail, Context, Result};
use entanglement_core::SessionId;

use super::index::Index;
use super::journal;
use super::layout::{session_files, Layout};
use super::line::read_file;
use super::lock::{lock_holder, Holder};
use super::repair::contiguous_len;
use super::{check_for_resume, integrity_gap, LogRecord, ResumeCheck, SessionStore};

/// What [`SessionStore::load_for_resume`] hands a head: the session to
/// resume (the head, whatever id was asked for), the merged records and the
/// pre-resume check.
pub type Loaded = (SessionId, Vec<LogRecord>, ResumeCheck);

impl SessionStore {
    /// The head `id` resumes and its resume set's records merged by `c`,
    /// refusing a compacted-away root, a sub-agent, a conversation another
    /// skutter has open, and a set with a gap or a corrupt file (each error
    /// names the file). Nothing is checked beyond that — see
    /// [`load_for_resume`](Self::load_for_resume).
    pub fn read_resume_set(&self, id: &SessionId) -> Result<(SessionId, Vec<LogRecord>)> {
        let layout = self.require_layout()?;
        let conv = self.resume_conversation(&layout, id)?;
        let holder = lock_holder(&layout.lock_file(&conv)?)?;
        if holder == Holder::OtherProcess {
            bail!("conversation `{conv}` is open in another skutter");
        }
        let dir = layout.conv_dir(&conv)?;
        // A dead writer's `.dirty` (nobody holds the lock): the next writer
        // cuts every file at the first missing `c`, so read only that prefix
        // — the history as it will be once resumed — and index it alone.
        let keep = if holder == Holder::Nobody && layout.dirty_marker(&conv)?.exists() {
            Some(contiguous_prefix(&dir)?)
        } else {
            None
        };
        let index = match keep {
            None => Index::load(&layout, &conv),
            Some(keep) => journal::rebuild_entries(&dir, &conv, 0).and_then(|entries| {
                let kept: Vec<_> = entries
                    .into_iter()
                    .filter(|e| e.c().is_none_or(|c| c <= keep))
                    .collect();
                Index::from_entries(&conv, &kept)
            }),
        }
        .with_context(|| format!("Failed to read conversation `{conv}`"))?;
        let head = index
            .head()
            .with_context(|| format!("conversation `{conv}` has no started main session"))?;
        if id != &conv && id != &head {
            if index.is_compacted_away(id) {
                bail!(
                    "session `{id}` compacted into `{head}`; resume `{head}` (fork `{head}` to \
                     branch)"
                );
            }
            if !index.is_root(id) {
                bail!(
                    "session `{id}` is a sub-agent of conversation `{conv}`; resume `{head}` to \
                     bring it back"
                );
            }
        }
        let set = index.subtree(&head);
        // This process may have placed these sessions before another
        // process resumed and moved on with them: look again on disk.
        {
            let mut state = self.conversations();
            for session in &set {
                state.locator.forget(session);
            }
        }
        let mut lines = Vec::new();
        for session in &set {
            let path = layout.session_file(&conv, session)?;
            if !path.is_file() {
                continue;
            }
            let mut file = read_file(&path)?;
            if let Some(keep) = keep {
                file.retain(|l| l.c <= keep);
            }
            let records: Vec<_> = file.iter().map(|l| l.record.clone()).collect();
            if let Some(dropped) = integrity_gap(&records) {
                bail!(
                    "{} is missing {dropped} record(s) dropped during recording, so replay \
                     would reconstruct an incomplete conversation. Start a fresh session \
                     instead.",
                    path.display()
                );
            }
            lines.extend(file);
        }
        // Merged by `c`, the stream starts at the conversation's first root,
        // not the head: core's `log_root(records)` names that first root —
        // only a resume *copy* takes its identity from it, and skutter never
        // resumes as a copy.
        lines.sort_by_key(|l| l.c);
        Ok((head, lines.into_iter().map(|l| l.record).collect()))
    }

    /// [`read_resume_set`](Self::read_resume_set) + [`check_for_resume`]:
    /// everything a head needs before `resume_with_mode`.
    pub fn load_for_resume(&self, id: &SessionId, known: impl Fn(&str) -> bool) -> Result<Loaded> {
        let (head, records) = self
            .read_resume_set(id)
            .with_context(|| format!("Failed to read session records for {id}"))?;
        let check = check_for_resume(&records, known)
            .with_context(|| format!("Refusing to resume {id}"))?;
        Ok((head, records, check))
    }

    /// The conversation `id` names: a conversation directory of that name,
    /// else the one holding `id`'s file.
    fn resume_conversation(&self, layout: &Layout, id: &SessionId) -> Result<SessionId> {
        if layout.conv_dir(id)?.is_dir() {
            return Ok(id.clone());
        }
        self.conversations().locator.forget(id);
        if let Some(conv) = self.conversation_of(id)? {
            return Ok(conv);
        }
        let legacy = self.dir()?.join(format!("{}.jsonl", id.0));
        if legacy.is_file() {
            bail!(
                "session `{id}` is a pre-0.9 log ({}) this release cannot read; it is left \
                 untouched — delete it by hand",
                legacy.display()
            );
        }
        bail!("no session log for `{id}` in this directory — run `skutter sessions`")
    }
}

/// The highest `k` with `1..=k` all present across `dir`'s session files —
/// where [`contiguity_cut`](super::repair::contiguity_cut) would cut.
fn contiguous_prefix(dir: &Path) -> Result<u64> {
    let mut all = Vec::new();
    for (_, path) in session_files(dir)? {
        all.extend(read_file(&path)?.into_iter().map(|l| l.c));
    }
    Ok(contiguous_len(all))
}

#[cfg(test)]
#[path = "resume_tests.rs"]
mod tests;
