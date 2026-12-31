//! A conversation's structure folded from its journal (#1106): each
//! session's latest parent, the root lineage and its head, children,
//! sub-trees, gaps and the name.
//!
//! Every fact is ordered by `c`, never by arrival, so folding entries in any
//! order — or folding a repeated `started` from a resume — gives the same
//! index.
//!
//! [`Index::load`] is the lock-free read path (resume, listing, history,
//! inspect): it reads the journal and catches up past it without writing,
//! safe while this or another process writes the conversation.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{bail, Result};
use entanglement_core::SessionId;

use super::journal::{self, Entry, NewerJournal, VERSION};
use super::layout::{session_files, Layout};
use super::line::{scan_tail, Line};
use super::writer::dirty_is_stale;

#[derive(Debug, Clone, Default)]
struct Node {
    /// The session's lowest-`c` `started`: its place in start order, its
    /// start time and its predecessor. `None` while only a `moved` is folded.
    first: Option<FirstStart>,
    root: bool,
    /// The latest of `started.parent` / `moved.parent`, with its `c`.
    parent: Option<(u64, Option<SessionId>)>,
}

#[derive(Debug, Clone)]
struct FirstStart {
    c: u64,
    ts: u64,
    predecessor: Option<SessionId>,
}

impl Node {
    fn start_order(&self) -> u64 {
        self.first.as_ref().map_or(u64::MAX, |f| f.c)
    }

    fn predecessor(&self) -> Option<&SessionId> {
        self.first.as_ref()?.predecessor.as_ref()
    }
}

/// The folded index of one conversation.
#[derive(Debug, Clone)]
pub struct Index {
    pub conv: SessionId,
    /// The highest `c` folded so far.
    pub last_c: u64,
    nodes: HashMap<SessionId, Node>,
    gaps: HashSet<SessionId>,
    /// Each session's latest name, with its `c`.
    names: HashMap<SessionId, (u64, String)>,
    forked_from: Option<SessionId>,
}

impl Index {
    pub fn new(conv: SessionId) -> Self {
        Self {
            conv,
            last_c: 0,
            nodes: HashMap::new(),
            gaps: HashSet::new(),
            names: HashMap::new(),
            forked_from: None,
        }
    }

