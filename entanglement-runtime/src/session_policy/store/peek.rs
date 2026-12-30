//! A probe's read of [`SessionPolicies`] (#1042): the engine handle's
//! script checks and test runs are neither a round nor a call of the
//! session, so they never re-resolve a snapshot, store one or announce a
//! `PolicyChanged` (ADR-0270).

use std::sync::Arc;

use entanglement_core::SessionId;

use super::{provisional_ctx, PolicySnapshot, SessionPolicies};
use crate::script::ScriptLimits;
use crate::session_policy::SessionPolicy;

impl SessionPolicies {
    /// `session`'s snapshot as it stands: a live session's stored one as
    /// is, even when a refresh marked it stale; else a throwaway resolution
    /// that nothing keeps.
    pub(crate) fn peek(&self, session: &SessionId) -> Arc<PolicySnapshot> {
        let Some(bound) = self.inner.bound.get() else {
            return PolicySnapshot::new(SessionPolicy::default(), Arc::from(&[][..]));
        };
        let ctx = {
            let entries = self.entries();
            match entries
                .get(session)
                .filter(|_| bound.holly.is_live(session))
            {
                Some(entry) => match &entry.snapshot {
                    Some(snap) => return snap.clone(),
                    None => entry.ctx.clone(),
                },
                None => provisional_ctx(bound, session),
            }
        };
        // Outside the map lock, like every resolution.
        PolicySnapshot::new((bound.resolver)(&ctx), bound.key.clone())
    }

    /// The limits a script launched under `snapshot` runs with: its own,
    /// else the engine default.
    pub(crate) fn limits_in(&self, snapshot: &PolicySnapshot) -> ScriptLimits {
        snapshot.policy.script_limits.unwrap_or_else(|| {
            self.inner
                .bound
                .get()
                .map(|b| b.default_limits)
                .unwrap_or_default()
        })
    }
}
