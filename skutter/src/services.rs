//! The runtime services wired around a booted engine — responders and
//! watchers — plus the handles every head needs and the ordered shutdown
//! that lets persistence drain.

use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result};
use entanglement_core::{AgentCatalog, Holly};
use entanglement_provider::{HttpClient, ModelInfo};
use entanglement_runtime::Engine;
use tokio::task::JoinHandle;

use crate::boot::Booted;
use crate::protocol::CodingBus;
use crate::{config, history, logging, mcp, plan_watch, throttle, tool_advertising, watch};

/// What the interactive heads (the TUI in particular) consume once the
/// services are running.
pub(crate) struct Head {
    pub(crate) model_info: ModelInfo,
    pub(crate) provider_name: String,
    pub(crate) live_profiles: Arc<RwLock<AgentCatalog>>,
    /// User slash commands (#733); the TUI reloads them on a `reload_rx` notice.
    pub(crate) live_commands: crate::slash_commands::LiveCommands,
    pub(crate) live_agent_models: Arc<Mutex<config::agent_models::AgentModelStore>>,
    pub(crate) live_agent_generation: Arc<Mutex<config::agent_generation::AgentGenerationStore>>,
    pub(crate) live_aux_models: Arc<Mutex<crate::aux_llm::AuxModelStore>>,
    pub(crate) reload_rx: tokio::sync::mpsc::UnboundedReceiver<watch::ReloadNotice>,
    pub(crate) http_client: HttpClient,
    pub(crate) mcp: mcp::McpHandles,
    /// The coding protocol's transport (#939): the MCP admin and history
    /// frames a head sends, and their replies.
    pub(crate) coding: CodingBus,
    pub(crate) advertising_state: Arc<tool_advertising::AdvertisingState>,
    /// The registry the tool executor reads: a watching head registers here
    /// so its sessions' cards wait for it (ADR-0247).
    pub(crate) attendance: entanglement_runtime::attendance::Attendance,
    /// The store the engine's sink writes; resume, `serve` and the TUI read
    /// it through this clone (#1106).
    pub(crate) session_store: crate::session_store::SessionStore,
}

/// The engine and the background tasks [`Services::shutdown`] tears down.
pub(crate) struct Services {
    engine: Engine,
    hooks: Option<JoinHandle<()>>,
    mcp_responder: JoinHandle<()>,
    mcp_config_writer: JoinHandle<()>,
    throttle: JoinHandle<()>,
    session_title: JoinHandle<()>,
    narrate: JoinHandle<()>,
    history: JoinHandle<()>,
    watcher: Option<JoinHandle<()>>,
    plans_watcher: Option<JoinHandle<()>>,
}