    /// The index of a whole journal, header first.
    pub fn from_entries<'a>(
        conv: &SessionId,
        entries: impl IntoIterator<Item = &'a Entry>,
    ) -> Result<Self> {
        let mut index = Self::new(conv.clone());
        for entry in entries {
            index.fold(entry)?;
        }
        Ok(index)
    }

    pub fn fold(&mut self, entry: &Entry) -> Result<()> {
        if let Some(c) = entry.c() {
            self.last_c = self.last_c.max(c);
        }
        match entry {
            Entry::Conversation { version, id, .. } => {
                if *version != VERSION || *id != self.conv {
                    bail!(
                        "journal header {id} v{version} does not match {}",
                        self.conv
                    );
                }
            }
            Entry::Started {
                c,
                ts,
                session,
                parent,
                predecessor,
                root,
            } => {
                let node = self.nodes.entry(session.clone()).or_default();
                if node.first.as_ref().is_none_or(|f| *c < f.c) {
                    node.first = Some(FirstStart {
                        c: *c,
                        ts: *ts,
                        predecessor: predecessor.clone(),
                    });
                }
                node.root |= *root;
                set_edge(node, *c, parent.clone());
            }
            Entry::Moved { c, session, parent } => {
                let node = self.nodes.entry(session.clone()).or_default();
                set_edge(node, *c, Some(parent.clone()));
            }
            Entry::Gap { sessions, .. } => self.gaps.extend(sessions.iter().cloned()),
            Entry::Named { c, session, name } => {
                let latest = self.names.get(session).is_none_or(|(at, _)| at < c);
                if latest {
                    self.names.insert(session.clone(), (*c, name.clone()));
                }
            }
            Entry::ForkedFrom { from, .. } => self.forked_from = Some(from.clone()),
            Entry::Closed { .. } => {}
        }
        Ok(())
    }

    pub fn contains(&self, session: &SessionId) -> bool {
        self.nodes.contains_key(session)
    }

    /// Every started session, in start order.
    pub fn sessions(&self) -> Vec<SessionId> {
        let mut all: Vec<_> = self.nodes.iter().collect();
        all.sort_by_key(|(id, n)| (n.start_order(), id.0.clone()));
        all.into_iter().map(|(id, _)| id.clone()).collect()
    }

    pub fn is_root(&self, session: &SessionId) -> bool {
        self.nodes.get(session).is_some_and(|n| n.root)
    }

    pub fn started_ts(&self, session: &SessionId) -> Option<u64> {
        Some(self.nodes.get(session)?.first.as_ref()?.ts)
    }

    /// The session's latest parent.
    pub fn parent(&self, session: &SessionId) -> Option<&SessionId> {
        self.nodes.get(session)?.parent.as_ref()?.1.as_ref()
    }

    /// The `c` of the session's latest parent edge (its start, or the last
    /// move): when it joined the tree it is in now.
    pub fn parent_c(&self, session: &SessionId) -> Option<u64> {
        Some(self.nodes.get(session)?.parent.as_ref()?.0)
    }

    /// The sessions whose latest parent is `session`, in start order.
    pub fn children(&self, session: &SessionId) -> Vec<SessionId> {
        self.sessions()
            .into_iter()
            .filter(|s| self.parent(s) == Some(session))
            .collect()
    }

    /// The root that succeeded `root` (its compaction successor), if any.
    pub fn successor(&self, root: &SessionId) -> Option<SessionId> {
        self.sessions()
            .into_iter()
            .find(|s| self.is_root(s) && self.nodes[s].predecessor() == Some(root))
    }

    /// A root some later root succeeded: not resumable, it lives on as the
    /// head.
    pub fn is_compacted_away(&self, session: &SessionId) -> bool {
        self.is_root(session) && self.successor(session).is_some()
    }

    /// The current main session: the root no other root names as its
    /// predecessor. Should a broken log leave several, the latest started
    /// wins.
    pub fn head(&self) -> Option<SessionId> {
        self.sessions()
            .into_iter()
            .rev()
            .find(|s| self.is_root(s) && !self.is_compacted_away(s))
    }

    /// `session`, every session below it by latest edges, and every
    /// compacted-away predecessor of one of them with what still hangs
    /// under it, in start order.
    ///
    /// The predecessors stay in: a sub-agent that ended under a root before
    /// that root was compacted away never moved to the successor, yet it is
    /// part of the head's history (the old root file held it, and
    /// `lineage_head` walks from a predecessor to the head).
    pub fn subtree(&self, session: &SessionId) -> Vec<SessionId> {
        let mut out = vec![session.clone()];
        let mut seen: HashSet<SessionId> = out.iter().cloned().collect();
        let mut i = 0;
        // A cycle in a hand-edited log must not loop: `seen` stops it.
        while i < out.len() {
            let node = &out[i];
            let predecessor = self
                .nodes
                .get(node)
                .and_then(Node::predecessor)
                .filter(|p| self.contains(p))
                .cloned();
            for next in self.children(node).into_iter().chain(predecessor) {
                if seen.insert(next.clone()) {
                    out.push(next);
                }
            }
            i += 1;
        }
        out.sort_by_key(|s| (self.nodes.get(s).map_or(0, Node::start_order), s.0.clone()));
        out
    }

    /// Sessions whose file carries a `Gap` tombstone, sorted by id.
    pub fn gaps(&self) -> Vec<SessionId> {
        let mut gaps: Vec<_> = self.gaps.iter().cloned().collect();
        gaps.sort_by(|a, b| a.0.cmp(&b.0));
        gaps
    }

    /// The conversation's display name: the latest name set on one of its
    /// roots (sub-agents' names are their own).
    pub fn name(&self) -> Option<&str> {
        self.names
            .iter()
            .filter(|(s, _)| self.is_root(s))
            .max_by_key(|(_, (c, _))| *c)
            .map(|(_, (_, name))| name.as_str())
    }

    pub fn forked_from(&self) -> Option<&SessionId> {
        self.forked_from.as_ref()
    }

    /// Conversation `conv`'s index without the lock and without writing:
    /// its journal, then the lines its session files hold past the journal's
    /// last `c`. A journal that does not read — or one its writer marked
    /// stale in `.dirty` after a failed append — is replaced by an in-memory
    /// fold of the session files; a newer release's journal is refused.
    pub fn load(layout: &Layout, conv: &SessionId) -> Result<Self> {
        let dir = layout.conv_dir(conv)?;
        let path = layout.journal(conv)?;
        let entries = if dirty_is_stale(&layout.dirty_marker(conv)?) {
            None
        } else {
            match journal::read(&path, conv) {
                Ok(entries) => Some(entries),
                Err(e) if e.downcast_ref::<NewerJournal>().is_some() => return Err(e),
                Err(e) => {
                    tracing::debug!("{e:#}; folding the session files instead");
                    None
                }
            }
        };
        let entries = match entries {
            Some(entries) => entries,
            None => journal::rebuild_entries(&dir, conv, 0)?,
        };
        let mut index = Self::from_entries(conv, &entries)?;
        index.catch_up(&dir)?;
        Ok(index)
    }

    /// Fold the lines `dir`'s session files hold past [`last_c`](Self::last_c)
    /// and raise it to the highest `c` on disk; returns the entries those
    /// lines call for (the ones the journal is missing). A journal ending in
    /// [`Entry::Closed`] puts `last_c` at every file's end, so this reads only
    /// each file's last line.
    pub fn catch_up(&mut self, dir: &Path) -> Result<Vec<Entry>> {
        let mut missing = Vec::new();
        for line in lines_after(dir, self.last_c)? {
            self.last_c = self.last_c.max(line.c);
            if let Some(entry) = Entry::for_line(&line) {
                self.fold(&entry)?;
                missing.push(entry);
            }
        }
        Ok(missing)
    }
}

fn set_edge(node: &mut Node, c: u64, parent: Option<SessionId>) {
    if node.parent.as_ref().is_none_or(|(at, _)| *at < c) {
        node.parent = Some((c, parent));
    }
}

/// The lines conversation dir `dir`'s session files hold past `after` (the
/// journal's last `c`), in `c` order: what a crash between a session-file
/// write and its journal entry left unindexed. Only each file's tail is
/// read. [`Entry::for_line`] turns them into the missing entries.
pub fn lines_after(dir: &Path, after: u64) -> Result<Vec<Line>> {
    let mut lines = Vec::new();
    for (_, path) in session_files(dir)? {
        lines.extend(scan_tail(&path, after)?);
    }
    lines.sort_by_key(|l| l.c);
    Ok(lines)
}

#[cfg(test)]
#[path = "index_tests.rs"]
mod tests;
