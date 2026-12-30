//! Session-keyed MCP scopes (#684, #941) — the one way an embedder attaches
//! MCP servers, and the runtime consumption of ADR-0184's per-user credential
//! seam.
//!
//! The embedder supplies an [`McpScopeResolver`] — a closure from `SessionId`
//! to that session's [`McpScope`] — and the runtime consults it at discovery
//! (`list_mcp`/`mcp_tools`) and dispatch time. A single-user head returns the
//! same scope for every session; a multi-user one derives the scope's `key`
//! (an opaque string) from its own user identity, and its credential slice is
//! typically `entanglement_provider::user_scoped(store, user)`, so the
//! provider crate's user-id type never enters this crate (ADR-0181).
//!
//! A session's `mcp__*` namespace is entirely scope-owned: `list_mcp` lists
//! only its scope's servers, and its dispatch snapshots carry the scope's
//! tools in place of any `mcp__*` entry. Same-named servers in two scopes
//! stay distinct structurally, via the `(scope key, server)` connection cache
//! — tool names stay `mcp__<server>__<tool>` and leak no user identity to the
//! model (ADR-0181 rejected name-spacing). A session the resolver leaves out
//! (`None`) sees no MCP server.
//!
//! Connections are lazy and cached per `(scope key, server)` for the process
//! lifetime — eviction is the embedder's explicit [`McpScopes::evict_scope`]
//! call (logout, a changed server set or credential), or
//! [`McpScopes::evict_server`] for one server's change.
//!
//! Under an executor the resolver is the MCP part of the default session
//! policy (#1045), asked lazily at a session's first round or snapshot read:
//! the session reads that snapshot until a `SessionPolicies::refresh` marks
//! it stale, then re-resolves once at its next round or call. A `session_policy` replaces
//! it outright — its `mcp` field is the scope, and these scopes are then
//! only the connection cache. Called directly (no executor), it still
//! answers per call: keep it an in-memory lookup.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use entanglement_core::SessionId;

use crate::tools::{Tool, ToolRegistry};

use super::{McpClient, McpServerConfig};

/// One session's MCP scope, resolved by the embedder.
#[derive(Clone)]
pub struct McpScope {
    /// Opaque cache key the embedder derives from its own user identity —
    /// sessions resolving to the same key share connections and credentials.
    pub key: String,
    /// This scope's server set — the same shape as the config `mcp:` map,
    /// including `capabilities` hints and optional `oauth:` blocks.
    pub servers: HashMap<String, McpServerConfig>,
    /// The scope's credential slice (e.g. `user_scoped(store, user)`),
    /// consulted for any server carrying an `oauth:` block. `None` with an
    /// OAuth server present means every call to it fails as auth-required.
    pub token_store: Option<Arc<dyn entanglement_core::TokenStore>>,
}

/// The embedder-supplied seam: session → scope. `None` means the session
/// sees no MCP server. Keep it an in-memory lookup.
pub type McpScopeResolver = Arc<dyn Fn(&SessionId) -> Option<McpScope> + Send + Sync>;

/// A connected per-scope server: the shared client and its registered-shape
/// tool proxies.
struct ScopeServer {
    tools: Vec<Arc<dyn Tool>>,
    /// Keeps the connection (and a stdio server's child) alive as long as the
    /// cache entry does — the tool proxies above each hold their own
    /// `Arc<McpClient>` clone already, this field just makes the ownership
    /// explicit.
    _client: Arc<McpClient>,
}

