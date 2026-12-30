//! The executor's per-session policy knobs (#1045, ADR-0270): the one
//! [`SessionPolicyResolver`], and the older per-part setters that now only
//! describe its default.

use std::sync::Arc;

use super::ToolExecutorBuilder;
use crate::mcp::McpScopes;
use crate::session_policy::{SessionPolicies, SessionPolicyResolver};
use crate::skills::SkillResolver;

impl ToolExecutorBuilder {
    /// Resolve each session's whole policy — skills, MCP scope, script
    /// libraries (on top of [`Self::script_libraries`]), binding sets, script limits — in one call, lazily at its
    /// first round or snapshot read, kept as one snapshot until
    /// [`SessionPolicies::refresh`] marks it stale (it then re-resolves once,
    /// at its next round or call). Must not block or do I/O. It replaces
    /// what
    /// [`Self::skill_resolver`] and the [`Self::mcp_scopes`] resolver would
    /// answer (the scopes stay the connection cache), and its limits
    /// override [`Self::script_limits`] per session. The executor serves
    /// `load_skill` itself, as with a skill resolver. Default: the policy
    /// those setters describe.
    pub fn session_policy(mut self, resolver: SessionPolicyResolver) -> Self {
        self.session_policy = Some(resolver);
        self.serve_session_skills()
    }

    /// Serve each session its own skills (ADR-0249): `list_skills` and
    /// `load_skill` read the session's
    /// snapshot of `resolver(session)` — asked at its first round or read,
    /// and once more after each refresh mark (#1045) —
    /// falling back to the live registry on `None`. The executor then serves
    /// `load_skill` itself, ahead of any registered one, without writing the
    /// registry (#998); advertising it is the surface's job
    /// ([`crate::Engine::builder`] does it). Default: none.
    pub fn skill_resolver(mut self, resolver: SkillResolver) -> Self {
        self.legacy_skills = Some(resolver);
        self.serve_session_skills()
    }

    /// Session-keyed per-user MCP scopes (#684, ADR-0188): their resolver,
    /// asked at a session's first round or read (and once after each
    /// refresh mark), is the default policy's MCP part. Default: none — no
    /// session sees an MCP server; with a [`Self::session_policy`], a
    /// private cache that scrubs the built-in catalog's provider key env
    /// vars from a stdio server and shares no endpoint state across
    /// processes (an embedder with its own key vars wires these scopes
    /// with its full `secret_env` list).
    pub fn mcp_scopes(mut self, scopes: Arc<McpScopes>) -> Self {
        self.mcp_scopes = Some(scopes);
        self
    }

    /// The engine default for a script run's instruction budget, memory
    /// limit and wall-clock ceiling (#1019); a session policy's own limits
    /// override it per session.
    pub fn script_limits(mut self, limits: crate::script::ScriptLimits) -> Self {
        self.script_limits = Some(limits);
        self
    }

    /// The script-library prelude (#1020, ADR-0271): libraries every
    /// session's scripts may call, live — a `replace` on the handle is seen
    /// by the next launch. A session policy's own libraries add to it (one
    /// of the same name replaces the prelude's). Default: none.
    pub fn script_libraries(mut self, libraries: crate::script_library::ScriptLibraries) -> Self {
        self.script_libraries = libraries;
        self
    }

    /// The embedder binding sets (#1021, ADR-0272): typed Rust functions a
    /// script calls as `<module>::<fn>(…).await`, each graded at the
    /// dispatch seam. A session gets the default selection unless its
    /// policy names its own. Default: none.
    pub fn binding_sets(mut self, sets: crate::binding_set::BindingSets) -> Self {
        self.binding_sets = sets;
        self
    }

    /// The key every policy fingerprint is an HMAC under. Default: random
    /// per executor, so `PolicyChanged` fingerprints compare only within one
    /// engine's lifetime; set a stable secret to compare them across
    /// restarts (and resumes). Keep it secret: it guards the digest of
    /// credentials.
    pub fn policy_fingerprint_key(mut self, key: impl Into<Vec<u8>>) -> Self {
        self.policy_key = Some(Arc::from(key.into()));
        self
    }

    /// The `(provider, model)` an unpinned session runs on — what its
    /// [`PolicyContext`](crate::session_policy::PolicyContext) says when no
    /// agent pin or `ModelChanged` does. [`crate::Engine::builder`] fills
    /// the model from `default_model` and the provider from
    /// `default_provider`. Default: neither known.
    pub fn default_backend(mut self, provider: Option<String>, model: Option<String>) -> Self {
        self.default_backend = (provider, model);
        self
    }

    /// The snapshot store this executor will keep — the handle to refresh
    /// a session's policy through once it runs.
    pub fn policies(&self) -> SessionPolicies {
        self.policies.clone()
    }

    fn serve_session_skills(mut self) -> Self {
        let policies = self.policies.clone();
        self.skills = self
            .skills
            .with_resolver(Arc::new(move |session| policies.skills(session)));
        self
    }
}
