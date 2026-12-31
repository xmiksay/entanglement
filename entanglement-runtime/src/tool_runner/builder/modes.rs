//! The executor's `request_mode` knobs (ADR-0267): whether it serves the
//! tool, and the ladder it widens along.

use super::ToolExecutorBuilder;

impl ToolExecutorBuilder {
    /// Serve the `request_mode` tool (ADR-0267). Off: a call gets a tool
    /// error and never parks a card; it stays non-maskable, so this is the
    /// one way to drop it — pass [`Self::request_mode_spec`] to a custom
    /// surface ([`crate::Engine::builder`] does that for its own). Default:
    /// on.
    pub fn request_mode(mut self, enabled: bool) -> Self {
        self.request_mode = enabled;
        self
    }

    /// The modes narrowest → widest that `request_mode` widens along
    /// (ADR-0267) — the engine's `EngineConfig::mode_ladder`, which
    /// [`crate::Engine::builder`] forwards here. As in core, an empty
    /// ladder compares nothing, so nothing widens and the tool is not
    /// served. Default (never called): the built-in ladder.
    pub fn mode_ladder(mut self, ladder: Vec<String>) -> Self {
        self.mode_ladder = Some(ladder);
        self
    }

    /// The `request_mode` this executor serves, for the advertised surface
    /// ([`crate::tool_advertising::surface::SurfaceSources`]): `None` when
    /// [`Self::request_mode`] is off or the ladder has nothing to widen into
    /// — the executor then refuses every call to it (ADR-0267).
    pub fn request_mode_spec(&self) -> Option<crate::request_mode::ServedRequestMode> {
        match &self.mode_ladder {
            Some(ladder) => self.request_mode_spec_along(ladder),
            None => self.request_mode_spec_along(&crate::mode::BUILTIN_LADDER),
        }
    }

    /// [`Self::request_mode_spec`] as if `ladder` were set — what
    /// [`crate::EngineBuilder`] serves before it forwards its ladder here.
    pub(crate) fn request_mode_spec_along<S: AsRef<str>>(
        &self,
        ladder: &[S],
    ) -> Option<crate::request_mode::ServedRequestMode> {
        self.request_mode
            .then(|| crate::request_mode::ServedRequestMode::for_ladder(ladder))
            .flatten()
    }
}
