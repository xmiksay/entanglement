//! [`SessionPolicies`]: the executor's one snapshot per session, and the
//! embedder's refresh handle on it.
//!
//! Locking: an entry's `gate` serializes its re-resolves (and orders their
//! `PolicyChanged`s); the map lock guards every read and write of the map.
//! A gate is always taken before the map lock, never while holding it, and
//! the resolver runs under neither.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};

use entanglement_core::{AgentCatalog, Holly, OutEvent, SessionId};

use super::{PolicyContext, SessionPolicy, SessionPolicyResolver};
use crate::script::ScriptLimits;
use crate::skills::SkillRegistry;

// The executor loop's fold and the start resolution, split out along the
// 400-line cap.
mod fold;

/// One session's resolved policy, shared as is by every consumer until a
/// re-resolve replaces it. Its fingerprint is computed on first use.
pub struct PolicySnapshot {
    pub policy: SessionPolicy,
    key: Arc<[u8]>,
    print: OnceLock<String>,
}

impl PolicySnapshot {
    fn new(policy: SessionPolicy, key: Arc<[u8]>) -> Arc<Self> {
        Arc::new(Self {
            policy,
            key,
            print: OnceLock::new(),
        })
    }

    /// The policy's fingerprint under this engine's key.
    pub fn fingerprint(&self) -> &str {
        self.print
            .get_or_init(|| self.policy.fingerprint(&self.key))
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
    /// empty default policy and a refresh marks nothing.
    bound: OnceLock<Bound>,
    entries: Mutex<HashMap<SessionId, Entry>>,
    /// What a `Resume`'s replayed log says about a session, until its start.
    resumed: Mutex<HashMap<SessionId, ResumeHint>>,
}

pub(crate) struct Bound {
    pub holly: Holly,
    pub resolver: SessionPolicyResolver,
    pub default_limits: ScriptLimits,
    pub key: Arc<[u8]>,
    pub agents: Arc<RwLock<AgentCatalog>>,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
}

#[derive(Default)]
struct ResumeHint {
    fingerprint: Option<String>,
    provider_model: Option<(String, String)>,
}

struct Entry {
    ctx: PolicyContext,
    snapshot: Arc<PolicySnapshot>,
    /// Resolved by a read before the session's start was folded.
    provisional: bool,
    /// Bumped by every refresh; `resolved` is the mark the snapshot
    /// answers, so a re-resolve never stores an answer older than one
    /// already stored.
    marked: u64,
    resolved: u64,
    /// Serializes this entry's re-resolves, and tells this entry apart from
    /// a later one for the same id (a resume after a hibernate).
    gate: Arc<Mutex<()>>,
}

impl Entry {
    fn new(ctx: PolicyContext, snapshot: Arc<PolicySnapshot>, provisional: bool) -> Self {
        Self {
            ctx,
            snapshot,
            provisional,
            marked: 0,
            resolved: 0,
            gate: Arc::default(),
        }
    }
}

impl SessionPolicies {
    /// The session's current snapshot, re-resolved first when a refresh
    /// marked it stale. A live session not seen starting yet resolves
    /// provisionally; any other unknown id gets a one-off answer, never
    /// cached.
    pub fn snapshot(&self, session: &SessionId) -> Arc<PolicySnapshot> {
        let Some(bound) = self.inner.bound.get() else {
            return PolicySnapshot::new(SessionPolicy::default(), Arc::from(&[][..]));
        };
        let gate = {
            let mut entries = self.entries();
            match entries.get(session) {
                // A session whose end the executor never folded (a lagged
                // broadcast): drop it here.
                Some(_) if !bound.holly.is_live(session) => {
                    entries.remove(session);
                    None
                }
                Some(e) if e.marked == e.resolved => return e.snapshot.clone(),
                Some(e) => Some(e.gate.clone()),
                None => None,
            }
        };
        match gate {
            Some(gate) => self.revalidate(bound, session, &gate),
            None => self.provisional(bound, session),
        }
    }

    /// Mark `session`'s snapshot stale (trusted, embedder-side only): no
    /// resolver call here — it re-resolves at its next round or tool call.
    /// `true` when a live session was marked.
    pub fn refresh(&self, session: &SessionId) -> bool {
        self.mark(|id| id == session) > 0
    }

