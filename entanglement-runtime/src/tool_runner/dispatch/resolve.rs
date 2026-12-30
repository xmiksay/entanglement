//! The registry a call runs against (ADR-0226, #941): the session's MCP
//! scope swaps in its own `mcp__*` tools, lazily connecting the server the
//! call names. A script's call waits on that connect no longer than its
//! remaining budget; a model's call waits the connect's own ceiling.

use crate::mcp::unknown_server_decline;
use crate::tool_advertising;
use crate::tools::ToolRegistry;

use super::{Dispatcher, Via};

impl Dispatcher {
    /// Resolve `tool`'s registry, connecting its MCP server lazily if need
    /// be. `Err` is the refusal text.
    pub(super) async fn resolve_tools(
        &self,
        tool: &str,
        via: Via<'_>,
    ) -> Result<ToolRegistry, String> {
        // An MCP tool is not registered until it connects, so it is never
        // one that declares itself unbounded.
        match via.budget(false).filter(|_| tool.starts_with("mcp__")) {
            Some(budget) => tokio::time::timeout(budget, self.resolve(tool))
                .await
                .unwrap_or_else(|_| Err(connect_cut(tool))),
            None => self.resolve(tool).await,
        }
    }

    /// The session's MCP scope now: a probe's pinned snapshot's (#1042),
    /// else the one `scopes` reads for the session.
    pub(crate) fn mcp_scope(
        &self,
        scopes: &crate::mcp::McpScopes,
    ) -> Option<std::sync::Arc<crate::mcp::McpScope>> {
        match &self.pinned {
            Some(snapshot) => snapshot.policy.mcp.clone(),
            None => scopes.scope_of(&self.session),
        }
    }

    async fn resolve(&self, tool: &str) -> Result<ToolRegistry, String> {
        let tools = match &self.mcp_scopes {
            Some(scopes) => {
                // One read of the session's scope for both: a re-resolve in
                // between must not overlay one scope and decline by another.
                let scope = self.mcp_scope(scopes);
                let tools = scopes
                    .overlay_for_scope(scope.as_deref(), self.tools.clone(), tool)
                    .await?;
                if let Some(decline) =
                    crate::mcp::McpScopes::decline_for_scope(scope.as_deref(), &tools, tool)
                {
                    return Err(decline);
                }
                tools
            }
            None => self.tools.clone(),
        };
        if tools.contains(tool)
            || crate::plan_tasks::is_state_tool(tool)
            || tool == crate::tool_names::REQUEST_MODE_TOOL
        {
            return Ok(tools);
        }
        if let Some(server) = crate::mcp::server_name_of(tool) {
            return Err(unknown_server_decline(server));
        }
        Err(tool_advertising::unknown_tool_reply(&tools, tool))
    }
}

/// The catchable error a script gets when its budget ran out resolving an
/// MCP call — its server was still connecting.
fn connect_cut(tool: &str) -> String {
    let server = crate::mcp::server_name_of(tool).unwrap_or(tool);
    format!(
        "mcp server `{server}` was still connecting when the script's time budget ran out — \
         a later call connects it again"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cut_names_the_server_and_the_budget() {
        let msg = connect_cut("mcp__slow__ping");
        assert!(msg.contains("`slow`"), "{msg}");
        assert!(msg.contains("time budget ran out"), "{msg}");
    }
}
