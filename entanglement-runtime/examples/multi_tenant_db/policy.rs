//! Per-tenant policy over the "DB": the permission resolver, the session
//! policy snapshot (MCP scope, binding sets, script libraries) and which
//! providers count as usable.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use entanglement_core::{ExposeSecret, ProviderEntry, SecretString};
use entanglement_runtime::capability::capability_of;
use entanglement_runtime::mcp::{McpScope, McpServerConfig};
use entanglement_runtime::mode::Mode;
use entanglement_runtime::permission::{permission_arg, permission_scope};
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::provider_catalog::ProviderUsable;
use entanglement_runtime::session_policy::{
    PolicyContext, ScriptLibrary, SessionPolicy, SessionPolicyResolver,
};
use entanglement_runtime::{SharedRegistry, ToolRegistry};

use super::db::{tenant_of, Db};
use super::grants::Principals;

/// Grades each call by the calling session's tenant row. Every tenant's
/// rules become a [`Mode`] (deny > ask > allow, first match, #936); an id
/// with no tenant, or an unknown one, is denied.
pub struct TenantResolver {
    pub db: Arc<Db>,
    /// The live registry — never a clone: tools registered after `build`
    /// (`http`, a lazily connected MCP server's) would be missing from one.
    pub tools: SharedRegistry,
}

#[async_trait]
impl PermissionResolver for TenantResolver {
    async fn resolve(&self, ctx: &ResolveCtx<'_>, tool: &str, input: &str) -> Grade {
        let Some(tenant) = tenant_of(ctx.session) else {
            return Grade::deny(format!("tool `{tool}` denied: the session has no tenant"));
        };
        let profile = {
            let tenants = self
                .db
                .tenants
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            match tenants.get(tenant) {
                Some(row) => row.permission.clone(),
                None => return Grade::deny(format!("tool `{tool}` denied: unknown tenant")),
            }
        };
        let mode = Mode::from_permission_profile(&profile);
        // The call's own registry snapshot first: a binding set's function
        // and a session scope's MCP tool are only there (ADR-0272).
        let guard;
        let tools: &ToolRegistry = match ctx.tools {
            Some(tools) => tools,
            None => {
                guard = self.tools.read().unwrap_or_else(PoisonError::into_inner);
                &guard
            }
        };
        let caps = match ctx.capabilities {
            Some(caps) => caps,
            None => capability_of(tool, tools).unwrap_or(&[]),
        };
        let arg = permission_arg(tools, tool, input);
        let kind = permission_scope(tools, tool).arg;
        let graded: Grade = mode.resolve(tool, caps, arg.as_deref(), kind, None).into();
        match graded {
            // A bare `Deny(None)` gets the executor's mode-deny text, which
            // points at `/mode` — a command this head has not got (#1122).
            // Say what actually refused it.
            Grade::Deny(None) => Grade::deny(format!(
                "tool `{tool}` denied by tenant `{tenant}`'s policy — ask its admin"
            )),
            graded => graded,
        }
    }
}

/// One resolver for a session's whole policy (#1045): its user's MCP
/// servers, its tenant's binding sets and libraries, read from the tenant
/// cache. Asked once per session (and again after `policies().refresh*`),
/// on the executor's loop — memory only.
pub fn session_policy(db: Arc<Db>, principals: Arc<Principals>) -> SessionPolicyResolver {
    Arc::new(move |ctx: &PolicyContext| {
        let principal = principals.of(&ctx.session);
        let logged_out = principal.as_deref().is_some_and(|p| db.is_logged_out(p));
        let tenants = db.tenants.read().unwrap_or_else(PoisonError::into_inner);
        let row = tenant_of(&ctx.session).and_then(|t| tenants.get(t));
        let Some(row) = row.filter(|_| !logged_out) else {
            // No tenant row, or its user logged out: no servers, no
            // bindings, no libraries.
            return SessionPolicy {
                binding_sets: Some(Vec::new()),
                ..SessionPolicy::default()
            };
        };
        // The MCP scope is per user (`{tenant}:{user}`): the connection cache
        // keys on it, so `McpScopes::evict_scope(principal)` on logout drops
        // that user's connections only. A session with no user gets none.
        let mcp = principal.map(|principal| {
            let servers: HashMap<String, McpServerConfig> = row
                .mcp
                .iter()
                .filter_map(|(name, url, token)| match http_server(url, token) {
                    Ok(server) => Some((name.clone(), server)),
                    Err(why) => {
                        tracing::warn!(server = %name, %principal, "MCP server refused: {why}");
                        None
                    }
                })
                .collect();
            Arc::new(McpScope {
                key: principal,
                servers,
                token_store: None,
            })
        });
        SessionPolicy {
            mcp,
            binding_sets: Some(row.binding_sets.clone()),
            script_libraries: row
                .libraries
                .iter()
                .map(|(name, source)| ScriptLibrary::new(name.as_str(), source.as_str()))
                .collect(),
            ..SessionPolicy::default()
        }
    })
}

/// A streamable-HTTP MCP server with the tenant's bearer token. Connected
/// lazily on first use, so nothing here touches the network.
///
/// The provider's MCP transport expands `${VAR}` from the **process env** in
/// every header value (#1124), so a tenant whose stored token is
/// `${ANTHROPIC_API_KEY}` would make the engine send that server secret to
/// the tenant's own URL. Until #1124 gives tenant data a verbatim path, a
/// token (the one header built from tenant data) carrying `${` is refused
/// here, never passed on.
///
/// The URL is tenant data too: a real head validates it against an allowlist
/// before storing it, or the engine connects wherever a tenant points it —
/// the site's own internal services included (SSRF; an address-filter hook
/// is #1077).
pub fn http_server(url: &str, token: &SecretString) -> anyhow::Result<McpServerConfig> {
    let token = token.expose_secret();
    anyhow::ensure!(
        !token.contains("${"),
        "a tenant token contains `${{`, which the MCP transport would expand \
         from the server's environment (#1124)"
    );
    Ok(McpServerConfig {
        command: None,
        args: Vec::new(),
        env: HashMap::new(),
        url: Some(url.to_string()),
        headers: HashMap::from([(
            "Authorization".to_string(),
            format!("Bearer {token}").into(),
        )]),
        oauth: None,
        disabled: false,
        description: Some("the tenant's document store".into()),
        capabilities: HashMap::new(),
    })
}

/// `list_models` and the `agent` tool's `model` offer only providers the
/// site holds a key for — the keys live in the DB, not the process env.
///
/// This filters **visibility** only: it builds no backend. A session that
/// picks such a provider resolves it through the engine's `ModelResolver`,
/// so a DB-keyed embedder also supplies one that builds the backend from the
/// DB key (`factory_for` / `resolve_model` with that key) — the
/// `UserProviderStore` shape in `docs/embedding/approvals-mcp-multi-user.md`
/// §7. This offline example has a single scripted model and needs none.
pub fn provider_usable(db: Arc<Db>) -> ProviderUsable {
    Arc::new(move |entry: &ProviderEntry| {
        let keys = db
            .provider_keys
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        keys.contains_key(&entry.name)
    })
}