/// The per-scope MCP connection cache + overlay entry points. Construct one
/// per embedded engine and hand it to
/// [`ToolExecutor::builder`][crate::tool_runner::ToolExecutor::builder].
pub struct McpScopes {
    resolver: McpScopeResolver,
    /// The shared endpoint pool (#559) every scope's HTTP transport rides.
    http: entanglement_core::HttpClient,
    /// Provider API-key env vars scrubbed from stdio children (#164).
    secret_env: Arc<[String]>,
    /// `(scope key, server)` → connected entry. Process-lifetime; see
    /// [`evict_scope`][Self::evict_scope].
    cache: Mutex<ScopeCache>,
    /// Per-`(scope key, server)` connect guard — the #556 double-checked
    /// pattern, so two concurrent first calls connect once.
    connecting: Mutex<ConnectGuards>,
    /// Scope key → eviction counts; a connect caches its entry only if
    /// neither its scope's nor its server's count changed since it started.
    generations: Mutex<HashMap<String, Generations>>,
    /// The policy snapshots of every executor over these scopes (#1045),
    /// held weakly so a dropped engine's store (and its `Holly`) goes away:
    /// while one lives, a session's scope is its own engine's snapshot's,
    /// not `resolver`'s answer.
    policies: Mutex<Vec<crate::session_policy::WeakPolicies>>,
}

/// One scope's eviction counts: the whole scope's and each server's — and
/// the servers removed from it ([`McpScopes::retire_server`]).
#[derive(Default)]
struct Generations {
    scope: u64,
    servers: HashMap<String, u64>,
    retired: std::collections::HashSet<String>,
}

/// `(scope key, server)` → connected entry.
type ScopeCache = HashMap<(String, String), Arc<ScopeServer>>;
/// `(scope key, server)` → its in-flight connect lock.
type ConnectGuards = HashMap<(String, String), Arc<tokio::sync::Mutex<()>>>;

