//! `skutter inspect mcp` (#558).
//!
//! Surfaces the *resolved* MCP scope — the user's `mcp:` config entries —
//! without spawning the engine or connecting to anything: every enabled server
//! (ADR-0226: registered = available, nothing connects at startup), its
//! transport, its description and whether an OAuth-protected one already has
//! a stored credential, then a line for any server a tool-name clash
//! knocks out. This
//! is the static picture; live connection status is `/mcp list`'s job.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};

use crate::config::Config;
use crate::state::McpTokenStore;
use entanglement_runtime::mcp::{clash_warnings, transport_label, usable_server_names};

/// Resolve the user config for `cwd` and print its MCP servers.
pub fn inspect_mcp(cwd: &Path) -> Result<()> {
    let resolved = Config::resolve(cwd).context("resolving user config")?;
    let token_store = McpTokenStore::load();
    print!("{}", render_mcp(&resolved.config, &token_store));
    Ok(())
}

fn render_mcp(config: &Config, tokens: &McpTokenStore) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "registered MCP servers (available; connect on first mcp_tools/mcp call):"
    );
    // The scope's own rule: a disabled or clashed-out server is no server
    // (a clash shows only as its warning line below).
    let servers = usable_server_names(&config.mcp);
    if servers.is_empty() {
        let _ = writeln!(out, "  (none)");
    }
    for name in servers {
        let server = &config.mcp[name];
        let auth = match (server.oauth.is_some(), tokens.has(name)) {
            (false, _) => "",
            (true, true) => " [oauth: authenticated]",
            (true, false) => " [oauth: needs auth]",
        };
        let _ = writeln!(out, "  {name} ({}){auth}", transport_label(server));
        if let Some(d) = &server.description {
            let _ = writeln!(out, "    {d}");
        }
    }
    for warning in clash_warnings(&config.mcp) {
        let _ = writeln!(out, "  {warning}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use entanglement_core::{Permission, PermissionProfile};
    use std::collections::HashMap;

    fn empty_config() -> Config {
        Config {
            agent: None,
            mode: None,
            provider: None,
            model: None,
            verbose: false,
            permissions: PermissionProfile::new(Permission::Allow),
            modes: HashMap::new(),
            hooks: Default::default(),
            mcp: HashMap::new(),
            http_auth: Default::default(),
            untrusted_http_rules: Default::default(),
            script_trusted: Default::default(),
            scoped_rules: Vec::new(),
            max_turns: None,
            idle_ttl: None,
            auto_compact: None,
            editor: None,
            session_retention_days: 30,
            tui: Default::default(),
            undo: Default::default(),
        }
    }

    #[test]
    fn empty_config_reports_no_servers() {
        let rendered = render_mcp(&empty_config(), &McpTokenStore::at(None));
        assert!(rendered.contains("registered MCP servers"), "{rendered}");
        assert!(rendered.contains("  (none)"), "{rendered}");
    }

    #[test]
    fn a_user_server_shows_up_with_its_description() {
        let mut config = empty_config();
        config.mcp.insert(
            "docs".to_string(),
            entanglement_runtime::mcp::McpServerConfig {
                command: Some("docs-server".to_string()),
                args: vec![],
                env: HashMap::new(),
                url: None,
                headers: HashMap::new(),
                disabled: false,
                capabilities: HashMap::new(),
                oauth: None,
                description: Some("project docs".to_string()),
            },
        );
        let mut off = config.mcp["docs"].clone();
        off.disabled = true;
        config.mcp.insert("off".to_string(), off);
        let rendered = render_mcp(&config, &McpTokenStore::at(None));
        assert!(rendered.contains("  docs (stdio)"), "{rendered}");
        assert!(rendered.contains("    project docs"), "{rendered}");
        assert!(
            !rendered.contains("off"),
            "a disabled server is not listed: {rendered}"
        );
    }

    /// A server a name clash knocks out shows only in its warning, never in
    /// the available list — the same rule the live scope applies.
    #[test]
    fn a_clashed_out_server_is_only_warned_about() {
        let mut config = empty_config();
        let cfg: entanglement_runtime::mcp::McpServerConfig =
            serde_yaml::from_str("command: x").unwrap();
        // `a.b` registers as `a_b`, so the two clash; `a.b` sorts first.
        config.mcp.insert("a.b".to_string(), cfg.clone());
        config.mcp.insert("a_b".to_string(), cfg);
        let rendered = render_mcp(&config, &McpTokenStore::at(None));
        assert!(rendered.contains("  a.b (stdio)"), "{rendered}");
        assert!(!rendered.contains("  a_b (stdio)"), "{rendered}");
        assert!(rendered.contains("`a_b` ignored"), "{rendered}");
    }
}
