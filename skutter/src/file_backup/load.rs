//! What a revert works from (ADR-0212): the target session's sub-tree, its
//! prompts, and the sub-tree's unreverted changes, each placed in a turn.
//!
//! A conversation keeps one backup directory (#1106), so a sub-agent a
//! compaction moved under the successor (ADR-0234) backs up beside it. The
//! logs are read as the conversation's files merged by `c` into one stream
//! ([`FileBackups::read_logs`]); the per-file machinery below still takes a
//! list of files, of which there is now one.
//!
//! Which changes are the target's: a change records the live tree it was
//! made in (`Change::ancestry`), so a revert of `T` takes those naming `T`.
//! A change with no ancestry (an older manifest, or a session the engine no
//! longer knew) goes by the pre-#870 rule: its session is in the target's
//! tree now, by each session's latest parent edge in the logs (ADR-0236 §8).
//!
//! Reading is split in two so a revert parses the logs before it takes the
//! manifest lock every tracked write needs: [`FileBackups::read_logs`]
//! (unlocked) and [`FileBackups::load`] (the manifests, under the lock).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context, Result};
use entanglement_core::{content_text, InMsg, OutEvent, SessionId};

use super::lineage::{current_tree, merge_by};
use super::manifest::{self, Change, MANIFEST};
use super::FileBackups;
use entanglement_runtime::session_store::{LogPayload, LogRecord};

/// One per-root log: the root's id and its records.
type LogFile = (SessionId, Vec<LogRecord>);

/// The target's conversation split into the per-root files the placement
/// below was written for, plus the conversation whose backups hold every
/// change.
pub(super) struct Logs {
    target: SessionId,
    conv: SessionId,
    files: Vec<LogFile>,
    /// Each session's index into `files`.
    file_of: HashMap<SessionId, usize>,
}

/// The loaded state of one revert or listing.
pub(super) struct Loaded {
    /// The conversation's backup directory; [`Live::dir`] indexes it.
    pub dirs: Vec<PathBuf>,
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
    /// Index into [`Loaded::dirs`]: where its blob and its marker live.
    pub dir: usize,
    /// A revert already selected it but left the file alone (a conflict).
    pub attempted: bool,
}

/// One of the target's prompts: the file it is logged in, its record index
/// there, its timestamp.
struct Prompt {
    file: usize,
    pos: usize,
    ts: u64,
}

/// Where each `ToolExec` sits in one file, by the two keys a change can carry.
#[derive(Default)]
struct ExecIndex<'a> {
    by_seq: HashMap<(&'a SessionId, u64), usize>,
    /// Every `(session, request_id)` occurrence as `(pos, ts)`, in log order —
    /// ids repeat across turns (Gemini's `name#ordinal`), so a lookup takes
    /// the latest one logged no later than the change.
    by_call: HashMap<(&'a SessionId, &'a str), Vec<(usize, u64)>>,
}

impl<'a> ExecIndex<'a> {
    fn of(records: &'a [LogRecord]) -> Self {
        let mut index = Self::default();
        for (pos, r) in records.iter().enumerate() {
            if let LogPayload::Out(OutEvent::ToolExec {
                session,
                seq,
                request_id,
                ..
            }) = &r.payload
            {
                index.by_seq.entry((session, *seq)).or_insert(pos);
                index
                    .by_call
                    .entry((session, request_id.as_str()))
                    .or_default()
                    .push((pos, r.ts));
            }
        }
        index
    }

    /// The log position of the call that made `change`, if found.
    fn position(&self, change: &Change) -> Option<usize> {
        if let Some(&pos) = change
            .exec_seq
            .and_then(|seq| self.by_seq.get(&(&change.session, seq)))
        {
            return Some(pos);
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
        self.by_call
            .get(&(&change.session, call))?
            .iter()
            .rev()
            .find(|(_, ts)| *ts <= change.ts)
            .map(|(pos, _)| *pos)
    }
}

/// The 1-based turn a change recorded beside `file` belongs to: how many of
/// the target's prompts precede it (0 = before the first prompt). A prompt in
/// the same file is ordered by record position against the change's call, as
/// the tap logs both in broadcast order. A prompt in another file — the moved
/// sub-agent's case, whose calls log in its spawn-time root while the
/// successor's prompts log in its own — shares no positions with it, so the
/// wall clock of the write decides. So does a change whose call is not in the
/// log (a lagging or gapped tap).
fn turn_of(change: &Change, file: usize, call: Option<usize>, prompts: &[Prompt]) -> u32 {
    let count = prompts
        .iter()
        .filter(|p| match call {
            Some(pos) if p.file == file => p.pos < pos,
            _ => p.ts <= change.ts,
        })
        .count();
    count as u32
}

impl FileBackups {
    /// `session`'s whole conversation — no lock held — merged by `c` and
    /// split back into the files the pre-#1106 tap wrote: each session in the
    /// root it started under. A stand-in until placement reads `c` itself
    /// (#1109): position within such a file and the clock across files place
    /// a change exactly as before.
    pub(super) fn read_logs(&self, session: &SessionId) -> Result<Logs> {
        let conv = self.conv_of(session)?;
        let records = self
            .inner
            .store
            .read_conversation(&conv)
            .with_context(|| format!("reading the conversation `{}`", conv.0))?;
        let (files, file_of) = split_by_spawn_root(records);
        Ok(Logs {
            target: session.clone(),
            conv,
            files,
            file_of,
        })
    }

