//! Which root's log each session's records go to, when the tap did not see
//! that session start in this process (#1025).

use std::collections::HashMap;

use entanglement_core::{InMsg, OutEvent, SessionId};

/// session id → the root whose log holds its records.
pub(super) type Roots = HashMap<SessionId, SessionId>;

/// Learn the root of every session a `Resume`'s replayed log starts, without
/// overriding one the tap already knows. Without this a sub-agent resumed by
/// its own id in a fresh process, its ancestors still down, would log every
/// later record into a stray log of its own: its re-announced
/// `SessionStarted` names a parent this tap never saw start.
///
/// A session's root is the end of its spawn-time parent chain (the first
/// `SessionStarted` of each id: the tap keeps a moved session's records in
/// the root it started under, ADR-0234). A chain leaving the log ends at the
/// log's own root, the first parentless session it starts.
pub(super) fn seed(roots: &mut Roots, records: &[(Option<InMsg>, OutEvent)]) {
    let mut parents: HashMap<&SessionId, Option<&SessionId>> = HashMap::new();
    let mut log_root: Option<&SessionId> = None;
    for (_, ev) in records {
        if let OutEvent::SessionStarted {
            session,
            parent,
            root,
            ..
        } = ev
        {
            let parent = if *root { None } else { parent.as_ref() };
            if parent.is_none() && log_root.is_none() {
                log_root = Some(session);
            }
            parents.entry(session).or_insert(parent);
        }
    }
    let learned: Vec<(SessionId, SessionId)> = parents
        .keys()
        .filter(|s| !roots.contains_key(**s))
        .map(|&s| (s.clone(), root_of(s, &parents, roots, log_root)))
        .collect();
    roots.extend(learned);
}

fn root_of(
    session: &SessionId,
    parents: &HashMap<&SessionId, Option<&SessionId>>,
    roots: &Roots,
    log_root: Option<&SessionId>,
) -> SessionId {
    let fallback = || log_root.unwrap_or(session).clone();
    let mut at = session;
    // Bounded: a malformed log's parent cycle must not spin the tap.
    for _ in 0..=parents.len() {
        match parents.get(at) {
            Some(None) => return at.clone(),
            Some(Some(parent)) => {
                if let Some(root) = roots.get(*parent) {
                    return root.clone();
                }
                at = parent;
            }
            None => return fallback(),
        }
    }
    fallback()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(session: &str, parent: Option<&str>) -> (Option<InMsg>, OutEvent) {
        let ev = OutEvent::SessionStarted {
            session: SessionId::new(session),
            parent: parent.map(SessionId::new),
            predecessor: None,
            agent: "general".into(),
            model: None,
            root: parent.is_none(),
            ts: 0,
            user: None,
        };
        (None, ev)
    }

    fn root_in(roots: &Roots, id: &str) -> Option<String> {
        roots.get(&SessionId::new(id)).map(|r| r.0.clone())
    }

    #[test]
    fn every_session_of_a_tree_maps_to_its_root() {
        let mut roots = Roots::new();
        let log = [
            started("root", None),
            started("kid", Some("root")),
            started("grand", Some("kid")),
            // A resumed kid re-announces itself under the same parent.
            started("kid", Some("root")),
        ];
        seed(&mut roots, &log);
        for id in ["root", "kid", "grand"] {
            assert_eq!(root_in(&roots, id).as_deref(), Some("root"), "{id}");
        }
    }

    #[test]
    fn a_known_root_is_kept_and_reached() {
        let mut roots = Roots::new();
        roots.insert(SessionId::new("kid"), SessionId::new("elsewhere"));
        seed(
            &mut roots,
            &[
                started("root", None),
                started("kid", Some("root")),
                started("grand", Some("kid")),
            ],
        );
        assert_eq!(root_in(&roots, "kid").as_deref(), Some("elsewhere"));
        assert_eq!(root_in(&roots, "grand").as_deref(), Some("elsewhere"));
    }

    #[test]
    fn a_chain_leaving_the_log_ends_at_the_logs_root() {
        let mut roots = Roots::new();
        seed(
            &mut roots,
            &[started("root", None), started("moved", Some("absent"))],
        );
        assert_eq!(root_in(&roots, "moved").as_deref(), Some("root"));
    }

    #[test]
    fn a_parent_cycle_ends() {
        let mut roots = Roots::new();
        seed(
            &mut roots,
            &[started("a", Some("b")), started("b", Some("a"))],
        );
        assert_eq!(root_in(&roots, "a").as_deref(), Some("a"));
    }
}
