//! One per-session policy snapshot (#1045, ADR-0270): an embedder answers a
//! single [`SessionPolicyResolver`] with everything a session may reach —
//! its skills, its MCP scope, its script libraries and binding sets, its
//! script limits — and the executor keeps the answer as **one** snapshot per
//! session, so the parts can never disagree with each other.
//!
//! # When it is resolved
//!
//! Once per session, lazily: the executor's fold of its `SessionStarted` (a
//! resume re-emits it) creates the entry, and its first round or read
//! resolves it — after the `ModelChanged` a pin or a spawn's model sends
//! right after the start, so the context carries the real binding. A
//! consumer that reads a session before that fold — an embedder's
//! `McpScopes::prewarm` right after a `Spawn` — gets a provisional answer,
//! replaced (silently) once the start is folded. After that a
//! [`SessionPolicies::refresh`] / [`refresh_tenant`][SessionPolicies::refresh_tenant]
//! / [`refresh_all`][SessionPolicies::refresh_all] only **marks** a snapshot
//! stale — no resolver call, no I/O — and a stale session re-resolves once,
//! lazily, at its next round or tool call. An idle session never asks. The
//! snapshot is dropped when the session ends or hibernates.
//!
//! # What a re-resolve changes
//!
//! Only what is read per call: the next `list_skills`/`load_skill`/script
//! launch sees the new skills, the next `list_mcp`/`mcp_tools`/`mcp` call —
//! a running script's `mcp::` calls included — the new scope (a removed
//! server is refused like any unknown one), the next script launch the new
//! limits. A running script keeps the skills and limits it launched with,
//! and history is never rewritten. The advertised tool surface and the
//! system prompt are not part of the snapshot: they stay fixed for the
//! session's lifetime (the prompt cache, ADR-0202). A re-resolve whose
//! [fingerprint][SessionPolicy::fingerprint] differs emits a persisted
//! `OutEvent::PolicyChanged` carrying it; an unchanged one emits nothing.

use std::sync::Arc;

use entanglement_core::SessionId;

use crate::mcp::{McpScope, McpScopeResolver};
use crate::script::ScriptLimits;
use crate::skills::{SkillRegistry, SkillResolver};

mod fingerprint;
pub(crate) mod store;

pub use crate::script_library::ScriptLibrary;
pub(crate) use store::WeakPolicies;
pub use store::{PolicySnapshot, SessionPolicies};

/// What the resolver knows about the session it answers for. A tenant is
/// the id's own prefix (ADR-0211: everything up to its first `:`), which
/// every sub-agent, successor and fork inherits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyContext {
    pub session: SessionId,
    /// The spawning session, for a sub-agent (its latest `ParentChanged`).
    pub parent: Option<SessionId>,
    /// The agent the session runs as — at its start, or its latest
    /// `AgentChanged` when a stale snapshot re-resolves.
    pub agent: String,
    /// The session's provider: its latest `ModelChanged`, else its agent's
    /// pin, else the engine's `default_model` provider — `None` when none is
    /// known.
    pub provider: Option<String>,
    /// The session's model: its latest `ModelChanged`, else its start's
    /// model (a pin or a resumed binding), else the engine's
    /// `default_model`.
    pub model: Option<String>,
}

/// Everything one session may reach, as the embedder resolved it. Every
/// field's empty default leaves the engine's own behavior: `Default` is the
/// policy of an embedder with no opinion.
#[derive(Clone, Default)]
pub struct SessionPolicy {
    /// The session's skills; `None` reads the live (global) registry.
    pub skills: Option<Arc<SkillRegistry>>,
    /// The session's MCP scope; `None` sees no MCP server. Shared, so every
    /// call hands out the snapshot's own scope rather than a copy.
    pub mcp: Option<Arc<McpScope>>,
    /// Script libraries for this session (#1020, ADR-0271), on top of the
    /// engine's prelude — one of the same name replaces the prelude's. A
    /// badly named one is dropped at resolution, logged.
    pub script_libraries: Vec<ScriptLibrary>,
    /// The embedder binding sets this session's scripts may call, by name
    /// (#1021, ADR-0272); `None` keeps the engine's default selection
    /// ([`BindingSets::with_defaults`](crate::binding_set::BindingSets::with_defaults)).
    /// A name no set has is skipped, logged.
    pub binding_sets: Option<Vec<String>>,
    /// This session's script limits; `None` keeps the engine default
    /// (`script_limits` on the builder).
    pub script_limits: Option<ScriptLimits>,
}

impl SessionPolicy {
    /// A hex HMAC-SHA256 of the whole policy under `key` — what
    /// `PolicyChanged` carries. One-way and keyed: it tells two snapshots
    /// apart, never what is in them, and is comparable only between
    /// digests made under the same key. An MCP scope's token store counts
    /// by its `TokenStore::identity()`, or by its address when it has none
    /// — then comparable only within one process.
    pub fn fingerprint(&self, key: &[u8]) -> String {
        fingerprint::of(self, key)
    }
}

/// The embedder seam: a session → its whole policy. Called at a session's
/// first round or read after its start, and at the first round or read
/// after a refresh marked it stale, on the executor's event loop or a
/// call's task while that session's resolution lock is held: it **must not
/// block, must do no I/O** — answer from memory the embedder keeps current —
/// and **must not call back into [`SessionPolicies`]** for the same session
/// (`snapshot`, an MCP read through its scopes): that deadlocks.
pub type SessionPolicyResolver = Arc<dyn Fn(&PolicyContext) -> SessionPolicy + Send + Sync>;

/// The policy the pre-#1045 setters describe: a `skill_resolver` and an
/// `McpScopes` resolver, both now asked once per session start.
pub(crate) fn from_parts(
    skills: Option<SkillResolver>,
    mcp: Option<McpScopeResolver>,
) -> SessionPolicyResolver {
    Arc::new(move |ctx: &PolicyContext| SessionPolicy {
        skills: skills.as_ref().and_then(|resolve| resolve(&ctx.session)),
        mcp: mcp
            .as_ref()
            .and_then(|resolve| resolve(&ctx.session))
            .map(Arc::new),
        ..SessionPolicy::default()
    })
}

/// A fresh 32-byte key from the OS CSPRNG — the per-engine default, so a
/// default-keyed fingerprint is comparable only within one engine's
/// lifetime. A head that wants fingerprints stable across restarts persists
/// one of these and hands it to `policy_fingerprint_key`.
pub fn random_key() -> Arc<[u8]> {
    let mut key = [0u8; 32];
    if let Err(e) = getrandom::fill(&mut key) {
        // Still unique per process and unguessable to a log reader without
        // it; only its strength degrades.
        tracing::warn!(
            "policy fingerprint key: OS randomness unavailable ({e}); using a weaker one"
        );
        use std::hash::{BuildHasher, RandomState};
        let state = RandomState::new();
        for (i, chunk) in key.chunks_mut(8).enumerate() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            chunk.copy_from_slice(&state.hash_one((i, nanos)).to_le_bytes());
        }
    }
    Arc::from(key.as_slice())
}

#[cfg(test)]
mod tests;
