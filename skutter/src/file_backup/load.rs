//! What a revert works from (ADR-0212): the target session's sub-tree, its
//! prompts, and the sub-tree's unreverted changes, each placed in a turn.
//!
//! A conversation keeps one backup directory (#1106), so a sub-agent a
//! compaction moved under the successor (ADR-0234) backs up beside it. Only
//! the target's own session file and the files of the sessions that wrote
//! its candidate changes are read, plus the conversation's index for the
//! tree — never the whole conversation.
//!
//! Which changes are the target's: a change records the live tree it was
//! made in (`Change::ancestry`), so a revert of `T` takes those naming `T`.
//! A change with no ancestry (an older manifest, or a session the engine no
//! longer knew) goes by the pre-#870 rule: its session is in the target's
//! tree now, by each session's latest parent edge (ADR-0236 §8).
//!
//! Reading is split in two so a revert parses the logs before it takes the
//! manifest lock every tracked write needs: [`FileBackups::read_logs`]
//! (unlocked) and [`FileBackups::load`] (the manifest, under the lock).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context, Result};
use entanglement_core::{content_text, InMsg, OutEvent, SessionId};

use super::lineage::{current_tree, joined_at};
use super::manifest::{self, Change, MANIFEST};
use super::FileBackups;
use crate::session_store::index::Index;
use crate::session_store::line::{read_file, Line};
use entanglement_runtime::session_store::LogPayload;

/// The target's conversation as a revert reads it, before the lock.
pub(super) struct Logs {
    target: SessionId,
    conv: SessionId,
    index: Index,
    /// The target's prompts, oldest first: turn `n` is `prompts[n - 1]`.
    prompts: Vec<Prompt>,
    /// Each writer's calls, read from its own session file.
    calls: HashMap<SessionId, Calls>,
}

/// The loaded state of one revert or listing.
pub(super) struct Loaded {
    /// The conversation's backup directory: every blob and the manifest.
    pub dir: PathBuf,
    /// The target and every session under it now — the busy check's set.
    pub subtree: HashSet<SessionId>,
    /// The target's prompt texts, oldest first: turn `n` is `prompts[n - 1]`.
    pub prompts: Vec<String>,
    /// The manifest's changes in record order.
    pub live: Vec<Live>,
}

/// One unreverted change of the sub-tree.
pub(super) struct Live {
    pub change: Change,
    pub turn: u32,
    /// A revert already selected it but left the file alone (a conflict).
    pub attempted: bool,
}

/// One of the target's prompts: its conversation sequence, its timestamp
/// and its text.
struct Prompt {
    c: u64,
    ts: u64,
    text: String,
}

/// Where each `ToolExec` of one session sits in the conversation, by the two
/// keys a change can carry.
#[derive(Default)]
struct Calls {
    by_seq: HashMap<u64, u64>,
    /// Every `request_id` occurrence as `(c, ts)`, in log order — ids repeat
    /// across turns (Gemini's `name#ordinal`), so a lookup takes the latest
    /// one logged no later than the change.
    by_id: HashMap<String, Vec<(u64, u64)>>,
}

impl Calls {
    fn of(lines: &[Line]) -> Self {
        let mut calls = Self::default();
        for line in lines {
            if let LogPayload::Out(OutEvent::ToolExec {
                seq, request_id, ..
            }) = &line.record.payload
            {
                calls.by_seq.entry(*seq).or_insert(line.c);
                calls
                    .by_id
                    .entry(request_id.clone())
                    .or_default()
                    .push((line.c, line.record.ts));
            }
        }
        calls
    }

    /// The `c` of the call that made `change`, if found.
    fn c_of(&self, change: &Change) -> Option<u64> {
        if let Some(&c) = change.exec_seq.and_then(|seq| self.by_seq.get(&seq)) {
            return Some(c);
        }
        if change.adopted {
            return None;
        }
        // A `script` binding runs under `<outer request id>:script:<tool>`; the
        // outer `script` call is the one in the log.
        let call = change
            .request_id
            .split(":script:")
            .next()
            .unwrap_or_default();
        self.by_id
            .get(call)?
            .iter()
            .rev()
            .find(|(_, ts)| *ts <= change.ts)
            .map(|(c, _)| *c)
    }
}