    /// The target's changes from every file's manifest, placed by `logs`.
    pub(super) fn load(&self, logs: &Logs) -> Result<Loaded> {
        let target = &logs.target;
        let subtree = current_tree(&logs.files, target);

        let mut prompts = Vec::new();
        let mut texts = Vec::new();
        for (file, (_, records)) in logs.files.iter().enumerate() {
            let mut file_texts = Vec::new();
            for (pos, r) in records.iter().enumerate() {
                if let LogPayload::In(InMsg::Prompt {
                    session: s,
                    content,
                }) = &r.payload
                {
                    if s == target {
                        prompts.push(Prompt {
                            file,
                            pos,
                            ts: r.ts,
                        });
                        file_texts.push((r.ts, content_text(content)));
                    }
                }
            }
            texts.push(file_texts);
        }
        // A target's prompts sit in one file unless it is itself a moved
        // sub-agent that logged on after a resume; across files only the wall
        // clock orders them.
        let texts = merge_by(texts, |(ts, _)| *ts);

        let dir = self.inner.store.backups_dir(&logs.conv)?;
        let manifest = manifest::read(&dir.join(MANIFEST))?;
        let indexes: Vec<ExecIndex> = logs.files.iter().map(|(_, r)| ExecIndex::of(r)).collect();
        let mut live = Vec::new();
        for change in manifest.changes {
            if manifest.reverted.contains(&change.id) {
                continue;
            }
            // A recorded change belongs to the trees it was made in — a
            // moved sub-agent's write from before the move is not the
            // successor's. One without (legacy) goes by the tree now.
            let recorded = !change.ancestry.is_empty();
            let in_tree = if recorded {
                change.ancestry.contains(target)
            } else {
                subtree.contains(&change.session)
            };
            if !in_tree {
                continue;
            }
            let file = logs.file_of.get(&change.session).copied();
            let call = file.and_then(|f| indexes[f].position(&change));
            let mut turn = turn_of(&change, file.unwrap_or(usize::MAX), call, &prompts);
            // A change made inside the target's tree is the target's work,
            // so it is in turn 1 at least, even when the wall clock says
            // it came before the target's first prompt: a compaction
            // successor's seed prompt is logged only once its own start
            // arrives, after the move.
            if recorded {
                turn = turn.max(1);
            }
            live.push(Live {
                attempted: manifest.attempted.contains(&change.id),
                change,
                turn,
                dir: 0,
            });
        }
        let dirs = vec![dir];
        Ok(Loaded {
            dirs,
            subtree,
            prompts: texts.into_iter().map(|(_, text)| text).collect(),
            live,
        })
    }
}

/// `records` (one conversation, `c` order) split per spawn-time root: a root
/// is its own file, a sub-agent goes where its parent's start put the parent
/// — never moving with a later `ParentChanged`. Files come in the order
/// their first record appears; each session's index is returned beside.
fn split_by_spawn_root(records: Vec<LogRecord>) -> (Vec<LogFile>, HashMap<SessionId, usize>) {
    let mut root_of: HashMap<SessionId, SessionId> = HashMap::new();
    let mut files: Vec<LogFile> = Vec::new();
    let mut file_of: HashMap<SessionId, usize> = HashMap::new();
    for record in records {
        if let LogPayload::Out(OutEvent::SessionStarted {
            session,
            parent,
            root,
            ..
        }) = &record.payload
        {
            let spawn_root = match (root, parent) {
                (false, Some(p)) => root_of.get(p).cloned().unwrap_or_else(|| p.clone()),
                _ => session.clone(),
            };
            root_of.entry(session.clone()).or_insert(spawn_root);
        }
        let file = root_of
            .get(&record.session)
            .cloned()
            .unwrap_or_else(|| record.session.clone());
        let index = match files.iter().position(|(f, _)| *f == file) {
            Some(i) => i,
            None => {
                files.push((file, Vec::new()));
                files.len() - 1
            }
        };
        file_of.insert(record.session.clone(), index);
        files[index].1.push(record);
    }
    (files, file_of)
}
