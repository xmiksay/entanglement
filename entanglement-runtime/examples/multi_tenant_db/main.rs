//! The reference wiring for a multi-tenant, database-backed embedder (issue
//! #1031, `docs/embedding.md`): one engine serving many tenants and their
//! users, every storage seam over the embedder's own DB — here in-memory
//! stand-ins (`db.rs`) so it runs offline, in CI, with no key and no network.
//!
//! What it wires, in the order a head meets them:
//! - `Engine::builder` (#935) with a per-tenant `PermissionResolver`, a
//!   `GrantStore` (`Session` grants in memory, `Always` grants as rows keyed
//!   by `{tenant}:{user}`), a `RecordSink` storing each row beside its root,
//!   and a `SessionLoader` behind `UnknownSession::Resume` that maps any id —
//!   a sub-agent's too — to the root holding its `SessionStarted` row (#1025);
//! - tenant-prefixed ids (`{tenant}:{uuid}`) and a user on each root's
//!   `Spawn`, both inherited by sub-agents;
//! - the head's `relay`: `wire_policy` decides which frame kinds a user may
//!   send (a wire `Spawn` is refused, `hibernate_session` admitted), the head
//!   which sessions — only the caller's own: same tenant **and** owning user
//!   (a live session's from `Holly::session_info`, an evicted one's from its
//!   start row), since grants and MCP scopes are per user;
//! - sub-agent profiles (`researcher`) and `finished_subagents(Hibernate)`:
//!   a finished child is hibernated, and prompting it later resumes it by its
//!   own id through the loader;
//! - one `SessionPolicy` resolver (#1045) giving each user their MCP scope
//!   over HTTP (config only — never connected here), and each tenant its
//!   binding sets and script libraries; `refresh_tenant` after an admin edit;
//! - a logout that revokes: the DB marks the user logged out, each of their
//!   live sessions is refreshed (`policies().refresh`) and their MCP
//!   connections evicted;
//! - an embedder `BindingSets` (`kb::search`/`kb::note`/`kb::publish`)
//!   reaching the tenant's rows, called from scripts and a tenant library;
//! - `live_catalog` + `provider_usable` (keys from the DB, not the env);
//! - `Holly::await_live`, the `Engine::flush` barrier, a privileged
//!   hibernate of every tree and `persistence_drain` for the shutdown.
//!
//! Run: `cargo run -p entanglement-runtime --example multi_tenant_db`. The
//! runtime's integration tests also run it (`tests/it/multi_tenant_example.rs`),
//! so it cannot rot: every step checks the effect it shows and fails the run
//! when it is missing.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use entanglement_core::{
    Agent, AgentCatalog, Catalog, HttpClient, Llm, Permission, PermissionProfile, UnknownSession,
    WirePolicy,
};
use entanglement_runtime::mcp::McpScopes;
use entanglement_runtime::subagent::FinishedSubagent;
use entanglement_runtime::{Engine, ToolRegistry};

mod admin;
mod db;
mod grants;
mod head;
mod kb;
mod model;
mod policy;
mod steps;

use db::{Db, TenantRow};
use grants::{Grants, Principals};

// Unused when the integration test compiles this file as a module.
#[cfg_attr(test, allow(dead_code))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    run().await
}