impl Logs {
    /// The turn of the target a change belongs to: how many of its prompts
    /// precede the change's call in the conversation (0 = before the first).
    ///
    /// The call places the change only when it was logged after the writer
    /// joined the target's tree (by latest edges, [`joined_at`]). A call
    /// logged before — a background script launched before a compaction
    /// moved its session — cannot date a write that comes after the move:
    /// pure `c` placement would put it before the successor's seed prompt,
    /// in turn 0, out of every revert's reach. Such a change, an `adopted`
    /// one (ADR-0243) and one whose call is not in the log (a lagging or
    /// gapped tap) go by the wall clock of the write instead.
    fn turn_of(&self, change: &Change) -> u32 {
        let call = self.calls.get(&change.session).and_then(|c| c.c_of(change));
        let joined = joined_at(&self.index, &change.session, &self.target);
        let count = match call {
            Some(c) if c >= joined => self.prompts.iter().filter(|p| p.c < c).count(),
            _ => self.prompts.iter().filter(|p| p.ts <= change.ts).count(),
        };
        count as u32
    }

    /// Read `writer`'s calls unless already read.
    fn read_calls(&mut self, backups: &FileBackups, writer: &SessionId) -> Result<()> {
        if !self.calls.contains_key(writer) {
            let lines = backups.read_session(&self.conv, writer)?;
            self.calls.insert(writer.clone(), Calls::of(&lines));
        }
        Ok(())
    }
}

/// Whether `change` is `target`'s: a recorded change belongs to the trees it
/// was made in — a moved sub-agent's write from before the move is not the
/// successor's; one without (legacy) goes by the tree now (`subtree`).
fn is_targets(change: &Change, target: &SessionId, subtree: &HashSet<SessionId>) -> bool {
    if change.ancestry.is_empty() {
        subtree.contains(&change.session)
    } else {
        change.ancestry.contains(target)
    }
}

impl FileBackups {
    /// What a revert of `session` reads from the logs — no lock held: the
    /// conversation's index, the target's prompts, and the calls of every
    /// session the manifest (peeked at unlocked) names as the writer of one
    /// of the target's changes.
    pub(super) fn read_logs(&self, session: &SessionId) -> Result<Logs> {
        let conv = self.conv_of(session)?;
        let layout = self.inner.store.require_layout()?;
        let index = Index::load(&layout, &conv)
            .with_context(|| format!("reading the conversation `{}`", conv.0))?;
        let prompts = self
            .read_session(&conv, session)?
            .into_iter()
            .filter_map(|line| match line.record.payload {
                LogPayload::In(InMsg::Prompt {
                    session: s,
                    content,
                }) if s == *session => Some(Prompt {
                    c: line.c,
                    ts: line.record.ts,
                    text: content_text(&content),
                }),
                _ => None,
            })
            .collect();
        let mut logs = Logs {
            target: session.clone(),
            conv,
            index,
            prompts,
            calls: HashMap::new(),
        };
        let subtree = current_tree(&logs.index, &logs.target);
        let dir = self.inner.store.backups_dir(&logs.conv)?;
        for change in manifest::read(&dir.join(MANIFEST))?.changes {
            if is_targets(&change, &logs.target, &subtree) {
                logs.read_calls(self, &change.session)?;
            }
        }
        Ok(logs)
    }

    /// The target's changes from the conversation's manifest, placed by
    /// `logs`. A writer the unlocked peek missed (a change recorded since)
    /// has its file read here.
    pub(super) fn load(&self, logs: &mut Logs) -> Result<Loaded> {
        let target = logs.target.clone();
        let subtree = current_tree(&logs.index, &target);
        let dir = self.inner.store.backups_dir(&logs.conv)?;
        let manifest = manifest::read(&dir.join(MANIFEST))?;
        let mut live = Vec::new();
        for change in manifest.changes {
            if manifest.reverted.contains(&change.id) {
                continue;
            }
            if !is_targets(&change, &target, &subtree) {
                continue;
            }
            let recorded = !change.ancestry.is_empty();
            logs.read_calls(self, &change.session)?;
            let mut turn = logs.turn_of(&change);
            // A change made inside the target's tree is the target's work,
            // so it is in turn 1 at least, even when it came before the
            // target's first prompt: a compaction successor's seed prompt is
            // logged only after its start and the moves.
            if recorded {
                turn = turn.max(1);
            }
            live.push(Live {
                attempted: manifest.attempted.contains(&change.id),
                change,
                turn,
            });
        }
        Ok(Loaded {
            dir,
            subtree,
            prompts: logs.prompts.iter().map(|p| p.text.clone()).collect(),
            live,
        })
    }

    /// Every line of `session`'s own file in `conv`; none when it has no
    /// file yet (its start has not reached the disk).
    fn read_session(&self, conv: &SessionId, session: &SessionId) -> Result<Vec<Line>> {
        let path = self
            .inner
            .store
            .require_layout()?
            .session_file(conv, session)?;
        if !path.exists() {
            return Ok(Vec::new());
        }
        read_file(&path)
    }
}
