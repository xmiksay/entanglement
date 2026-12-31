//! `skutter`'s MCP layer over the library's `entanglement_runtime::mcp`: one
//! scope ([`LocalMcp`]) holding the user's `mcp:` servers for every session,
//! the coding protocol's `McpList`/`McpAdd`/`McpRemove`/`McpAuth` (#939), live
//! add/remove and the OAuth browser/device flows (#375, ADR-0153, #932). The
//! library keeps the transports, the lazy connect and the `TokenStore` seam;
//! scopes are its only MCP attach route (#941).

use std::sync::{Arc, OnceLock};

use entanglement_core::{SessionId, TokenStore};
use entanglement_runtime::mcp::*;
use entanglement_runtime::session_policy::SessionPolicies;

pub mod browser;
pub mod env_headers;
pub mod live;
pub mod oauth_ops;
pub mod responder;

pub use live::{mcp_add, mcp_reconnect, mcp_remove, ServerConfigs};
pub use responder::spawn_mcp_responder;

/// The key of `skutter`'s one scope: a single-user head shares every
/// connection across its sessions.
const SCOPE_KEY: &str = "skutter";

/// The user's configured servers as one MCP scope every session resolves to.
/// `configs` is the live mirror of every *configured* server (including a
/// `disabled` one), so a live add/remove reaches the next call without a
/// restart.
#[derive(Clone)]
pub struct LocalMcp {
    pub configs: ServerConfigs,
    /// Where an `oauth:` server's credential lives (`skutter`'s managed
    /// `mcp-tokens.yml`, #966).
    pub tokens: Arc<dyn TokenStore>,
    pub scopes: Arc<McpScopes>,
    /// The engine's policy snapshots, bound once it is built: every session
    /// reads its scope from its snapshot (#1045), so a live add/remove
    /// refreshes them to reach running sessions.
    policies: Arc<OnceLock<SessionPolicies>>,
}

impl LocalMcp {
    /// The scope over `configs` and `tokens`. `http` (#559) is the shared
    /// endpoint pool every connect rides; `secret_env` (the catalog's provider
    /// key envs, #164) is scrubbed from every stdio server spawned.
    pub fn new(
        configs: ServerConfigs,
        tokens: Arc<dyn TokenStore>,
        http: entanglement_core::HttpClient,
        secret_env: Vec<String>,
    ) -> Self {
        let resolver = {
            let (configs, tokens) = (configs.clone(), tokens.clone());
            Arc::new(move |_: &SessionId| Some(scope_of(&configs, &tokens)))
        };
        Self {
            scopes: McpScopes::new(resolver, http, secret_env),
            configs,
            tokens,
            policies: Arc::default(),
        }
    }

    /// Bind the built engine's policy snapshots (see [`Self::changed`]).
    pub fn bind_policies(&self, policies: SessionPolicies) {
        let _ = self.policies.set(policies);
    }

    /// The configured server set changed: re-resolve every session's
    /// snapshot, so its next `list_mcp`/`mcp` call sees the change.
    pub(crate) fn changed(&self) {
        if let Some(policies) = self.policies.get() {
            policies.refresh_all();
        }
    }

    /// The scope as it stands now, header `${VAR}`s resolved.
    pub fn scope(&self) -> McpScope {
        scope_of(&self.configs, &self.tokens)
    }

    /// The configured servers as written — `${VAR}`s unresolved, the form a
    /// live change carries forward and persists.
    pub(crate) fn configured(&self) -> std::collections::HashMap<String, McpServerConfig> {
        self.configs
            .lock()
            .expect("MCP server-config mutex poisoned")
            .clone()
    }

    /// One row per usable server; listing never connects anything.
    pub fn rows(&self) -> Vec<ServerRow> {
        self.scopes.scope_rows(&self.scope())
    }

    /// Drop `server`'s connection, so its next call reconnects with the
    /// current config and credential; the other servers stay connected.
    pub fn evict(&self, server: &str) {
        self.scopes.evict_server(SCOPE_KEY, server);
    }

    /// Drop a removed `server`'s connection for good: no call — not even one
    /// still holding a session snapshot from before the removal — can
    /// reconnect it (and respawn a stdio child) until a re-add.
    pub fn retire(&self, server: &str) {
        self.scopes.retire_server(SCOPE_KEY, server);
    }
}

/// The scope over `configs`, header `${VAR}`s resolved from the process env
/// here — the library sends header values verbatim (#1124).
fn scope_of(configs: &ServerConfigs, tokens: &Arc<dyn TokenStore>) -> McpScope {
    let servers = configs
        .lock()
        .expect("MCP server-config mutex poisoned")
        .clone();
    McpScope {
        key: SCOPE_KEY.to_string(),
        servers: env_headers::expand_servers(servers, &env_headers::process_env),
        token_store: Some(tokens.clone()),
    }
}

/// The handles a head reads MCP state through — the TUI `/tools` view lists
/// the scope's servers and the registry's tools from these.
#[derive(Clone)]
pub struct McpHandles {
    pub registry: crate::tools::SharedRegistry,
    pub mcp: LocalMcp,
}