/// Start every runtime service around the booted engine, returning the
/// engine handle, the head-facing handles, and the services to shut down
/// afterwards.
pub(crate) fn start(booted: Booted, cwd: &Path) -> Result<(Holly, Head, Services)> {
    let Booted {
        engine,
        model_info,
        provider_name,
        http_client,
        tools,
        mcp,
        mcp_capabilities,
        file_backups,
        session_store,
        plan_files,
        plan_root,
        attendance,
        hooks,
        live_skills,
        live_libraries,
        live_profiles,
        live_agent_models,
        live_agent_generation,
        live_aux_models,
        aux_registry,
    } = booted;
    let holly = engine.holly().clone();
    // A live MCP add/remove refreshes the sessions' policy snapshots (#1045).
    mcp.bind_policies(engine.policies().clone());

    // `skutter`'s own frames (#939) ride their own bus, never the engine's.
    let coding = CodingBus::default();
    // Live MCP server management (#375): answers `McpList`/`McpAdd`/
    // `McpRemove`/`McpAuth` off the coding bus, since it alone changes the
    // MCP scope's config set — mirrors `history::spawn_history_responder`'s
    // answer to `ReplayFrom`.
    // The library changes only its in-memory server set (#966); this writes
    // it back to `config.yml` after each successful live add/remove.
    let mcp_config_writer = crate::state::spawn_mcp_config_writer(
        &coding,
        mcp.configs.clone(),
        config::user_config_path(),
    );
    let mcp_responder_handle = mcp::spawn_mcp_responder(&coding, mcp.clone());

    // Wire-visible LLM-endpoint throttle transitions (#517, ADR-0141): polls
    // the shared `HttpClient` (the same one injected into the TUI at
    // `tui::mod::run`) and emits `OutEvent::Throttle` so stdio/WS heads see a
    // 429 cool-down or a full rpm/tpm window too, not just the TUI's direct poll.
    let throttle_handle = throttle::spawn_throttle_responder(&holly, http_client.clone());

    // Auto session-title generator (Issue 5): on the first prompt of an
    // unnamed session, spawns a background task that asks the aux
    // `session_title` LLM for a short title and sets it via `SetSessionMeta`.
    // Purely runtime-side; best-effort (a failure is logged + dropped). Aborted
    // at shutdown alongside the other responders.
    let session_title_handle =
        crate::session_title::spawn_session_title_generator(&holly, aux_registry.clone());
    // Live action narrator (#635): on every tool call, spawns a background
    // task that asks the aux `narrate` LLM for a short "what the agent is
    // doing" phrase and sets it via `SetSessionMeta`. Same purely-runtime-side,
    // best-effort shape as the title generator above.
    let narrate_handle = crate::narrate::spawn_action_narrator(&holly, aux_registry);

    // Answer `ReplayFrom` late-subscriber history queries (#160), off the
    // coding bus, from the same store the engine's persistence tap writes.
    let history_handle = history::spawn_history_responder(&coding, session_store.clone());

    // Live definitions watcher (#329, ADR-0084): inotify on the resolved
    // agent/skill dirs + managed files, debounced, reloading straight into the
    // runtime-held mirrors `boot` built — never core's `EngineConfig`, which stays
    // pinned to what was loaded at process start (ADR-0081 precedent: live
    // registry mutation in core is a rejected design). `reload_rx` only matters
    // to the TUI (a status line); every other head lets its messages drop.
    // User slash commands (#733): head-side prompt templates, loaded here
    // rather than in `boot` because the engine never sees them — a malformed
    // native command file is as loud at startup as a malformed skill. The
    // runtime watcher fingerprints their dirs; the TUI reloads them itself
    // on each notice (`slash_commands::reload_on`).
    let live_commands: crate::slash_commands::LiveCommands = Arc::new(RwLock::new(Arc::new(
        crate::slash_commands::load_registry(cwd).context("loading slash commands")?,
    )));
    let live = watch::LiveDefinitions::new(
        live_profiles.clone(),
        live_skills.clone(),
        live_agent_models.clone(),
        mcp_capabilities.clone(),
    )
    .with_libraries(live_libraries)
    .with_file_backups(file_backups)
    .with_sessions(session_store.clone());
    let (reload_tx, reload_rx) = tokio::sync::mpsc::unbounded_channel::<watch::ReloadNotice>();
    let watcher_handle = watch::spawn_watcher(cwd.to_path_buf(), live, Some(reload_tx));

    // Dedicated plans-folder watch (#627, ADR-0145 "Consequences"): notifies a
    // plan session's transcript the moment its bound file changes out of band
    // (an editor save, not this session's own tool calls) instead of only at
    // the next `propose_plan(path=...)` call. Deliberately its own watcher,
    // not folded into the definitions watcher above — that one reloads
    // agent/skill/config *definitions*, an unrelated reload action; this
    // shares only the `spawn_debounced_watcher` primitive. `plan_files` is the
    // exact instance the engine's tool executor reads/writes, so the two stay in
    // sync (a self-heal here is the same fact the staleness guard would
    // otherwise re-discover on the next `propose_plan` call).
    let plans_watcher_handle =
        plan_watch::spawn_plans_watcher(&holly, plan_root, plan_files.clone());
    logging::startup_mark("engine+responders ready");
    let head = Head {
        model_info,
        provider_name,
        live_profiles,
        live_commands,
        live_agent_models,
        live_agent_generation,
        live_aux_models,
        reload_rx,
        http_client,
        mcp: mcp::McpHandles {
            registry: tools,
            mcp,
        },
        coding,
        advertising_state: engine.advertising().clone(),
        attendance,
        session_store,
    };
    let services = Services {
        engine,
        hooks,
        mcp_responder: mcp_responder_handle,
        mcp_config_writer,
        throttle: throttle_handle,
        session_title: session_title_handle,
        narrate: narrate_handle,
        history: history_handle,
        watcher: watcher_handle,
        plans_watcher: plans_watcher_handle,
    };
    Ok((holly, head, services))
}

impl Services {
    /// Shut the engine down and let the persistence tap flush before exit: a
    /// one-shot `run` ends the instant the turn does, and the tap still holds
    /// broadcast-buffered events it hasn't written. `Engine::shutdown` closes
    /// the outbox however many `Holly` clones survive (#700) and bounds the
    /// drain (#545). The runtime services are aborted first so their own work
    /// (a `JoinSet` local to each future, the tool executor's
    /// `CancelAllOnDrop` guard, #545) stops too.
    pub(crate) async fn shutdown(self) {
        if let Some(h) = self.hooks {
            h.abort();
        }
        self.mcp_responder.abort();
        self.mcp_config_writer.abort();
        self.throttle.abort();
        self.session_title.abort();
        self.narrate.abort();
        self.history.abort();
        if let Some(h) = self.watcher {
            h.abort();
        }
        if let Some(h) = self.plans_watcher {
            h.abort();
        }
        self.engine.shutdown().await;
    }
}
