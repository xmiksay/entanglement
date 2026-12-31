//! Who a session acts for, and the approvals it earned.
//!
//! A session's principal is `{tenant}:{user}`: the tenant from the id prefix,
//! the user the head put on the root's `Spawn` — inherited by every sub-agent
//! and restored by a resume from the log (ADR-0211). The engine's own
//! directory (`Holly::session_info`) is that session→user map, so the seams
//! read it instead of keeping a second one that a sub-agent or a resume would
//! have to be added to.
//!
//! The `GrantStore` keeps the two wider approval scopes apart, as the trait
//! asks (`entanglement_runtime::policy::GrantStore`):
//! - `Session` — in memory, per session, released by `forget_session` when
//!   the session ends or hibernates; it reaches another user only if they
//!   can drive the session, which `head::relay` refuses (it checks the
//!   session's owning user, not just its tenant);
//! - `Always` — a `grants` row keyed by the principal of the session that
//!   was approved, so one user's grant cannot answer another user's (or
//!   tenant's) ask — and, since only the owner may answer a card
//!   (`head::relay`), nobody else can store one under her name.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use entanglement_core::{ApprovalScope, Holly, SessionId};
use entanglement_runtime::policy::GrantStore;

use super::db::tenant_of;

/// The session→principal lookup, over the engine's directory. Set once the
/// engine is built (the seams are handed to the builder before it exists) —
/// a workaround until the seams carry the session's user (#1125).
#[derive(Default)]
pub struct Principals {
    holly: OnceLock<Holly>,
}

impl Principals {
    pub fn attach(&self, holly: Holly) {
        // A second attach would be the same engine: keep the first.
        let _ = self.holly.set(holly);
    }

    /// `{tenant}:{user}` of a live (or resuming) session; `None` for an id
    /// with no tenant, a session spawned without a user, or before attach.
    pub fn of(&self, session: &SessionId) -> Option<String> {
        let tenant = tenant_of(session)?;
        let user = self.holly.get()?.session_info(session)?.user?;
        Some(format!("{tenant}:{user}"))
    }
}

/// `(tool, arg, mode)` — a grant matches exactly, in the mode it was earned.
type Key = (String, Option<String>, String);

fn key(tool: &str, arg: Option<&str>, mode: &str) -> Key {
    (tool.into(), arg.map(String::from), mode.into())
}

/// The grants: `Session` ones in memory, `Always` ones as DB rows.
pub struct Grants {
    principals: Arc<Principals>,
    session: Mutex<HashMap<SessionId, HashSet<Key>>>,
    /// The `grants` table: principal → its "always allow" rows.
    always: Mutex<HashMap<String, HashSet<Key>>>,
}

impl Grants {
    pub fn new(principals: Arc<Principals>) -> Self {
        Self {
            principals,
            session: Mutex::default(),
            always: Mutex::default(),
        }
    }

    /// The stored `Always` rows of `principal`.
    pub fn always_of(&self, principal: &str) -> usize {
        let always = self.always.lock().unwrap_or_else(PoisonError::into_inner);
        always.get(principal).map_or(0, HashSet::len)
    }
}

#[async_trait]
impl GrantStore for Grants {
    // `is_granted` is synchronous: a real store answers it from a cache it
    // preloads (and refreshes) from the DB, never with a query per call.
    fn is_granted(&self, session: &SessionId, tool: &str, arg: Option<&str>, mode: &str) -> bool {
        let wanted = key(tool, arg, mode);
        let in_session = self
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(session)
            .is_some_and(|keys| keys.contains(&wanted));
        in_session
            || self.principals.of(session).is_some_and(|principal| {
                let always = self.always.lock().unwrap_or_else(PoisonError::into_inner);
                always
                    .get(&principal)
                    .is_some_and(|keys| keys.contains(&wanted))
            })
    }

    async fn record(
        &self,
        session: &SessionId,
        tool: &str,
        arg: Option<&str>,
        scope: ApprovalScope,
        mode: &str,
    ) {
        let granted = key(tool, arg, mode);
        match scope {
            ApprovalScope::Once => {}
            ApprovalScope::Session => {
                let mut sessions = self.session.lock().unwrap_or_else(PoisonError::into_inner);
                sessions.entry(session.clone()).or_default().insert(granted);
            }
            // A real store INSERTs here; this `record` is async for that.
            // No principal (no tenant or no user) keeps nothing: an
            // unowned row could answer anyone's ask.
            ApprovalScope::Always => {
                if let Some(principal) = self.principals.of(session) {
                    let mut always = self.always.lock().unwrap_or_else(PoisonError::into_inner);
                    always.entry(principal).or_default().insert(granted);
                }
            }
        }
    }

    fn forget_session(&self, session: &SessionId) {
        self.session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_grants_are_per_session_and_forgotten() {
        let grants = Grants::new(Default::default());
        let (a, b) = (SessionId::new("acme:a"), SessionId::new("acme:b"));
        grants
            .record(&a, "kb::publish", None, ApprovalScope::Session, "build")
            .await;
        assert!(grants.is_granted(&a, "kb::publish", None, "build"));
        assert!(!grants.is_granted(&b, "kb::publish", None, "build"));
        assert!(!grants.is_granted(&a, "kb::publish", None, "plan"));
        grants.forget_session(&a);
        assert!(!grants.is_granted(&a, "kb::publish", None, "build"));
    }

    #[tokio::test]
    async fn always_needs_a_principal() {
        // No engine attached: no session has a principal, so an `Always`
        // approval stores no row anyone could match.
        let grants = Grants::new(Default::default());
        let a = SessionId::new("acme:a");
        grants
            .record(&a, "kb::publish", None, ApprovalScope::Always, "build")
            .await;
        assert!(!grants.is_granted(&a, "kb::publish", None, "build"));
        assert_eq!(grants.always_of("acme:"), 0);
    }
}
