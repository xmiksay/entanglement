//! [`ResolveCtx`]: what a [`PermissionResolver`][super::PermissionResolver]
//! is told about one ask besides the call itself.

use std::sync::PoisonError;

use entanglement_core::SessionId;

use crate::capability::Capability;
use crate::tools::{SharedRegistry, ToolRegistry};

/// Which session of a call's ancestor chain a resolver grades, and who made
/// the call (#936). The executor asks once per session in the chain — the
/// calling session first, then each ancestor — and folds the answers
/// least-privilege, so a resolver need only decide `session`'s own grade.
///
/// `#[non_exhaustive]`: outside this crate build one with [`Self::new`] and
/// the `with_*` setters, so a later field is not a breaking change.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct ResolveCtx<'a> {
    /// The session being graded: the caller, then each of its ancestors.
    pub session: &'a SessionId,
    /// The session that made the call. A resolver with a side effect per call
    /// (`skutter`'s `pre_tool_use` hook) runs it once, on the origin's ask.
    pub origin: &'a SessionId,
    /// The capabilities the call grades as: the ones its tool names per call
    /// (ADR-0249, [`Tool::call_grading`][crate::tools::Tool::call_grading]),
    /// else the declared ones of the tool in the registry it dispatches
    /// against ([`Self::tools`]), else a runtime-owned tool's own. The
    /// executor fills it on every ask it makes; `None`: the tool is unknown,
    /// or a hand-built ask ([`Self::new`]).
    pub capabilities: Option<&'a [Capability]>,
    /// The registry the call dispatches against — the shared one plus what
    /// only this call's snapshot holds (a session scope's MCP tools, #941; a
    /// script run's embedder bindings, ADR-0272). A resolver reads a tool's
    /// permission argument and scope here, or the call's own tool is not
    /// found. `None` (a hand-built ask): the resolver's own registry.
    pub tools: Option<&'a ToolRegistry>,
}

impl std::fmt::Debug for ResolveCtx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolveCtx")
            .field("session", self.session)
            .field("origin", self.origin)
            .field("capabilities", &self.capabilities)
            .field("tools", &self.tools.map(|t| t.names()))
            .finish()
    }
}

impl<'a> ResolveCtx<'a> {
    /// The context for a call `session` makes itself — no ancestor, no
    /// per-call capabilities, no dispatching registry.
    pub fn new(session: &'a SessionId) -> Self {
        Self {
            session,
            origin: session,
            capabilities: None,
            tools: None,
        }
    }

    /// The same ask, made by `origin` (an ancestor's grade of a descendant's
    /// call).
    #[must_use]
    pub fn with_origin(mut self, origin: &'a SessionId) -> Self {
        self.origin = origin;
        self
    }

    /// The same ask, grading as `capabilities` ([`Self::capabilities`]).
    #[must_use]
    pub fn with_capabilities(mut self, capabilities: Option<&'a [Capability]>) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// The same ask, dispatching against `tools` ([`Self::tools`]).
    #[must_use]
    pub fn with_tools(mut self, tools: Option<&'a ToolRegistry>) -> Self {
        self.tools = tools;
        self
    }

    /// [`Self::capabilities`], else — a hand-built ask carries none — the
    /// declared ones of `tool` in `registry`; empty for an unknown tool.
    pub(crate) fn capabilities_in(&self, tool: &str, registry: &ToolRegistry) -> &'a [Capability] {
        self.capabilities
            .or_else(|| crate::capability::capability_of(tool, registry))
            .unwrap_or(&[])
    }

    /// Whether `session` is the caller (not an ancestor being clamped).
    pub fn is_origin(&self) -> bool {
        self.session == self.origin
    }
}

/// Run `f` over the call's dispatching registry ([`ResolveCtx::tools`]),
/// else `shared` under a brief read lock.
pub(crate) fn with_registry<R>(
    ctx: &ResolveCtx<'_>,
    shared: &SharedRegistry,
    f: impl FnOnce(&ToolRegistry) -> R,
) -> R {
    match ctx.tools {
        Some(tools) => f(tools),
        None => f(&shared.read().unwrap_or_else(PoisonError::into_inner)),
    }
}
