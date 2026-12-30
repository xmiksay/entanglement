//! [`SessionPolicies`]: the executor's one snapshot per session, and the
//! embedder's refresh handle on it.
//!
//! A session's entry is created at its start (or a first read) **unresolved**;
//! the resolver runs at its first round or read, and again after each
//! refresh mark. Locking: an entry's `gate` serializes its resolutions (and
//! orders their `PolicyChanged`s) and is held across the resolver call; the
//! map lock guards every read and write of the map and is never held across
//! the resolver. A gate is always taken before the map lock, never while
//! holding it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, Weak};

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

/// A [`SessionPolicies`] that does not keep its engine's store alive — what
/// an `McpScopes` shared across engines holds.
pub(crate) struct WeakPolicies(Weak<Inner>);

impl WeakPolicies {
    pub(crate) fn upgrade(&self) -> Option<SessionPolicies> {
        self.0.upgrade().map(|inner| SessionPolicies { inner })
    }

    pub(crate) fn alive(&self) -> bool {
        self.0.strong_count() > 0
    }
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

/// What a `Resume`'s replayed log said about a session, kept only until its
/// start and for at most [`HINT_TTL`] — a resume that never starts must not
/// leave one behind for a later session of the same id.
struct ResumeHint {
    fingerprint: Option<String>,
    provider_model: Option<(String, String)>,
    learned: std::time::Instant,
}

const HINT_TTL: std::time::Duration = std::time::Duration::from_secs(60);

struct Entry {
    ctx: PolicyContext,
    /// `None` until the first resolution.
    snapshot: Option<Arc<PolicySnapshot>>,
    /// What an unresolved entry's first answer is compared against: the
    /// last fingerprint a resumed session's log recorded.
    baseline: Option<String>,
    /// Created by a read before the session's start was folded.
    provisional: bool,
    /// Bumped by the start and every refresh; `resolved` is the mark the
    /// snapshot answers, so no resolution stores an answer older than one
    /// already stored, and a mark that moved during one leaves it stale.
    marked: u64,
    resolved: u64,
    /// Serializes this entry's resolutions, and tells this entry apart from
    /// a later one for the same id (a resume after a hibernate).
    gate: Arc<Mutex<()>>,
}

impl Entry {
    fn unresolved(ctx: PolicyContext, baseline: Option<String>, provisional: bool) -> Self {
        Self {
            ctx,
            snapshot: None,
            baseline,
            provisional,
            marked: 1,
            resolved: 0,
            gate: Arc::default(),
        }
    }
}

impl SessionPolicies {
    /// The session's current snapshot, resolved first when it is new or a
    /// refresh marked it stale. A live session not seen starting yet gets a
    /// provisional entry; any other unknown id a one-off answer, never
    /// cached.
    pub fn snapshot(&self, session: &SessionId) -> Arc<PolicySnapshot> {
        let Some(bound) = self.inner.bound.get() else {
            return PolicySnapshot::new(SessionPolicy::default(), Arc::from(&[][..]));
        };
        let gate = {
            let mut entries = self.entries();
            let live = bound.holly.is_live(session);
            match entries.get(session) {
                // A session whose end the executor never folded (a lagged
                // broadcast): drop it here.
                Some(_) if !live => {
                    entries.remove(session);
                    None
                }
                Some(Entry {
                    snapshot: Some(snap),
                    marked,
                    resolved,
                    ..
                }) if marked == resolved => return snap.clone(),
                Some(e) => Some(e.gate.clone()),
                None if live => {
                    let ctx = provisional_ctx(bound, session);
                    let entry = Entry::unresolved(ctx, None, true);
                    let gate = entry.gate.clone();
                    entries.insert(session.clone(), entry);
                    Some(gate)
                }
                None => None,
            }
        };
        match gate {
            Some(gate) => self.revalidate(bound, session, &gate),
            None => PolicySnapshot::new(
                (bound.resolver)(&provisional_ctx(bound, session)),
                bound.key.clone(),
            ),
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
    ///
    /// A tenant is an id's first segment, the one prefix every sub-agent,
    /// successor and fork inherits: a root `acme:team:1` spawns `acme:<id>`,
    /// so a narrower `"acme:team"` would silently miss its sub-agents. A
    /// `tenant` with an inner `:` is therefore an error — refresh such a
    /// group per session.
    pub fn refresh_tenant(&self, tenant: &str) -> anyhow::Result<usize> {
        let tenant = tenant.strip_suffix(':').unwrap_or(tenant);
        if tenant.contains(':') {
            anyhow::bail!(
                "`{tenant}` is not a tenant: a tenant is a session id's first segment \
                 (sub-agents inherit only that), so it holds no `:`"
            );
        }
        let prefix = format!("{tenant}:");
        Ok(self.mark(|id| id.to_string().starts_with(&prefix)))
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

    pub(crate) fn downgrade(&self) -> WeakPolicies {
        WeakPolicies(Arc::downgrade(&self.inner))
    }

    pub(crate) fn bind(&self, bound: Bound) {
        if self.inner.bound.set(bound).is_err() {
            tracing::warn!("session policies bound twice; keeping the first executor's");
        }
    }

    /// Whether `session` belongs to this store's engine — how an
    /// `McpScopes` shared by two engines picks the right store.
    /// Only a live session counts: a dead engine's store never claims a
    /// session another engine resumed.
    pub(crate) fn owns(&self, session: &SessionId) -> bool {
        self.inner
            .bound
            .get()
            .is_some_and(|b| b.holly.is_live(session))
    }

    /// Resolve a new or stale entry once per mark, in mark order: the gate
    /// lets one resolution run at a time, and its answer is stored only if
    /// the entry is still the one it read (no hibernate/resume, no start
    /// replacing a provisional context in between). A mark that moved
    /// meanwhile leaves the entry stale for the next read.
    fn revalidate(
        &self,
        bound: &Bound,
        session: &SessionId,
        gate: &Arc<Mutex<()>>,
    ) -> Arc<PolicySnapshot> {
        let _serial = lock(gate);
        let (ctx, mark, provisional, old) = {
            let entries = self.entries();
            match entries.get(session) {
                Some(e) if Arc::ptr_eq(&e.gate, gate) => {
                    if let Some(snap) = e.snapshot.as_ref().filter(|_| e.marked == e.resolved) {
                        return snap.clone();
                    }
                    let old = (e.snapshot.clone(), e.baseline.clone());
                    (e.ctx.clone(), e.marked, e.provisional, old)
                }
                // Replaced or gone while we waited: read afresh.
                _ => {
                    drop(entries);
                    return self.snapshot(session);
                }
            }
        };
        let fresh = PolicySnapshot::new((bound.resolver)(&ctx), bound.key.clone());
        // Before the map lock: hashing is the costly part.
        let changed = match old {
            (Some(snap), _) => snap.fingerprint() != fresh.fingerprint(),
            (None, baseline) => baseline.is_some_and(|b| b != fresh.fingerprint()),
        };
        let mut entries = self.entries();
        let Some(entry) = entries
            .get_mut(session)
            .filter(|e| Arc::ptr_eq(&e.gate, gate) && e.provisional == provisional)
        else {
            return fresh;
        };
        // Stored even when unchanged: an equal fingerprint can still hide a
        // swapped store behind a reused address.
        entry.snapshot = Some(fresh.clone());
        entry.baseline = None;
        entry.resolved = mark;
        // Under the map lock, so it never follows the fold that drops the
        // entry at the session's end (core may still retire the session in
        // the instant after `is_live`: such an emit keeps a real seq on its
        // retired cell, ADR-0239).
        if changed && bound.holly.is_live(session) {
            emit(bound, session, &fresh);
        }
        fresh
    }

    pub(crate) fn skills(&self, session: &SessionId) -> Option<Arc<SkillRegistry>> {
        self.snapshot(session).policy.skills.clone()
    }

    pub(crate) fn mcp_scope(&self, session: &SessionId) -> Option<Arc<crate::mcp::McpScope>> {
        self.snapshot(session).policy.mcp.clone()
    }

    /// The session's chosen binding sets; `None`: the engine's defaults.
    pub(crate) fn binding_sets(&self, session: &SessionId) -> Option<Vec<String>> {
        self.snapshot(session).policy.binding_sets.clone()
    }

    /// The session's own script libraries (the prelude is the caller's).
    pub(crate) fn script_libraries(&self, session: &SessionId) -> Vec<super::ScriptLibrary> {
        self.snapshot(session).policy.script_libraries.clone()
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

/// The context of a session read before its start was folded: what the
/// engine's directory knows, the engine defaults for the backend.
fn provisional_ctx(bound: &Bound, session: &SessionId) -> PolicyContext {
    let info = bound.holly.session_info(session);
    PolicyContext {
        session: session.clone(),
        parent: info.as_ref().and_then(|i| i.parent.clone()),
        agent: info.map(|i| i.agent).unwrap_or_default(),
        provider: bound.default_provider.clone(),
        model: bound.default_model.clone(),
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
