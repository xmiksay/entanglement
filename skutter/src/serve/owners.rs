//! Per-connection approval ownership for the `serve` head (#402, ADR-0107).

use std::collections::HashMap;
use std::sync::Mutex;

use entanglement_core::SessionId;

/// Identifies one WS connection for the lifetime of the process; minted from
/// `ServeState::next_conn_id`.
pub(super) type ConnId = u64;

/// Tracks which WS connection "owns" each session's approvals (#402,
/// [ADR-0107]): the first connection to send any frame referencing a session
/// claims it — first-writer-wins among cooperating local clients, per
/// [ADR-0069]'s deferred design intent. Only `Approve`/`Reject`/
/// `AnswerQuestion` are gated on ownership (checked in `handle_socket`);
/// every other `InMsg` variant passes through regardless, so ownership never
/// blocks a `Prompt`/`Stop`/etc. from a second client. Released wholesale when
/// the owning connection disconnects ([`SessionOwners::release`]), so a
/// still-parked approval doesn't deadlock behind a client that went away —
/// robustness among cooperating clients (ADR-0048), not a security boundary.
///
/// [ADR-0107]: ../../../docs/adr/archive/0107-ws-per-connection-approval-ownership.md
/// [ADR-0069]: ../../../docs/adr/archive/0069-trusted-untrusted-wire-frame-split.md
#[derive(Default)]
pub(super) struct SessionOwners {
    owners: Mutex<HashMap<SessionId, ConnId>>,
}

impl SessionOwners {
    /// Claim `session` for `conn` if unowned; return whether `conn` is (now,
    /// or already) the owner.
    pub(super) fn touch(&self, session: &SessionId, conn: ConnId) -> bool {
        let mut owners = self.owners.lock().expect("session owners mutex poisoned");
        *owners.entry(session.clone()).or_insert(conn) == conn
    }

    /// Release every session `conn` owned (its connection just closed).
    pub(super) fn release(&self, conn: ConnId) {
        self.owners
            .lock()
            .expect("session owners mutex poisoned")
            .retain(|_, owner| *owner != conn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_connection_claims_an_unowned_session() {
        let owners = SessionOwners::default();
        let sid = SessionId::new("s1");
        assert!(owners.touch(&sid, 1));
    }

    #[test]
    fn second_connection_does_not_own_an_already_claimed_session() {
        let owners = SessionOwners::default();
        let sid = SessionId::new("s1");
        assert!(owners.touch(&sid, 1));
        assert!(!owners.touch(&sid, 2));
        // The original owner still checks out as owner on a repeat touch.
        assert!(owners.touch(&sid, 1));
    }

    #[test]
    fn release_frees_the_session_for_reclaiming() {
        let owners = SessionOwners::default();
        let sid = SessionId::new("s1");
        assert!(owners.touch(&sid, 1));
        owners.release(1);
        assert!(owners.touch(&sid, 2));
    }

    #[test]
    fn release_only_affects_its_own_connection() {
        let owners = SessionOwners::default();
        let sid_a = SessionId::new("a");
        let sid_b = SessionId::new("b");
        assert!(owners.touch(&sid_a, 1));
        assert!(owners.touch(&sid_b, 2));
        owners.release(1);
        // Session B's owner (conn 2) is untouched by conn 1's release.
        assert!(owners.touch(&sid_b, 2));
        assert!(!owners.touch(&sid_b, 3));
    }
}