impl McpScopes {
    pub fn new(
        resolver: McpScopeResolver,
        http: entanglement_core::HttpClient,
        secret_env: Vec<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            resolver,
            http,
            secret_env: Arc::from(secret_env),
            cache: Mutex::new(HashMap::new()),
            connecting: Mutex::new(HashMap::new()),
            generations: Mutex::new(HashMap::new()),
            policies: Mutex::new(Vec::new()),
        })
    }

    /// The session's scope: its policy snapshot's once an executor runs
    /// over these scopes, else the resolver's answer.
    ///
    /// Shared by several engines, a session reads the store of the one
    /// engine that knows it; an id two engines know, or none of several,
    /// sees no MCP server — never another engine's servers.
    /// A shared handle — the snapshot's own scope, never a copy.
    pub fn scope_of(&self, session: &SessionId) -> Option<Arc<McpScope>> {
        let store = {
            let mut stores = self.policies.lock().expect("scope policies lock poisoned");
            stores.retain(|weak| weak.alive());
            let mut live = stores.iter().filter_map(|weak| weak.upgrade());
            match stores.len() {
                0 => return (self.resolver)(session).map(Arc::new),
                1 => live.next(),
                _ => {
                    let mut owners = live.filter(|p| p.owns(session));
                    match (owners.next(), owners.next()) {
                        (Some(store), None) => Some(store),
                        _ => {
                            tracing::warn!(%session, "MCP scopes shared by several engines: no single owner, no MCP server");
                            None
                        }
                    }
                }
            }
        };
        store?.mcp_scope(session)
    }

    /// The resolver this was built with — the default policy's MCP part.
    pub(crate) fn resolver(&self) -> McpScopeResolver {
        self.resolver.clone()
    }

    /// Read every session's scope from `policies` from now on.
    pub(crate) fn attach(&self, policies: &crate::session_policy::SessionPolicies) {
        self.policies
            .lock()
            .expect("scope policies lock poisoned")
            .push(policies.downgrade());
    }

    /// Connect `server` in `scope` now (or return its cached connection) and
    /// hand back its registered `mcp__<server>__<tool>` names — for a head
    /// that adds or re-authorizes a server live and wants the outcome at
    /// once rather than on the next call.
    ///
    /// A server [retired](Self::retire_server) in this scope connects again
    /// here once `scope` lists it (a re-add); if that connect fails it stays
    /// retired.
    pub async fn connect(&self, scope: &McpScope, server: &str) -> anyhow::Result<Vec<String>> {
        let revived = scope.servers.contains_key(server) && self.unretire(&scope.key, server);
        let connected = self.ensure_server(scope, server).await;
        if revived && connected.is_err() {
            self.retire_server(&scope.key, server);
        }
        let connected = connected?;
        Ok(connected
            .tools
            .iter()
            .map(|t| t.name().into_owned())
            .collect())
    }

    /// The dispatch overlay for a call to `tool`: for a scoped session,
    /// replace the snapshot's `mcp__*` entries with the scope's own tools —
    /// lazily connecting the one server `tool` belongs to first. `Err` is a
    /// user-facing tool-error string (auth-required, connect failure) the
    /// caller replies with; the model sees a normal failed tool call, which is
    /// what a multi-user embedder keys its authorization prompt off.
    pub async fn overlay_registry_for_call(
        &self,
        session: &SessionId,
        base: ToolRegistry,
        tool: &str,
    ) -> Result<ToolRegistry, String> {
        self.overlay_for_scope(self.scope_of(session).as_deref(), base, tool)
            .await
    }

    /// [`Self::overlay_registry_for_call`] over a scope already read — a
    /// dispatch reads the session's once for the overlay and the decline.
    pub(crate) async fn overlay_for_scope(
        &self,
        scope: Option<&McpScope>,
        base: ToolRegistry,
        tool: &str,
    ) -> Result<ToolRegistry, String> {
        let Some(scope) = scope else {
            return Ok(base);
        };
        if let Some(name) = owning_server(scope, tool) {
            self.ensure_server(scope, &name)
                .await
                .map_err(|e| render_scope_error(&name, &e))?;
        }
        Ok(self.replace_mcp_tools(scope, base))
    }

    /// Drop a scope's cached connections (logout, a changed server set —
    /// config drift under an unchanged key is invisible to the cache, so a
    /// changed URL or store *requires* this). The next call reconnects fresh;
    /// dropping the last `Arc<McpClient>` reaps a stdio server's child.
    ///
    /// Under an executor a session keeps its policy snapshot's scope, so
    /// eviction alone does not cut a running session off: a logout (or a
    /// changed server set) also calls `policies().refresh(..)` /
    /// `refresh_tenant(..)` so the session re-resolves to its new scope
    /// (#1045).
    pub fn evict_scope(&self, key: &str) {
        let mut cache = self.cache.lock().expect("scope cache lock poisoned");
        // Bumped under the cache lock: a connect that started before this
        // eviction cannot land after it.
        self.generations
            .lock()
            .expect("scope generation lock poisoned")
            .entry(key.to_string())
            .or_default()
            .scope += 1;
        cache.retain(|(k, _), _| k != key);
        drop(cache);
        self.connecting
            .lock()
            .expect("scope connect-guard lock poisoned")
            .retain(|(k, _), _| k != key);
    }

    /// Drop one server's cached connection in a scope — a live add, remove
    /// or re-authorization of `server` — leaving the scope's other
    /// connections (and a stdio server's state) alone.
    pub fn evict_server(&self, key: &str, server: &str) {
        let mut cache = self.cache.lock().expect("scope cache lock poisoned");
        *self
            .generations
            .lock()
            .expect("scope generation lock poisoned")
            .entry(key.to_string())
            .or_default()
            .servers
            .entry(server.to_string())
            .or_default() += 1;
        let cache_key = (key.to_string(), server.to_string());
        cache.remove(&cache_key);
        drop(cache);
        self.connecting
            .lock()
            .expect("scope connect-guard lock poisoned")
            .remove(&cache_key);
    }

    /// Swap the snapshot's `mcp__*` tools for the scope's cached ones.
    fn replace_mcp_tools(&self, scope: &McpScope, mut base: ToolRegistry) -> ToolRegistry {
        base.unregister_prefix("mcp__");
        let cache = self.cache.lock().expect("scope cache lock poisoned");
        for name in scope.servers.keys() {
            if let Some(server) = cache.get(&(scope.key.clone(), name.clone())) {
                for tool in &server.tools {
                    base.register_arc(tool.clone());
                }
            }
        }
        base
    }
}