    /// Mark every session of `tenant` stale — ids starting `"<tenant>:"`
    /// (ADR-0211); a trailing `:` on `tenant` is allowed. Returns how many
    /// were marked; each costs a flag flip.
    pub fn refresh_tenant(&self, tenant: &str) -> usize {
        let prefix = format!("{}:", tenant.strip_suffix(':').unwrap_or(tenant));
        self.mark(|id| id.to_string().starts_with(&prefix))
    }

    /// Mark every live session stale; returns how many.
    pub fn refresh_all(&self) -> usize {
        self.mark(|_| true)
    }

    fn mark(&self, pick: impl Fn(&SessionId) -> bool) -> usize {
        let Some(bound) = self.inner.bound.get() else {
            return 0;
        };
        let mut entries = self.entries();
        // A sweep for free: entries whose end was never folded go here.
        entries.retain(|id, _| bound.holly.is_live(id));
        let mut marked = 0;
        for (id, entry) in entries.iter_mut() {
            if pick(id) {
                entry.marked += 1;
                marked += 1;
            }
        }
        marked
    }

    pub(crate) fn bind(&self, bound: Bound) {
        if self.inner.bound.set(bound).is_err() {
            tracing::warn!("session policies bound twice; keeping the first executor's");
        }
    }

    /// Whether `session` belongs to this store's engine — how an
    /// `McpScopes` shared by two engines picks the right store.
    pub(crate) fn owns(&self, session: &SessionId) -> bool {
        self.inner.bound.get().is_some_and(|b| {
            self.entries().contains_key(session)
                || b.holly.is_live(session)
                || b.holly.session_info(session).is_some()
        })
    }

    /// A first read of a session not folded yet: a live one is cached as
    /// provisional, anything else answered once.
    fn provisional(&self, bound: &Bound, session: &SessionId) -> Arc<PolicySnapshot> {
        let info = bound.holly.session_info(session);
        let ctx = PolicyContext {
            session: session.clone(),
            parent: info.as_ref().and_then(|i| i.parent.clone()),
            agent: info.map(|i| i.agent).unwrap_or_default(),
            provider: bound.default_provider.clone(),
            model: bound.default_model.clone(),
        };
        let snapshot = PolicySnapshot::new((bound.resolver)(&ctx), bound.key.clone());
        let mut entries = self.entries();
        if !bound.holly.is_live(session) {
            return snapshot;
        }
        entries
            .entry(session.clone())
            .or_insert_with(|| Entry::new(ctx, snapshot, true))
            .snapshot
            .clone()
    }

    /// Re-resolve a stale entry once per mark, in mark order: the gate lets
    /// one re-resolve run at a time, and its answer is stored only if the
    /// entry is still the one it read (no hibernate/resume in between).
    fn revalidate(
        &self,
        bound: &Bound,
        session: &SessionId,
        gate: &Arc<Mutex<()>>,
    ) -> Arc<PolicySnapshot> {
        let _serial = lock(gate);
        let (ctx, mark, old) = {
            let entries = self.entries();
            match entries.get(session) {
                Some(e) if Arc::ptr_eq(&e.gate, gate) => {
                    if e.marked == e.resolved {
                        return e.snapshot.clone();
                    }
                    (e.ctx.clone(), e.marked, e.snapshot.clone())
                }
                // Replaced or gone while we waited: read afresh.
                _ => {
                    drop(entries);
                    return self.snapshot(session);
                }
            }
        };
        let fresh = PolicySnapshot::new((bound.resolver)(&ctx), bound.key.clone());
        let changed = fresh.fingerprint() != old.fingerprint();
        let mut entries = self.entries();
        let Some(entry) = entries
            .get_mut(session)
            .filter(|e| Arc::ptr_eq(&e.gate, gate))
        else {
            return fresh;
        };
        // Stored even when unchanged: an equal fingerprint can still hide a
        // swapped store behind a reused address.
        entry.snapshot = fresh.clone();
        entry.resolved = mark;
        // Under the map lock, so it can never follow the fold that drops the
        // entry at the session's end.
        if changed && bound.holly.is_live(session) {
            emit(bound, session, &fresh);
        }
        fresh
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

    fn entries(&self) -> MutexGuard<'_, HashMap<SessionId, Entry>> {
        lock(&self.inner.entries)
    }
}

/// Every write replaces whole values, so a poisoned lock still holds a
/// consistent one.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn emit(bound: &Bound, session: &SessionId, snapshot: &PolicySnapshot) {
    bound
        .holly
        .emit_for_session(session, |seq| OutEvent::PolicyChanged {
            session: session.clone(),
            seq,
            fingerprint: snapshot.fingerprint().to_string(),
        });
}
