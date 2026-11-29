//! Minimal multi-tenant embedding example (issue #315, `docs/embedding.md`).
//!
//! Compiled (not just documented) so the guide can't silently drift from the
//! real API: `make lint`/`make check-lean` run `clippy --all-targets` over
//! this crate with and without `--no-default-features`, which includes this
//! file. Run it directly with `cargo run -p entanglement-runtime --example
//! embedded --no-default-features`.
//!
//! Demonstrates, against the lean embeddable library (no CLI/TUI/transport
//! deps):
//! - one `Holly` serving two tenants, sessions namespaced `{tenant}:{uuid}`;
//! - ownership filtering on the `subscribe()` fan-out so tenant B never sees
//!   tenant A's events;
//! - a custom `PermissionResolver`/`GrantStore` pair (the #311 pluggable
//!   policy seam) deciding tool grades per tenant instead of the CLI's
//!   file-backed defaults;
//! - a session-keyed MCP scope resolver (#684) giving each tenant its own MCP
//!   server set and OAuth credential slice, with no `UserId` in this crate
//!   (ADR-0181).
//!
//! Uses `EchoLlm` (the `EngineConfig` default) so the example needs no
//! provider key and produces deterministic output.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use entanglement_core::{
    AgentCatalog, ApprovalScope, EngineConfig, Holly, InMsg, OutEvent, Permission,
    PermissionProfile, SessionId,
};
use entanglement_runtime::capability::capability_of;
use entanglement_runtime::mode::Mode;
use entanglement_runtime::permission::{permission_arg, permission_scope};
use entanglement_runtime::policy::{Grade, GrantStore, PermissionResolver, ResolveCtx};
use entanglement_runtime::{tool_runner, SharedRegistry, Tool, ToolRegistry};
use tokio::sync::broadcast::error::RecvError;

/// Grades each tool call by the calling session's tenant — the part of the
/// #311 seam a multi-tenant embedder swaps in place of the CLI's
/// `ModeResolver`. A real embedder looks `tenant_of(session)` up in its own
/// DB instead of this static map. This is also the whole per-user permission
/// story after ADR-0181 (the runtime ships no `UserId`-keyed module): build
/// each tenant's rules into a [`Mode`] (graded deny > ask > allow, first
/// match, #936) and key durable grants by the tenant in your own store.
struct TenantResolver {
    tenants: HashMap<&'static str, Mode>,
    /// The live registry the executor dispatches against: each tool declares
    /// its own permission argument (#962), so a resolver asks it. Never a
    /// clone: the builder registers `http` at `spawn` and a lazy MCP connect
    /// registers its tools later, so a snapshot misses them and their scoped
    /// rules (`http(POST *)`) would never match.
    tools: SharedRegistry,
}

#[async_trait]
impl PermissionResolver for TenantResolver {
    async fn resolve(&self, ctx: &ResolveCtx<'_>, tool: &str, input: &str) -> Grade {
        // An unknown tenant's deny says why (#964), instead of the mode-deny
        // text a mode grade gets.
        let Some(mode) = self.tenants.get(tenant_of(ctx.session)) else {
            return Grade::deny(format!("tool `{tool}` denied: unknown tenant"));
        };
        let tools = self.tools.read().expect("tool registry lock poisoned");
        // A per-call capability override (ADR-0249) wins.
        let caps = match ctx.capabilities {
            Some(caps) => caps,
            None => capability_of(tool, &tools).unwrap_or(&[]),
        };
        let arg = permission_arg(&tools, tool, input);
        let kind = permission_scope(&tools, tool).arg;
        mode.resolve(tool, caps, arg.as_deref(), kind, None).into()
    }
}

/// No persisted "always allow" grants in this example — every call re-asks
/// per its tenant's grade. A real embedder backs this with a per-tenant table
/// in its own store (the write side of the same #311 seam).
struct NoGrants;

#[async_trait]
impl GrantStore for NoGrants {
    fn is_granted(
        &self,
        _session: &SessionId,
        _tool: &str,
        _arg: Option<&str>,
        _mode: &str,
    ) -> bool {
        false
    }

    async fn record(
        &self,
        _session: &SessionId,
        _tool: &str,
        _arg: Option<&str>,
        _scope: ApprovalScope,
        _mode: &str,
    ) {
    }

    fn forget_session(&self, _session: &SessionId) {}
}

/// The embedder's own tool — the library ships none (a coding CLI brings
/// its file and shell tools the same way).
struct Clock;

