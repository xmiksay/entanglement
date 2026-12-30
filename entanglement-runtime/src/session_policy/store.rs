//! [`SessionPolicies`]: the executor's one snapshot per session, and the
//! embedder's refresh handle on it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use entanglement_core::{Holly, OutEvent, SessionId};

use super::{PolicyContext, SessionPolicy, SessionPolicyResolver};
use crate::script::ScriptLimits;
use crate::skills::SkillRegistry;

/// One session's resolved policy and its fingerprint, shared as is by every
/// consumer until a refresh replaces it.
pub struct PolicySnapshot {
    pub policy: SessionPolicy,
    pub fingerprint: String,
}

impl PolicySnapshot {
    fn of(policy: SessionPolicy) -> Arc<Self> {
        Arc::new(Self {
            fingerprint: policy.fingerprint(),
            policy,
        })
    }
}

/// The per-session snapshots of one engine. Cheap to clone; every clone is
/// the same store. Get it from [`crate::Engine::policies`].
#[derive(Clone, Default)]
pub struct SessionPolicies {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    /// Set once, when the executor spawns; unbound, every read is the
    /// empty default policy and a refresh does nothing.
    bound: OnceLock<Bound>,
    entries: Mutex<HashMap<SessionId, Entry>>,
}

struct Bound {
    holly: Holly,
    resolver: SessionPolicyResolver,
    default_limits: ScriptLimits,
}

struct Entry {
    ctx: PolicyContext,
    snapshot: Arc<PolicySnapshot>,
    /// Resolved by a read before the session's start was folded; its start
    /// resolves it again, with the start's context.
    provisional: bool,
}

impl SessionPolicies {
    /// The session's current snapshot. A session the executor has not seen
    /// start yet resolves provisionally (cached only while it is live).
    pub fn snapshot(&self, session: &SessionId) -> Arc<PolicySnapshot> {
        let Some(bound) = self.inner.bound.get() else {
            return PolicySnapshot::of(SessionPolicy::default());
        };
        if let Some(entry) = self.entries().get(session) {
            return entry.snapshot.clone();
        }
        let info = bound.holly.session_info(session);
        let ctx = PolicyContext {
            session: session.clone(),
            parent: info.as_ref().and_then(|i| i.parent.clone()),
            agent: info.map(|i| i.agent).unwrap_or_default(),
            model: None,
        };
        let snapshot = PolicySnapshot::of((bound.resolver)(&ctx));
        if bound.holly.is_live(session) {
            let entry = Entry {
                ctx,
                snapshot: snapshot.clone(),
                provisional: true,
            };
            return self
                .entries()
                .entry(session.clone())
                .or_insert(entry)
                .snapshot
                .clone();
        }
        snapshot
    }

    /// Re-resolve `session`'s snapshot (trusted, embedder-side only). It
    /// takes effect from the next call on; `true` when its fingerprint
    /// changed, which also emits a persisted `PolicyChanged`. A session
    /// with no snapshot — not started, ended or hibernated — is left alone:
    /// it resolves at its (next) start anyway.
    pub fn refresh(&self, session: &SessionId) -> bool {
        let Some(bound) = self.inner.bound.get() else {
            return false;
        };
        let Some(ctx) = self.entries().get(session).map(|e| e.ctx.clone()) else {
            return false;
        };
        // Outside the lock: the resolver is the embedder's code.
        let fresh = PolicySnapshot::of((bound.resolver)(&ctx));
        {
            let mut entries = self.entries();
            let Some(entry) = entries.get_mut(session) else {
                return false;
            };
            if entry.snapshot.fingerprint == fresh.fingerprint {
                return false;
            }
            entry.snapshot = fresh.clone();
        }
        if bound.holly.is_live(session) {
            bound
                .holly
                .emit_for_session(session, |seq| OutEvent::PolicyChanged {
                    session: session.clone(),
                    seq,
                    fingerprint: fresh.fingerprint.clone(),
                });
        }
        true
    }

