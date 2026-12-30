//! The scope's discovery side (ADR-0188 + ADR-0226): the server rows
//! `list_mcp` and a head's own listing render, and the declines for an
//! `mcp__*` call the scope cannot serve. Split out of `scoped.rs` along the
//! 400-line file cap.

use std::collections::HashMap;

use entanglement_core::SessionId;

use super::super::tool::namespaced_tool_name;
use super::super::transport_label;
use super::{owning_server, McpScope, McpScopes};
use crate::tools::ToolRegistry;

/// One server of a scope as the heads and the model see it.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerRow {
    pub name: String,
    pub description: Option<String>,
    /// `"stdio"` or `"http"`.
    pub transport: String,
    pub connected: bool,
    /// The server's tools — empty unless connected.
    pub tools: Vec<ServerTool>,
    /// Declares `oauth:`; `auth_required` when no credential is stored yet.
    pub oauth: bool,
    pub auth_required: bool,
}

/// One tool of a connected server.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerTool {
    /// The registered `mcp__<server>__<tool>` name.
    pub name: String,
    /// The tool's own description, as the server lists it.
    pub description: String,
}

impl McpScopes {
    /// The session's server rows — empty for a session the resolver leaves
    /// out. Listing never connects anything.
    pub fn rows(&self, session: &SessionId) -> Vec<ServerRow> {
        self.scope_of(session)
            .map(|scope| self.scope_rows(&scope))
            .unwrap_or_default()
    }

    /// One row per usable server of `scope`, name-sorted. Tool names come
    /// from this scope's live connections only.
    pub fn scope_rows(&self, scope: &McpScope) -> Vec<ServerRow> {
        // Snapshot this scope's connected tool names and release the cache
        // lock: the rows below read the token store, which must not happen
        // under a lock every scoped dispatch also takes.
        let connected: HashMap<String, Vec<ServerTool>> = {
            let cache = self.cache.lock().expect("scope cache lock poisoned");
            scope
                .servers
                .keys()
                .filter_map(|name| {
                    let server = cache.get(&(scope.key.clone(), name.clone()))?;
                    let tools = server.tools.iter().map(|t| ServerTool {
                        name: t.name().into_owned(),
                        description: t.description().to_string(),
                    });
                    Some((name.clone(), tools.collect()))
                })
                .collect()
        };
        let usable = super::usable_servers(&scope.servers).0;
        let mut rows: Vec<ServerRow> = scope
            .servers
            .iter()
            .filter(|(name, _)| usable.contains(&name.as_str()))
            .map(|(name, cfg)| {
                let connected = connected.get(name);
                let has_token = || {
                    scope
                        .token_store
                        .as_ref()
                        .and_then(|store| store.load(name).ok().flatten())
                        .is_some()
                };
                ServerRow {
                    name: name.clone(),
                    description: cfg.description.clone(),
                    transport: transport_label(cfg),
                    connected: connected.is_some(),
                    tools: connected.cloned().unwrap_or_default(),
                    oauth: cfg.oauth.is_some(),
                    auth_required: connected.is_none() && cfg.oauth.is_some() && !has_token(),
                }
            })
            .collect();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }

    /// The decline for an `mcp__*` call the session's scope cannot serve,
    /// given the call's already-overlaid `registry`. `None` when `tool` is
    /// not an MCP name or the registry holds it.
    pub fn scope_decline(
        &self,
        session: &SessionId,
        registry: &ToolRegistry,
        tool: &str,
    ) -> Option<String> {
        if !tool.starts_with("mcp__") || registry.contains(tool) {
            return None;
        }
        Self::decline_for_scope(self.scope_of(session).as_deref(), registry, tool)
    }

    /// [`Self::scope_decline`] over a scope already read.
    pub(crate) fn decline_for_scope(
        scope: Option<&McpScope>,
        registry: &ToolRegistry,
        tool: &str,
    ) -> Option<String> {
        if !tool.starts_with("mcp__") || registry.contains(tool) {
            return None;
        }
        let owner = scope.and_then(|scope| owning_server(scope, tool));
        Some(match owner {
            Some(server) => missing_tool_decline(&server, tool),
            None => unknown_server_decline(server_name_of(tool).unwrap_or(tool)),
        })
    }
}

/// Parse `mcp__<server>__<tool>` into `server` — `None` for a name that
/// isn't namespaced this way (a host tool, or malformed).
pub(crate) fn server_name_of(tool_name: &str) -> Option<&str> {
    tool_name.strip_prefix("mcp__")?.split("__").next()
}

/// The decline for an MCP name matching no server the session can see.
pub(crate) fn unknown_server_decline(server: &str) -> String {
    format!("no MCP server named `{server}` — list_mcp shows the available ones")
}

/// The decline for a known `server` that has no tool `tool` (a registered
/// `mcp__<server>__<tool>` name).
fn missing_tool_decline(server: &str, tool: &str) -> String {
    let short = tool
        .strip_prefix(&namespaced_tool_name(server, ""))
        .unwrap_or(tool);
    format!(
        "mcp server `{server}` has no tool named `{short}` — \
         mcp_tools {{\"name\": \"{server}\"}} lists its tools"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_name_of_parses_the_namespaced_form_only() {
        assert_eq!(server_name_of("mcp__srv__search"), Some("srv"));
        assert_eq!(server_name_of("mcp__srv__"), Some("srv"));
        assert_eq!(server_name_of("bash"), None);
        assert_eq!(server_name_of(""), None);
    }

    #[test]
    fn a_missing_tool_is_named_by_its_short_name() {
        let msg = missing_tool_decline("my.docs", "mcp__my_docs__nope");
        assert!(msg.contains("no tool named `nope`"), "{msg}");
    }
}
