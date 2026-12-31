//! The reference wiring for a multi-tenant, database-backed embedder (issue
//! #1031, `docs/embedding.md`): one engine serving many tenants, every
//! storage seam over the embedder's own DB — here in-memory stand-ins
//! (`db.rs`) so it runs offline, in CI, with no key and no network.
//!
//! What it wires, in the order a head meets them:
//! - `Engine::builder` (#935) with a per-tenant `PermissionResolver`, a DB
//!   `GrantStore`, a `RecordSink` storing each row beside its root, and a
//!   `SessionLoader` behind `UnknownSession::Resume` that maps any id — a
//!   sub-agent's too — to the root holding its `SessionStarted` row (#1025);
//! - tenant-prefixed ids (`{tenant}:{uuid}`), inherited by sub-agents;
//! - `wire_policy`: the head creates sessions itself (a wire `Spawn` is
//!   refused) and admits `hibernate_session` from its users;
//! - sub-agent profiles (`researcher`) and `finished_subagents(Hibernate)`:
//!   a finished child is hibernated, and prompting it later resumes it by its
//!   own id through the loader;
//! - one `SessionPolicy` resolver (#1045) giving each tenant its MCP scope
//!   over HTTP (config only — never connected here), its binding sets and
//!   its script libraries; `refresh_tenant` after an admin edit;
//! - an embedder `BindingSets` (`kb::search`/`kb::note`) reaching the
//!   tenant's rows, called from a tenant library a script runs;
//! - `live_catalog` + `provider_usable` (keys from the DB, not the env);
//! - `Holly::await_live`, the `Engine::flush` barrier and
//!   `persistence_drain` for the shutdown.
//!
//! Run: `cargo run -p entanglement-runtime --example multi_tenant_db`. The
//! runtime's integration tests also run it (`tests/it/multi_tenant_example.rs`),
//! so it cannot rot; it fails loudly when an expected effect is missing.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{ensure, Context};
use entanglement_core::{
    Agent, AgentCatalog, Catalog, HttpClient, InMsg, Llm, OutEvent, Permission, SessionId,
    UnknownSession, WirePolicy,
};
use entanglement_runtime::mcp::McpScopes;
use entanglement_runtime::persistence::FlushUpTo;
use entanglement_runtime::subagent::FinishedSubagent;
use entanglement_runtime::{Engine, ToolRegistry};
use tokio::sync::broadcast::{error::RecvError, Receiver};

mod db;
mod model;
mod policy;

use db::{Db, TenantRow};

const WAIT: Duration = Duration::from_secs(10);

// Unused when the integration test compiles this file as a module.
#[cfg_attr(test, allow(dead_code))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    run().await
}

/// The whole scenario; `Err` when an expected effect did not happen.
pub async fn run() -> anyhow::Result<()> {
    let db = Arc::new(seed());
    // The embedder registers no tool of its own here: its functions reach
    // scripts as the `kb::` binding set instead.
    let tools = ToolRegistry::new().shared();
    // The site's `providers.yml` column, merged over the defaults; swapped
    // live on an admin edit below.
    let catalog = Arc::new(RwLock::new(Catalog::with_overlay("")?));
    // The MCP connection cache. The session policy says which servers a
    // session reaches; this is where a tenant's connections are evicted.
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
    .grants(db.clone())
    .unknown_session(UnknownSession::Resume(db.clone()))
    .wire_policy(WirePolicy::default().allow("hibernate_session")?)
    .finished_subagents(FinishedSubagent::Hibernate)
    .session_policy(policy::session_policy(db.clone()))
    .mcp_scopes(mcp.clone())
    .binding_sets(policy::kb_bindings(db.clone())?)
    .live_catalog(catalog.clone())
    .provider_usable(policy::provider_usable(db.clone()))
    .persistence_drain(WAIT)
    .build()?;
    let holly = engine.holly().clone();
    let mut events = holly.subscribe();

    // 1. A user of `acme` starts a conversation. The head authenticated
    //    them and creates the session itself: a `Spawn` off the wire is a
    //    trusted-only frame this policy does not admit.
    let acme = SessionId::new(format!("acme:{}", SessionId::new_uuid()));
    let start = start_root(&acme, "delegate: onboarding");
    ensure!(
        holly.send_from_wire(start.clone()).await.is_err(),
        "a wire Spawn must be refused"
    );
    holly.send(start).await?;
    holly.await_live(&acme, WAIT).await?;
    let turn = until_done(&mut events, &acme).await?;
    println!("[{acme}] {}", brief(&turn.text));
    let child = turn.child.context("the root delegated to a sub-agent")?;
    ensure!(
        child.tenant() == Some("acme"),
        "a sub-agent inherits its tenant: {child}"
    );
    ensure!(
        turn.text.contains("zai/"),
        "list_models offers the keyed provider: {}",
        turn.text
    );
    ensure!(
        !turn.text.contains("openai/"),
        "and no unkeyed one: {}",
        turn.text
    );
    ensure!(
        turn.text.contains("welcome pack"),
        "kb::search read acme's note: {}",
        turn.text
    );

    // 2. The turn's rows are in the store once the barrier returns — no
    //    polling. The child's rows went under its root.
    engine.flush(&acme, FlushUpTo::Seq(turn.seq), WAIT).await?;
    println!(
        "[{acme}] {} rows stored under the root",
        db.rows_under(&acme)
    );
    ensure!(
        child_rows_under(&db, &child, &acme),
        "the sub-agent's rows sit under its root"
    );
    let notes = db.notes.lock().expect("notes lock").clone();
    ensure!(
        notes.contains(&("acme".into(), "researched onboarding".into())),
        "kb::note wrote acme's row: {notes:?}"
    );

    // 3. The finished child was hibernated; prompting it by its own id
    //    resumes it through the loader, from its root's log.
    holly
        .send_from_wire(InMsg::prompt(child.clone(), "thanks"))
        .await?;
    holly.await_live(&child, WAIT).await?;
    let resumed = until_done(&mut events, &child).await?;
    println!("[{child}] {}", resumed.text);
    ensure!(
        resumed.text == "ack thanks",
        "the resumed child answered: {}",
        resumed.text
    );

    // 4. `globex` is denied every tool by its tenant row: its delegation is
    //    refused, and none of acme's data is reachable from it anyway.
    let globex = SessionId::new(format!("globex:{}", SessionId::new_uuid()));
    holly
        .send(start_root(&globex, "delegate: onboarding"))
        .await?;
    holly.await_live(&globex, WAIT).await?;
    let turn = until_done(&mut events, &globex).await?;
    println!("[{globex}] {}", brief(&turn.text));
    ensure!(
        turn.child.is_none() && turn.text.contains("denied"),
        "{}",
        turn.text
    );

    // 5. Admin edits: a tenant's policy changed in the DB, so mark its
    //    sessions stale (each re-resolves at its next round); a new provider
    //    key and catalog take effect on the next `list_models` / resolution.
    if let Some(row) = db.tenants.write().expect("tenants lock").get_mut("acme") {
        row.binding_sets.clear();
    }
    let stale = engine.policies().refresh_tenant("acme")?;
    println!("acme policy changed: {stale} session(s) re-resolve on their next round");
    db.provider_keys
        .write()
        .expect("keys lock")
        .insert("anthropic".into(), "sk-ant-from-db".to_string().into());
    *catalog.write().expect("catalog lock") = Catalog::with_overlay("")?;

    // 6. Logout drops the tenant's MCP connections.
    mcp.evict_scope("acme");

    // 7. Shutdown: hibernate (not end) every tree first, so a later process
    //    can resume any of its sessions by id; then let the tap drain.
    for session in [&child, &acme, &globex] {
        let hibernate = InMsg::HibernateSession {
            session: session.clone(),
        };
        holly.send_from_wire(hibernate).await?;
    }
    let drained = engine.shutdown().await;
    ensure!(
        drained,
        "the persistence tap drained within persistence_drain"
    );
    println!(
        "shut down; {} rows in the store",
        db.log.lock().expect("log lock").len()
    );
    Ok(())
}

