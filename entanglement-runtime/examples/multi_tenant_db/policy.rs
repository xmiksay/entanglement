//! Per-tenant policy over the "DB": the permission resolver, the session
//! policy snapshot (MCP scope, binding sets, script libraries), the `kb::`
//! binding set reaching tenant data, and which providers count as usable.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use entanglement_core::{ExposeSecret, PermissionProfile, ProviderEntry, SecretString};
use entanglement_runtime::binding_set::{
    BindingCall, BindingError, BindingFn, BindingSet, BindingSets, BindingType,
};
use entanglement_runtime::capability::{capability_of, Capability};
use entanglement_runtime::mcp::{McpScope, McpServerConfig};
use entanglement_runtime::mode::Mode;
use entanglement_runtime::permission::{permission_arg, permission_scope};
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::provider_catalog::ProviderUsable;
use entanglement_runtime::session_policy::{
    PolicyContext, ScriptLibrary, SessionPolicy, SessionPolicyResolver,
};
use entanglement_runtime::{SharedRegistry, ToolRegistry};
use serde_json::json;

use super::db::{tenant_of, Db};

/// Grades each call by the calling session's tenant row. Every tenant's
/// rules become a [`Mode`] (deny > ask > allow, first match, #936); an
/// unknown tenant is denied with its own reason.
pub struct TenantResolver {
    pub db: Arc<Db>,
    /// The live registry — never a clone: tools registered after `build`
    /// (`http`, a lazily connected MCP server's) would be missing from one.
    pub tools: SharedRegistry,
}

#[async_trait]
impl PermissionResolver for TenantResolver {
    async fn resolve(&self, ctx: &ResolveCtx<'_>, tool: &str, input: &str) -> Grade {
        let permission = {
            let tenants = self
                .db
                .tenants
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            match tenants.get(tenant_of(ctx.session)) {
                Some(row) => row.permission,
                None => return Grade::deny(format!("tool `{tool}` denied: unknown tenant")),
            }
        };
        let mode = Mode::from_permission_profile(&PermissionProfile::new(permission));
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
        mode.resolve(tool, caps, arg.as_deref(), kind, None).into()
    }
}

/// One resolver for a session's whole policy (#1045): its tenant's MCP
/// servers, binding sets and libraries, read from the tenant cache. Asked
/// once per session (and again after `policies().refresh_tenant`), on the
/// executor's loop — memory only.
pub fn session_policy(db: Arc<Db>) -> SessionPolicyResolver {
    Arc::new(move |ctx: &PolicyContext| {
        let tenant = tenant_of(&ctx.session);
        let tenants = db.tenants.read().unwrap_or_else(PoisonError::into_inner);
        let Some(row) = tenants.get(tenant) else {
            // No row: no servers, no bindings, no libraries.
            return SessionPolicy {
                binding_sets: Some(Vec::new()),
                ..SessionPolicy::default()
            };
        };
        let servers: HashMap<String, McpServerConfig> = row
            .mcp
            .iter()
            .map(|(name, url, token)| (name.clone(), http_server(url, token)))
            .collect();
        SessionPolicy {
            // The scope key is the tenant: `McpScopes::evict_scope(tenant)`
            // drops its connections on logout, and every session of the
            // tenant shares them.
            mcp: Some(Arc::new(McpScope {
                key: tenant.to_string(),
                servers,
                token_store: None,
            })),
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
fn http_server(url: &str, token: &SecretString) -> McpServerConfig {
    let bearer = format!("Bearer {}", token.expose_secret());
    McpServerConfig {
        command: None,
        args: Vec::new(),
        env: HashMap::new(),
        url: Some(url.to_string()),
        headers: HashMap::from([("Authorization".to_string(), bearer.into())]),
        oauth: None,
        disabled: false,
        description: Some("the tenant's document store".into()),
        capabilities: HashMap::new(),
    }
}

/// The `kb::` binding set: typed Rust closures a script calls as
/// `kb::search(q).await` / `kb::note(text).await`, each reaching only the
/// calling session's tenant's rows. Graded at the dispatch seam under its
/// path (`kb::note`), so a tenant's rules can deny or ask for it.
pub fn kb_bindings(db: Arc<Db>) -> anyhow::Result<BindingSets> {
    let (read_db, write_db) = (db.clone(), db);
    let kb = BindingSet::new("kb", "The tenant's knowledge base")
        .function(
            BindingFn::new("search", move |call: BindingCall| {
                let db = read_db.clone();
                async move {
                    let tenant = call
                        .tenant()
                        .ok_or_else(|| BindingError::denied("no tenant"))?;
                    let query = call
                        .arg("query")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let notes = db.notes.lock().unwrap_or_else(PoisonError::into_inner);
                    let hits: Vec<&str> = notes
                        .iter()
                        .filter(|(t, note)| t == tenant && note.contains(query))
                        .map(|(_, note)| note.as_str())
                        .collect();
                    Ok(json!(hits))
                }
            })
            .param("query", BindingType::String, "text the note must contain")
            .returns(BindingType::List)
            .capabilities(&[Capability::Read])
            .doc("The tenant's notes containing `query`."),
        )
        .function(
            BindingFn::new("note", move |call: BindingCall| {
                let db = write_db.clone();
                async move {
                    let tenant = call
                        .tenant()
                        .ok_or_else(|| BindingError::denied("no tenant"))?;
                    let text = call
                        .arg("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let mut notes = db.notes.lock().unwrap_or_else(PoisonError::into_inner);
                    notes.push((tenant.to_string(), text.to_string()));
                    Ok(serde_json::Value::Null)
                }
            })
            .param("text", BindingType::String, "the note")
            .returns(BindingType::Null)
            .capabilities(&[Capability::Write])
            .doc("Store a note for the tenant."),
        );
    BindingSets::new(vec![kb])
}

/// `list_models` and the `agent` tool's `model` offer only providers the
/// site holds a key for — the keys live in the DB, not the process env.
pub fn provider_usable(db: Arc<Db>) -> ProviderUsable {
    Arc::new(move |entry: &ProviderEntry| {
        let keys = db
            .provider_keys
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        keys.contains_key(&entry.name)
    })
}