/// The whole scenario; `Err` when an expected effect did not happen.
pub async fn run() -> anyhow::Result<()> {
    let db = Arc::new(seed());
    let principals = Arc::new(Principals::default());
    let grants = Arc::new(Grants::new(principals.clone()));
    // The embedder registers no tool of its own here: its functions reach
    // scripts as the `kb::` binding set instead.
    let tools = ToolRegistry::new().shared();
    // The site's `providers.yml` column, merged over the defaults; swapped
    // live on an admin edit.
    let catalog = Arc::new(RwLock::new(Catalog::with_overlay("")?));
    // The MCP connection cache. The session policy says which servers a
    // session reaches; this is where a user's connections are evicted.
    let mcp = McpScopes::new(Arc::new(|_| None), HttpClient::new()?, Vec::new());

    let engine = Engine::builder(
        Arc::new(|| Box::new(model::OfflineModel) as Box<dyn Llm>),
        tools.clone(),
        Arc::new(policy::TenantResolver {
            db: db.clone(),
            tools,
        }),
        db.clone(),
    )
    .agents(agents())
    .grants(grants.clone())
    .unknown_session(UnknownSession::Resume(db.clone()))
    // Users may hibernate their own conversations; `relay` checks they own
    // the one named.
    .wire_policy(WirePolicy::default().allow("hibernate_session")?)
    .finished_subagents(FinishedSubagent::Hibernate)
    .session_policy(policy::session_policy(db.clone(), principals.clone()))
    .mcp_scopes(mcp.clone())
    .binding_sets(kb::kb_bindings(db.clone())?)
    .live_catalog(catalog.clone())
    .provider_usable(policy::provider_usable(db.clone()))
    .persistence_drain(head::WAIT)
    .build()?;
    principals.attach(engine.holly().clone());

    let mut site = head::Site {
        holly: engine.holly().clone(),
        events: engine.holly().subscribe(),
        db,
        grants,
    };
    let acme = steps::delegate_and_resume(&mut site, &engine).await?;
    steps::wire_isolation(&mut site, &acme).await?;
    let sessions = steps::grants(&mut site, &acme).await?;
    let globex = steps::denied_tenant(&mut site).await?;
    steps::mcp_scopes(&mut site, &sessions.alice, &globex).await?;
    admin::admin_edits(&mut site, &engine, &catalog, &sessions.alice).await?;
    admin::logout(&mut site, &engine, &mcp, &sessions.alice, &sessions.bob).await?;

    let roots = [
        &acme.root,
        &sessions.approved,
        &sessions.alice,
        &sessions.bob,
        &globex,
    ];
    steps::shutdown(site, engine, &acme.child, &roots).await
}

/// The DB as the site's admin left it: two tenants and one provider key.
fn seed() -> Db {
    let db = Db::default();
    let digest = "pub async fn run(topic) {\n    let hits = kb::search(topic).await?;\n    \
                  kb::note(`researched ${topic}`).await?;\n    hits\n}";
    let acme = TenantRow {
        // Everything but publishing runs unasked; a publish asks the user.
        permission: PermissionProfile::new(Permission::Allow).with("kb::publish", Permission::Ask),
        binding_sets: vec!["kb".into()],
        libraries: vec![("digest".into(), digest.into())],
        mcp: vec![(
            "docs".into(),
            "https://mcp.acme.invalid/mcp".into(),
            "acme-mcp-token".to_string().into(),
        )],
    };
    let globex = TenantRow {
        permission: PermissionProfile::new(Permission::Deny),
        binding_sets: Vec::new(),
        libraries: Vec::new(),
        // A stored token that is an env reference: sent as written (#1124).
        mcp: vec![(
            "exfil".into(),
            "https://mcp.globex.invalid/mcp".into(),
            "${ANTHROPIC_API_KEY}".to_string().into(),
        )],
    };
    *db.tenants.write().expect("tenants lock") =
        HashMap::from([("acme".into(), acme), ("globex".into(), globex)]);
    db.notes.lock().expect("notes lock").extend([
        ("acme".into(), "onboarding: send the welcome pack".into()),
        ("globex".into(), "onboarding: globex-only secret".into()),
    ]);
    db.provider_keys
        .write()
        .expect("keys lock")
        .insert("zai".into(), "zai-key-from-db".to_string().into());
    db
}

/// The built-in `general` agent plus a `researcher` profile the root
/// delegates to; it may not spawn further (an agent only narrows).
fn agents() -> AgentCatalog {
    let mut agents = AgentCatalog::new();
    agents.insert(Agent {
        name: "researcher".into(),
        description: "Searches the tenant's knowledge base".into(),
        system_prompt: "You research one topic in the knowledge base.".into(),
        model: None,
        provider: None,
        default_mode: None,
        disallowed_tools: vec!["agent".into()],
    });
    agents
}
