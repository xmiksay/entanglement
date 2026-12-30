//! One per-session policy snapshot (#1045, ADR-0270): an embedder answers a
//! single [`SessionPolicyResolver`] with everything a session may reach —
//! its skills, its MCP scope, its script libraries and skill sets, its
//! script limits — and the executor keeps the answer as **one** snapshot per
//! session, so the parts can never disagree with each other.
//!
//! # When it is resolved
//!
//! Once, at the session's start: the executor's fold of its
//! `SessionStarted` (a resume re-emits it, so a resumed session resolves
//! afresh). A consumer that reads a session before that fold — an
//! embedder's `McpScopes::prewarm` right after a `Spawn` — gets a
//! provisional answer from the engine's directory, replaced (silently) by
//! the start's. After that only an explicit
//! [`SessionPolicies::refresh`] or [`SessionPolicies::refresh_tenant`]
//! re-resolves it; the snapshot is dropped when the session ends or
//! hibernates.
//!
//! # What a refresh changes
//!
//! Only what is read per call: the next `list_skills`/`load_skill`/script
//! launch sees the new skills, the next `list_mcp`/`mcp_tools`/`mcp` call
//! the new scope (a removed server is refused like any unknown one), the
//! next script launch the new limits. A running script keeps what it
//! launched with, and history is never rewritten. The advertised tool
//! surface and the system prompt are not part of the snapshot: they stay
//! fixed for the session's lifetime (the prompt cache, ADR-0202). A refresh
//! that changes the [fingerprint][SessionPolicy::fingerprint] emits a
//! persisted `OutEvent::PolicyChanged` carrying it; an unchanged one emits
//! nothing.

use std::sync::Arc;

use entanglement_core::SessionId;

use crate::mcp::{McpScope, McpScopeResolver};
use crate::script::ScriptLimits;
use crate::skills::{SkillRegistry, SkillResolver};

mod fingerprint;
mod store;

pub use store::{PolicySnapshot, SessionPolicies};

/// What the resolver knows about the session it answers for. A tenant is
/// the id's own prefix (ADR-0211: everything up to its first `:`), which
/// every sub-agent, successor and fork inherits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyContext {
    pub session: SessionId,
    /// The spawning session, for a sub-agent.
    pub parent: Option<SessionId>,
    /// The agent the session runs as — at its start, or its latest
    /// `AgentChanged` when a refresh re-resolves it.
    pub agent: String,
    /// The session's model, when known (its start pin or latest
    /// `ModelChanged`).
    pub model: Option<String>,
}

/// One named script library as data (#1020 plugs in here): Rune source
/// text, never a compiled Rune type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptLibrary {
    pub name: String,
    pub source: Arc<str>,
}

/// Everything one session may reach, as the embedder resolved it. Every
/// field's empty default leaves the engine's own behavior: `Default` is the
/// policy of an embedder with no opinion.
#[derive(Clone, Default)]
pub struct SessionPolicy {
    /// The session's skills; `None` reads the live (global) registry.
    pub skills: Option<Arc<SkillRegistry>>,
    /// The session's MCP scope; `None` sees no MCP server.
    pub mcp: Option<McpScope>,
    /// Script libraries for this session (#1020). Carried, not yet read.
    pub script_libraries: Vec<ScriptLibrary>,
    /// The embedder skill sets this session gets, by name (#1021). Carried,
    /// not yet read.
    pub skill_sets: Vec<String>,
    /// This session's script limits; `None` keeps the engine default
    /// (`script_limits` on the builder).
    pub script_limits: Option<ScriptLimits>,
}

impl SessionPolicy {
    /// A stable hex digest of the whole policy — what `PolicyChanged`
    /// carries. One-way: it tells two snapshots apart, never what is in
    /// them. Equal policies always give equal fingerprints, across runs.
    pub fn fingerprint(&self) -> String {
        fingerprint::of(self)
    }
}

/// The embedder seam: a session → its whole policy. Called once per session
/// start (and per refresh), so it may do more than a map lookup — but it
/// runs on the executor's event loop: keep it non-blocking.
pub type SessionPolicyResolver = Arc<dyn Fn(&PolicyContext) -> SessionPolicy + Send + Sync>;

/// The policy the pre-#1045 setters describe: a `skill_resolver` and an
/// `McpScopes` resolver, both now asked once per session start.
pub(crate) fn from_parts(
    skills: Option<SkillResolver>,
    mcp: Option<McpScopeResolver>,
) -> SessionPolicyResolver {
    Arc::new(move |ctx: &PolicyContext| SessionPolicy {
        skills: skills.as_ref().and_then(|resolve| resolve(&ctx.session)),
        mcp: mcp.as_ref().and_then(|resolve| resolve(&ctx.session)),
        ..SessionPolicy::default()
    })
}

#[cfg(test)]
mod tests;