/// Which of the scope's servers a namespaced tool name belongs to, matching by
/// the same sanitized prefix [`McpTool::new`](super::McpTool::new) registers
/// under — so a server name that was sanitized (`my server` → `my_server`)
/// still matches its own tools. A disabled or clashed-out server owns
/// nothing: unreachable, like `list_mcp` never lists it.
fn owning_server(scope: &McpScope, tool: &str) -> Option<String> {
    super::tool::owning_server(usable_servers(&scope.servers).0, tool).map(str::to_string)
}

/// The servers that can register tools — not disabled and, by name order,
/// not clashing with an earlier one ([`names_clash`](super::names_clash)) —
/// plus each skipped `(server, clashes with)`.
fn usable_servers(servers: &HashMap<String, McpServerConfig>) -> (Vec<&str>, Vec<(&str, &str)>) {
    let mut names: Vec<&str> = servers
        .iter()
        .filter(|(_, cfg)| !cfg.disabled)
        .map(|(name, _)| name.as_str())
        .collect();
    names.sort_unstable();
    let (mut kept, mut skipped): (Vec<&str>, Vec<(&str, &str)>) = (Vec::new(), Vec::new());
    for name in names {
        match kept.iter().find(|k| super::names_clash(k, name)) {
            Some(other) => skipped.push((name, other)),
            None => kept.push(name),
        }
    }
    (kept, skipped)
}

/// The servers of `servers` a scope can use — not `disabled` and not
/// ignored over a tool-name clash ([`clash_warnings`]) — name-sorted.
pub fn usable_server_names(servers: &HashMap<String, McpServerConfig>) -> Vec<&str> {
    usable_servers(servers).0
}

/// One line per server in `servers` a scope ignores because its tool names
/// clash with an earlier one's — for a head to show with its other config
/// warnings.
pub fn clash_warnings(servers: &HashMap<String, McpServerConfig>) -> Vec<String> {
    usable_servers(servers)
        .1
        .into_iter()
        .map(|(name, other)| {
            format!(
                "MCP server `{name}` ignored: its tool names would collide with server \
                 `{other}`'s (`{}` vs `{}`) — rename one",
                super::tool::namespaced_tool_name(other, ""),
                super::tool::namespaced_tool_name(name, "")
            )
        })
        .collect()
}

fn auth_required_message(name: &str) -> String {
    format!(
        "MCP server `{name}` requires authorization for this user; \
         complete the authorization flow and retry"
    )
}

/// Flatten an [`ensure_server`][McpScopes::ensure_server] failure into the
/// tool-error string the model sees, keeping the auth-required case crisp —
/// both the precheck refusal and a live 401 (`is_auth_required`) render the
/// same way, so the embedder has one message shape to key off.
fn render_scope_error(name: &str, e: &anyhow::Error) -> String {
    if entanglement_core::is_auth_required(e) {
        return auth_required_message(name);
    }
    let msg = format!("{e:#}");
    if msg.contains("requires authorization for this user") {
        msg
    } else {
        format!("MCP server `{name}` connect failed: {msg}")
    }
}

// The connect side — the guarded lazy connect and the eviction generations —
// split out along the 400-line file cap.
#[path = "scoped_connect.rs"]
mod connect;

// `list_mcp`'s rows, the dispatch declines and the tool-name helpers, split
// out along the 400-line file cap (a `#[path]` child, so private fields stay
// reachable).
#[path = "scoped_list.rs"]
mod list;
pub(crate) use list::{server_name_of, unknown_server_decline};
pub use list::{ServerRow, ServerTool};

#[cfg(test)]
#[path = "scoped_tests.rs"]
mod tests;