/// The DB as the site's admin left it: two tenants and one provider key.
fn seed() -> Db {
    let db = Db::default();
    let digest = "pub async fn run(topic) {\n    let hits = kb::search(topic).await?;\n    \
                  kb::note(`researched ${topic}`).await?;\n    hits\n}";
    let acme = TenantRow {
        permission: Permission::Allow,
        binding_sets: vec!["kb".into()],
        libraries: vec![("digest".into(), digest.into())],
        mcp: vec![(
            "docs".into(),
            "https://mcp.acme.invalid/mcp".into(),
            "acme-mcp-token".to_string().into(),
        )],
    };
    let globex = TenantRow {
        permission: Permission::Deny,
        binding_sets: Vec::new(),
        libraries: Vec::new(),
        mcp: Vec::new(),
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

fn start_root(session: &SessionId, prompt: &str) -> InMsg {
    InMsg::Spawn {
        session: session.clone(),
        parent: None,
        predecessor: None,
        agent: "general".into(),
        prompt: prompt.into(),
        user: None,
        model: None,
        mode: None,
        workdir: None,
    }
}

/// One line of at most 160 characters, for the console.
fn brief(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(160) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

fn child_rows_under(db: &Db, child: &SessionId, root: &SessionId) -> bool {
    let log = db.log.lock().expect("log lock");
    let rows: Vec<_> = log.iter().filter(|row| &row.session == child).collect();
    !rows.is_empty() && rows.iter().all(|row| &row.root == root)
}

/// What one turn of `session` showed its owner.
struct Turn {
    text: String,
    seq: u64,
    /// A sub-agent it started, if any.
    child: Option<SessionId>,
}

/// Relay `session`'s own events until its `Done` — the ownership filter a
/// multi-tenant head applies before forwarding to that user's socket.
async fn until_done(events: &mut Receiver<OutEvent>, session: &SessionId) -> anyhow::Result<Turn> {
    let mut turn = Turn {
        text: String::new(),
        seq: 0,
        child: None,
    };
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let event = match tokio::time::timeout_at(deadline, events.recv()).await {
            Err(_) => anyhow::bail!("{session}: no Done within {WAIT:?}"),
            Ok(Err(RecvError::Lagged(_))) => continue,
            Ok(Err(RecvError::Closed)) => anyhow::bail!("the engine closed"),
            Ok(Ok(event)) => event,
        };
        match event {
            OutEvent::SessionStarted {
                session: started,
                parent: Some(parent),
                ..
            } if &parent == session => turn.child = Some(started),
            OutEvent::TextDelta {
                session: s, text, ..
            } if &s == session => turn.text += &text,
            OutEvent::Error {
                session: s,
                message,
                ..
            } if &s == session => {
                anyhow::bail!("{session}: {message}")
            }
            OutEvent::Done { session: s, seq } if &s == session => {
                turn.seq = seq;
                return Ok(turn);
            }
            _ => {}
        }
    }
}