#[async_trait]
impl Tool for Clock {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "clock".into()
    }
    fn description(&self) -> &str {
        "The server's current Unix time in seconds."
    }
    fn capabilities(&self) -> &'static [entanglement_runtime::capability::Capability] {
        &[entanglement_runtime::capability::Capability::Read]
    }
    fn advertised(&self) -> bool {
        true
    }
    async fn run(&self, _input: &str) -> anyhow::Result<String> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        Ok(now.as_secs().to_string())
    }
}

/// The `{tenant}:{uuid}` convention: the tenant is whatever precedes the first
/// `:`. `SessionId`'s inner string is public, so this is the whole "filter"
/// idiom — no dedicated core API needed for it.
fn tenant_of(session: &SessionId) -> &str {
    session.0.split_once(':').map_or(&session.0[..], |(t, _)| t)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut tools = ToolRegistry::new();
    tools.register(Clock);
    let tool_specs = tools.specs();
    // One shared handle for both the resolver and the executor builder.
    let tools = tools.shared();
    let profiles = AgentCatalog::new(); // just the built-in `general` agent

    let holly = Holly::spawn(EngineConfig {
        tool_specs,
        agents: profiles.clone(),
        ..EngineConfig::default() // EchoLlm — no provider key, deterministic
    });

    let mut tenants = HashMap::new();
    let tenant = |p: &PermissionProfile| Mode::from_permission_profile(p);
    tenants.insert("acme", tenant(&PermissionProfile::new(Permission::Allow)));
    tenants.insert("globex", tenant(&PermissionProfile::new(Permission::Deny)));
    let resolver: Arc<dyn PermissionResolver> = Arc::new(TenantResolver {
        tenants,
        tools: tools.clone(),
    });
    let grants: Arc<dyn GrantStore> = Arc::new(NoGrants);

    // Session-keyed per-user MCP scopes (#684): each tenant gets its own MCP
    // server set and credentials, resolved from the same `{tenant}:{uuid}`
    // convention. A real embedder fills `servers` with that user's server map
    // (the config `mcp:` shape, per-user rows in its own DB) and sets
    // `token_store: Some(entanglement_provider::user_scoped(store, user))` —
    // its `UserTokenStore` implementation over its own storage (ADR-0184).
    // With a scope resolved, the session's `mcp__*` namespace is entirely
    // scope-owned; `scopes.prewarm(&session)` between `Spawn` and the first
    // prompt connects the scope's servers so `list_mcp` shows their tools, and
    // `scopes.evict_scope(key)` drops a user's
    // connections on logout.
    let scopes = entanglement_runtime::mcp::McpScopes::new(
        Arc::new(|session: &SessionId| {
            Some(entanglement_runtime::mcp::McpScope {
                key: tenant_of(session).to_string(),
                servers: HashMap::new(),
                token_store: None,
            })
        }),
        entanglement_core::HttpClient::new()?,
        Vec::new(),
    );

    // `ToolExecutor::builder` (#724): only the seams this embedder replaces
    // are set; every other one keeps its documented default (built-in mode
    // table for spawn bounds, allow-all ceiling, private registries).
    // Grants default to in-memory only (`skutter` passes its file-backed
    // store); this embedder routes them to its own store instead.
    let _executor = tool_runner::ToolExecutor::builder(&holly, tools)
        .agents(profiles)
        .resolver(resolver)
        .grants(grants)
        // The per-user MCP scope seam (#684) wired above.
        .mcp_scopes(scopes)
        .spawn();

    let acme = SessionId::new(format!("acme:{}", SessionId::new_uuid()));
    let globex = SessionId::new(format!("globex:{}", SessionId::new_uuid()));

    run_one_turn(&holly, &acme, "hello from acme").await?;
    run_one_turn(&holly, &globex, "hello from globex").await?;

    Ok(())
}

/// Send one prompt and relay only `session`'s own events — the ownership
/// filter every multi-tenant head applies before forwarding to that tenant's
/// transport (a WS socket, an SSE stream, …).
async fn run_one_turn(holly: &Holly, session: &SessionId, prompt: &str) -> anyhow::Result<()> {
    let mut sub = holly.subscribe();
    holly
        .send(InMsg::prompt(session.clone(), prompt.to_string()))
        .await?;
    loop {
        let ev = match sub.recv().await {
            Ok(ev) => ev,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => break,
        };
        if ev.session() != Some(session) {
            continue; // another tenant's event on the shared fan-out
        }
        if let OutEvent::TextDelta { text, .. } = &ev {
            println!("[{session}] {text}");
        }
        if matches!(ev, OutEvent::Done { .. }) {
            break;
        }
    }
    Ok(())
}
