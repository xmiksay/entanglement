//! The executor's script-tool knobs (ADR-0269): the on/off switch (#1029)
//! and the settings a script run reads — the `http` module, trusted
//! folders, host namespaces. Split out of `builder.rs` along the 400-line
//! cap; the binding sets, libraries and limits sit with the session policy
//! setters, which they feed.

use std::sync::Arc;

use super::ToolExecutorBuilder;

impl ToolExecutorBuilder {
    /// Serve the `script` tool (#1029). Off removes it entirely: it is not
    /// advertised, a call gets the unknown-tool error, and no discovery or
    /// tool text mentions scripts — `list_skills` lists no script libraries
    /// or bindings, `mcp_tools` no script names, `poll`/`load_skill` no
    /// script handles or `.rn` runs, and the `http` tool (reachable from a
    /// script only) is not registered. A mode rule naming `script` stays
    /// inert, like one naming any absent tool. Off with a script-only
    /// setting configured ([`Self::script_conflicts`]) is a
    /// [`crate::Engine::builder`] error; this bare builder warns and ignores
    /// it. Default: on.
    pub fn script(mut self, enabled: bool) -> Self {
        self.script = enabled;
        self
    }

    /// Whether this executor serves `script` ([`Self::script`]) — what a
    /// custom surface passes to
    /// [`build_surface`](crate::tool_advertising::surface::build_surface).
    pub fn script_enabled(&self) -> bool {
        self.script
    }

    /// The script-only settings that contradict [`Self::script`] off: each
    /// named by its setter. Empty when the tool is on or none is set. A
    /// session policy's own binding sets, libraries and limits cannot be
    /// seen here; with the tool off nothing binds, lists or reads them.
    /// [`Self::script_trusted`] is not one: its folders' files stay
    /// write-protected (every write asks) whether or not `script` is served.
    pub fn script_conflicts(&self) -> Vec<&'static str> {
        if self.script {
            return Vec::new();
        }
        let set = [
            ("binding_sets", self.binding_sets.roots().next().is_some()),
            ("script_libraries", !self.script_libraries.get().is_empty()),
            ("host_namespace", !self.host_namespaces.is_empty()),
            ("http_gate", self.http_gate.is_some()),
            ("script_limits", self.script_limits.is_some()),
        ];
        set.into_iter()
            .filter_map(|(name, on)| on.then_some(name))
            .collect()
    }

    /// Enable the script `http` module (ADR-0227) over `gate`'s `http_auth`
    /// credentials: `spawn` registers the `http` tool with this same gate, so
    /// injection and the forced per-host approval can never come from two
    /// different gates. Default: no `http` tool at all.
    pub fn http_gate(mut self, gate: Arc<crate::http_gate::HttpGate>) -> Self {
        self.http_gate = Some(gate);
        self
    }

    /// Trusted script folders, canonical (ADR-0228): a `script(path)` inside
    /// one runs card-free, nested calls force-allowed (denies still win); a
    /// plain `Vec` is trusted like the project layer. A write into one always
    /// asks, in every mode — also with [`Self::script`] off, so it is no
    /// script-only setting. Default: none.
    pub fn script_trusted(
        mut self,
        folders: impl Into<crate::script_trust::TrustedFolders>,
    ) -> Self {
        self.script_trusted = folders.into();
        self
    }

    /// Register a host script namespace (ADR-0249): a script `<ns>::<fn>(#{…})`
    /// surface backed by one of the caller's registered tools. Each run
    /// resolves the session's function set through
    /// [`HostNamespace::resolver`][crate::host_ns::HostNamespace::resolver]
    /// and generates one binding per function; a call dispatches to the
    /// backing tool with `{"tool": "<fn>", "args": {…}}`. The tool's
    /// [`call_grading`][crate::tools::Tool::call_grading] grades each call
    /// as its target. Default: none.
    pub fn host_namespace(mut self, ns: crate::host_ns::HostNamespace) -> Self {
        self.host_namespaces.push(ns);
        self
    }
}
