//! The unknown-session policy ([ADR-0210](../../../docs/adr/archive/0210-unknown-session-policy.md)):
//! what the supervisor does with a routable message addressed to a session id
//! that has no live task. Public seam types only; the behavior lives in
//! `supervisor/unknown.rs`.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;

use crate::protocol::{InMsg, OutEvent, SessionId};

/// Fetches a session's persisted log so the engine can rebuild it on demand
/// ([`UnknownSession::Resume`]). Implemented by the embedder over its own
/// store — core owns no persistence.
#[async_trait]
pub trait SessionLoader: Send + Sync {
    /// Load the replay records for `session`, in exactly the shape
    /// [`Holly::resume`][crate::Holly::resume] consumes — the whole log of
    /// the root `session` started under (a spawned child's records fold into
    /// its root's, ADR-0020), paired `(inbound, outbound)` the way the
    /// runtime's `pair_records` does.
    ///
    /// `session` may be a sub-agent's id (#1025): look up the root holding
    /// its `SessionStarted` record (the runtime's `RecordSink::append` gets
    /// that root beside each record, whose own `session` is the sub-agent)
    /// and return that root's log. Core rebuilds just `session` and its
    /// live sub-tree from it, its mode clamped by the ancestors the log
    /// names (ADR-0246); the ancestors themselves stay down. Once admitted
    /// and replayed, the loaded log is fanned out as an [`InMsg::Resume`]
    /// on [`Holly::subscribe_inbound`][crate::Holly::subscribe_inbound]
    /// before the session starts, as an explicit resume's is. A log that starts
    /// others but never `session` (another root's file) is refused with an
    /// [`OutEvent::Error`] per queued message instead of folding a foreign
    /// session under the id, as is one showing `session` a sub-agent that
    /// ended (ids are single-use, ADR-0028) or was compacted away
    /// (ADR-0243, named with its successor).
    ///
    /// **Return `Ok(None)` for an id you have no rows for** — never
    /// `Ok(Some(vec![]))`. An empty log is refused only for a sub-agent this
    /// engine knows (one it ran or resumed, then hibernated); in a fresh
    /// process nothing tells it a sub-agent's id from a root's, and an empty
    /// log starts a blank session under it.
    ///
    /// `Ok(None)` means "no such session": spawn nothing, answer each queued
    /// message with an [`OutEvent::Error`] naming the session and drop it. Its
    /// seq is `0` (ADR-0072's lifecycle bypass) only for an id that never
    /// started or whose unpinned retired entry was evicted (ADR-0244); a
    /// retired id's error continues its sequence (ADR-0239). `Err` surfaces as
    /// an [`OutEvent::Error`] and spawns nothing.
    ///
    /// Return `Err` for a compacted-away root, one a later root's
    /// `SessionStarted.predecessor` names (ADR-0243): its successor's start
    /// lives in that root's own log, not this one, so core refuses it only
    /// when this process has seen that successor. A compacted-away
    /// sub-agent's successor starts in the same root log, and core refuses
    /// it from the log alone.
    ///
    /// WHY bound your own I/O: every message for `session` queues behind this
    /// call until it returns, so a load that never completes strands them.
    async fn load(
        &self,
        session: &SessionId,
    ) -> anyhow::Result<Option<Vec<(Option<InMsg>, OutEvent)>>>;
}

/// What a routable message (`Prompt`, `ToolResult`, `Stop`, `SetMode`, …)
/// addressed to a session id with no live task does. `Spawn` and `Resume`
/// always create explicitly and are unaffected; see ADR-0210 for the full
/// coverage table. Refusing ids it does not know is the embedder's job before
/// it sends — or a [`SessionLoader`] answering `Ok(None)`.
#[derive(Clone, Default)]
pub enum UnknownSession {
    /// Lazily create a blank root session under the default agent — the
    /// single-user convenience every in-tree head relies on.
    #[default]
    SpawnBlank,
    /// Rebuild the session (and its still-live spawn sub-tree, ADR-0112) from
    /// the embedder's log, then deliver the message. Concurrent messages for
    /// the same id queue behind one in-flight load and deliver in arrival
    /// order.
    Resume(Arc<dyn SessionLoader>),
}

impl fmt::Debug for UnknownSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SpawnBlank => "SpawnBlank",
            Self::Resume(_) => "Resume(..)",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Nothing;

    #[async_trait]
    impl SessionLoader for Nothing {
        async fn load(
            &self,
            _: &SessionId,
        ) -> anyhow::Result<Option<Vec<(Option<InMsg>, OutEvent)>>> {
            Ok(None)
        }
    }

    #[test]
    fn default_keeps_the_single_user_blank_spawn() {
        assert!(matches!(
            UnknownSession::default(),
            UnknownSession::SpawnBlank
        ));
    }

    #[test]
    fn debug_never_needs_the_loader_to_be_debug() {
        let policy = UnknownSession::Resume(Arc::new(Nothing));
        assert_eq!(format!("{policy:?}"), "Resume(..)");
        assert_eq!(format!("{:?}", UnknownSession::SpawnBlank), "SpawnBlank");
    }
}