    /// [`Self::refresh`] every session whose id starts with `prefix` — a
    /// tenant's (`"acme:"`, ADR-0211). Returns how many changed.
    pub fn refresh_tenant(&self, prefix: &str) -> usize {
        let ids: Vec<SessionId> = self
            .entries()
            .keys()
            .filter(|id| id.to_string().starts_with(prefix))
            .cloned()
            .collect();
        ids.iter().filter(|id| self.refresh(id)).count()
    }

    /// [`Self::refresh`] every session.
    pub fn refresh_all(&self) -> usize {
        self.refresh_tenant("")
    }

    pub(crate) fn bind(
        &self,
        holly: Holly,
        resolver: SessionPolicyResolver,
        default_limits: ScriptLimits,
    ) {
        let bound = Bound {
            holly,
            resolver,
            default_limits,
        };
        if self.inner.bound.set(bound).is_err() {
            tracing::warn!("session policies bound twice; keeping the first executor's");
        }
    }

    /// The one resolution point: the session's `SessionStarted`. A snapshot
    /// already resolved at a start is kept (a re-emitted start never asks
    /// twice); a provisional one is replaced.
    fn start(&self, ctx: PolicyContext) {
        let Some(bound) = self.inner.bound.get() else {
            return;
        };
        if self
            .entries()
            .get(&ctx.session)
            .is_some_and(|e| !e.provisional)
        {
            return;
        }
        let snapshot = PolicySnapshot::of((bound.resolver)(&ctx));
        let mut entries = self.entries();
        if entries.get(&ctx.session).is_some_and(|e| !e.provisional) {
            return;
        }
        entries.insert(
            ctx.session.clone(),
            Entry {
                ctx,
                snapshot,
                provisional: false,
            },
        );
    }

    /// The executor loop's fold: resolve at `SessionStarted`, keep the
    /// context a later refresh resolves with current on `AgentChanged`/
    /// `ModelChanged` (never a re-resolve by itself), and drop the snapshot
    /// when the session ends or hibernates.
    pub(crate) fn fold(&self, event: &OutEvent) {
        match event {
            OutEvent::SessionStarted {
                session,
                parent,
                agent,
                model,
                ..
            } => self.start(PolicyContext {
                session: session.clone(),
                parent: parent.clone(),
                agent: agent.clone(),
                model: model.clone(),
            }),
            OutEvent::AgentChanged { session, agent } => {
                self.note(session, |ctx| ctx.agent = agent.clone())
            }
            OutEvent::ModelChanged { session, model, .. } => {
                self.note(session, |ctx| ctx.model = Some(model.clone()))
            }
            OutEvent::SessionEnded { session, .. }
            | OutEvent::SessionHibernated { session, .. } => {
                self.entries().remove(session);
            }
            _ => {}
        }
    }

    fn note(&self, session: &SessionId, update: impl FnOnce(&mut PolicyContext)) {
        if let Some(entry) = self.entries().get_mut(session) {
            update(&mut entry.ctx);
        }
    }

    pub(crate) fn skills(&self, session: &SessionId) -> Option<Arc<SkillRegistry>> {
        self.snapshot(session).policy.skills.clone()
    }

    pub(crate) fn mcp_scope(&self, session: &SessionId) -> Option<crate::mcp::McpScope> {
        self.snapshot(session).policy.mcp.clone()
    }

    /// The limits a script launched now runs under: the session's, else the
    /// engine default.
    pub(crate) fn script_limits(&self, session: &SessionId) -> ScriptLimits {
        let default = self
            .inner
            .bound
            .get()
            .map(|b| b.default_limits)
            .unwrap_or_default();
        self.snapshot(session)
            .policy
            .script_limits
            .unwrap_or(default)
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Entry>> {
        // Every write replaces a whole entry, so a poisoned map is still whole.
        self.inner
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
