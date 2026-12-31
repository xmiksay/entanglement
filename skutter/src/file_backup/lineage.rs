//! The session tree as the conversation's index tells it (ADR-0212,
//! ADR-0236, #1109).
//!
//! A session's parent is set by its `SessionStarted` and changed by each
//! `ParentChanged` a compaction logs when it moves the session (ADR-0234);
//! the index keeps each session's *latest* parent with the `c` it got it at
//! (a resume's start under the same parent is no new edge). That gives the
//! tree now: the sessions a revert waits on (the busy check), the membership
//! of a change that recorded no `ancestry` (ADR-0236 §8), and when a session
//! joined the target's tree.

use std::collections::{HashMap, HashSet, VecDeque};

use entanglement_core::SessionId;

use crate::session_store::index::Index;

/// `target` plus every session under it now, by each session's latest
/// parent edge. Unlike [`Index::subtree`], a compacted-away predecessor is
/// not in it: a successor's revert never reaches its predecessor's own era.
pub(super) fn current_tree(index: &Index, target: &SessionId) -> HashSet<SessionId> {
    let mut children: HashMap<SessionId, Vec<SessionId>> = HashMap::new();
    for session in index.sessions() {
        if let Some(parent) = index.parent(&session) {
            children.entry(parent.clone()).or_default().push(session);
        }
    }
    let mut out = HashSet::from([target.clone()]);
    let mut queue = VecDeque::from([target.clone()]);
    while let Some(s) = queue.pop_front() {
        for child in children.get(&s).into_iter().flatten() {
            if out.insert(child.clone()) {
                queue.push_back(child.clone());
            }
        }
    }
    out
}

/// The `c` from which `writer` has been in `target`'s tree by latest edges:
/// the newest edge on its chain up to `target` (a move of the writer or of
/// any ancestor below `target`). `0` when `writer` is `target`, or when the
/// chain no longer reaches `target` (the writer moved on since; its call then
/// dates its change).
pub(super) fn joined_at(index: &Index, writer: &SessionId, target: &SessionId) -> u64 {
    let mut joined = 0;
    let mut node = writer;
    // Bounded, so a cycle in a hand-edited log can't spin forever.
    for _ in 0..64 {
        if node == target {
            return joined;
        }
        joined = joined.max(index.parent_c(node).unwrap_or(0));
        match index.parent(node) {
            Some(parent) => node = parent,
            None => return 0,
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_store::journal::Entry;

    fn sid(s: &str) -> SessionId {
        SessionId::new(s)
    }

    fn started(c: u64, s: &str, parent: Option<&str>, pred: Option<&str>) -> Entry {
        Entry::Started {
            c,
            ts: c,
            session: sid(s),
            parent: parent.map(sid),
            predecessor: pred.map(sid),
            root: parent.is_none(),
        }
    }

    /// `r1` spawned `k` (which spawned `j`), compacted into `r2`, which
    /// adopted `k` at `c` 9.
    fn index() -> Index {
        let entries = [
            started(1, "r1", None, None),
            started(3, "k", Some("r1"), None),
            started(5, "j", Some("k"), None),
            started(8, "r2", None, Some("r1")),
            Entry::Moved {
                c: 9,
                session: sid("k"),
                parent: sid("r2"),
            },
        ];
        Index::from_entries(&sid("r1"), &entries).unwrap()
    }

    #[test]
    fn the_tree_follows_latest_edges_and_leaves_predecessors_out() {
        let ix = index();
        let tree = current_tree(&ix, &sid("r2"));
        assert_eq!(tree, HashSet::from([sid("r2"), sid("k"), sid("j")]));
        assert_eq!(current_tree(&ix, &sid("r1")), HashSet::from([sid("r1")]));
    }

    #[test]
    fn a_writer_joins_by_the_newest_edge_on_its_chain() {
        let ix = index();
        assert_eq!(joined_at(&ix, &sid("j"), &sid("r2")), 9, "k's move");
        assert_eq!(joined_at(&ix, &sid("j"), &sid("k")), 5, "its own start");
        assert_eq!(joined_at(&ix, &sid("r2"), &sid("r2")), 0);
        assert_eq!(joined_at(&ix, &sid("j"), &sid("r1")), 0, "moved on since");
    }
}
