//! The runtime services wired around a booted engine — tool executor,
//! responders, persistence, watchers — plus the handles every head needs and
//! the ordered shutdown that lets persistence drain.

use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result};
use entanglement_core::{AgentCatalog, Holly};
use entanglement_provider::{Catalog, HttpClient, ModelInfo};
use tokio::task::JoinHandle;

use crate::boot::Engine;
use crate::hooks::{HookResolver, Hooks};
use crate::policy::{ModeResolver, PermissionResolver};
use crate::protocol::CodingBus;
use crate::tool_runner::DiscoverySurface;
use crate::{
    capability, config, history, logging, mcp, mode, persistence, plan_files, plan_watch, throttle,
    tool_advertising, tool_runner, watch, SharedRegistry,
};

#[cfg(test)]
mod tests;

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
}

/// Spawn `executor`, then check `config.yml`'s scoped rules (#962) against
/// the registry it completed — the builder registers the script-only `http`
/// tool at spawn, so a check any earlier calls every `http(...)` rule dead.
/// Returns the executor and how many rules warned.
fn spawn_then_check_scopes(
    executor: tool_runner::ToolExecutorBuilder,
    tools: &SharedRegistry,
    user_config: &config::Config,
) -> (JoinHandle<()>, usize) {
    let handle = executor.spawn();
    let registry = tools.read().expect("tool registry lock poisoned");
    (handle, user_config.warn_unscopable_rules(&registry))
}

/// The background tasks [`Services::shutdown`] tears down.
pub(crate) struct Services {
    tool_executor: JoinHandle<()>,
    hooks: Option<JoinHandle<()>>,
    mcp_responder: JoinHandle<()>,
    mcp_config_writer: JoinHandle<()>,
    throttle: JoinHandle<()>,
    session_title: JoinHandle<()>,
    narrate: JoinHandle<()>,
    history: JoinHandle<()>,
    watcher: Option<JoinHandle<()>>,
    plans_watcher: Option<JoinHandle<()>>,
    persistence: JoinHandle<()>,
}

/// Start every runtime service around `engine`, returning the engine handle,
/// the head-facing handles, and the services to shut down afterwards.
pub(crate) fn start(
    engine: Engine,
    cwd: &Path,
    user_config: &config::Config,
    hooks: Hooks,
    catalog: &Catalog,
) -> Result<(Holly, Head, Services)> {
    let Engine {
        holly,
        model_info,
        provider_name,
        http_client,
        tools,
        mcp_active,
        mcp_available,
        mcp_configs,
        grants,
        mcp_capabilities,
        escape_root,
        sandbox_config,
        jobs,
        retained,
        scripts,
        file_backups,
        workdirs,
        live_skills,
        live_profiles,
        live_agent_models,
        live_agent_generation,
        live_aux_models,
        aux_registry,
        advertising_state,
    } = engine;
    // The TUI heads need their own handle too (`/tools`' status column,
    // ADR-0199 part 3) — cloned here since the executor construction below
    // moves `advertising_state` itself into its `DiscoverySurface`.
    let advertising_state_for_tui = advertising_state.clone();

    // Runtime owns tool execution (#58) and permission dispatch + approval (#59):
    // answer the engine's ToolExec round-trip, gating each call on
    // `live_profiles`. The user config's `permissions` section is the global
    // ceiling clamped over every resolved grade (#172).
    // Per-session permission mode (ADR-0207 stage 4), folded from
    // `OutEvent::ModeChanged` the same way `active` folds `AgentChanged` —
    // `ModeResolver` grades every call from this map, not from `active`.
    // `perm_modes` is the *same* map `sandbox_config` was built from in
    // `build_config` (ADR-0207 §6, stage 5b) — sandboxing must see exactly
    // the mode *names* dispatch sees, not a second copy that can drift.
    //
    // `mode_table` is deliberately **not** `sandbox_config.table` here
    // (ADR-0207 stage 6c): that early table has to exist before the tool
    // registry does (`register_default_tools` bakes its sandbox resolver in
    // at construction), so it's built-in-only and carries no `config.yml`
    // `modes:` tuning — harmless for sandboxing, since `ModeTuning` has no
    // `sandbox`/limits fields to tune (only rule grades). Permission
    // *grading* does need the tuned rules, and tuning's own guard (ADR-0207
    // §5) needs a real capability resolver to validate against — both only
    // available now that `tools` is fully populated.
    let perm_modes = sandbox_config.modes.clone();
    let mode_table = Arc::new({
        let registry = tools.read().expect("tool registry lock poisoned");
        mode::build_table(&user_config.modes, &|name| {
            capability::capability_of(name, &registry)
        })
        .context("building the permission mode table from config.yml `modes:`")?
    });
    // Per-session plan-file staleness tracking (#513): constructed here, not
    // inside the executor, so the dedicated plans-folder watch (#627, below)
    // can share this exact instance — its out-of-band notice and the
    // executor's staleness guard must agree on what the agent last knew.
    let plan_files = Arc::new(plan_files::PlanFileRegistry::new());
    // Cloned before the root moves into the executor below — reused for the
    // plans watcher's own root (#627).
    let plan_root = escape_root.root.clone();
    // The `hooks:` section (#199) is skutter's own: the library runs no hooks
    // (#964). `pre_tool_use` wraps the resolver — `ModeResolver` over exactly
    // these `perm_modes`/`mode_table`/`tools`/ceiling, with root-relative arg
    // normalization off the project root (#485, ADR-0125) — and every other
    // point is a watcher on the event stream, subscribed here before any
    // prompt. Outermost, the escape-root check (#968) asks before a call
    // reaches outside the root.
    let hooks = Arc::new(hooks);
    let mode_resolver: Arc<dyn PermissionResolver> = Arc::new(ModeResolver::new(
        perm_modes.clone(),
        mode_table.clone(),
        tools.clone(),
        user_config.permissions.clone(),
        Some(escape_root.root.clone()),
    ));
    let resolver: Arc<dyn PermissionResolver> = match hooks.pre_tool_use.is_empty() {
        true => mode_resolver,
        false => Arc::new(HookResolver::new(mode_resolver, hooks.clone())),
    };
    let resolver: Arc<dyn PermissionResolver> = Arc::new(crate::host::EscapeResolver::new(
        resolver,
        escape_root.root.clone(),
        escape_root.store.clone(),
        tools.clone(),
    ));
    // `post_tool_use` runs inside `skutter`'s own tools, before their result
    // returns (#968); the watcher fires it for every other tool.
    crate::hooks::wrap_host_tools(
        &mut tools.write().expect("tool registry lock poisoned"),
        &hooks,
    );
    let hooks_handle = crate::hooks::spawn(&holly, hooks);
    // The credentialed-`http()` gate (ADR-0227): `http_auth:` is user-layer
    // only (the config loader drops a project layer's); the builder registers
    // the script-only `http` tool over this same gate, after the advertised
    // specs were taken, so it is never model-facing.
    let http_gate = Arc::new(
        entanglement_runtime::http_gate::HttpGate::new(user_config.http_auth.clone())
            .with_untrusted_rules(user_config.untrusted_http_rules.clone()),
    );
    // Who watches which session (ADR-0247): the TUI and `serve` heads
    // register here, the executor reads it at the gate.
    let attendance = entanglement_runtime::attendance::Attendance::new();
    let tool_executor = tool_runner::ToolExecutor::builder(&holly, tools.clone())
        .attendance(attendance.clone())
        .http_gate(http_gate)
        .rhai_trusted(user_config.rhai_trusted.clone())
        .skill_dirs(crate::skills::skill_dirs(
            cwd,
            &crate::user_dirs::skills_layer(),
        ))
        .jobs(jobs)
        .retained(retained)
        .scripts(scripts)
        .workdirs(workdirs)
        .live_agents(live_profiles.clone())
        .live_skills(live_skills.clone())
        .base(user_config.permissions.clone())
        .perm_modes(perm_modes)
        // `Always` grants in the managed `grants.yml` (boot's `Stores`, #966),
        // re-read when the file changed, so another instance's counts at once.
        .grants(grants)
        .resolver(resolver)
        // Path arguments grade root-relative (ADR-0125); plans live here.
        .root(escape_root.root)
        // `mode_table` carries the `config.yml` `modes:` tuning; sandboxing
        // reads `perm_modes` directly, independent of this executor.
        .mode_table(mode_table)
        .plan_files(plan_files.clone())
        // `list_models` and `agent`'s `model` validation read the catalog.
        .catalog(Arc::new(catalog.clone()))
        // The discovery tools' shared state (ADR-0226): the same
        // `advertising_state` the tool-spec/system-prompt resolvers `boot`
        // wired, plus the MCP roster `list_mcp`/`mcp_tools` read.
        .discovery(DiscoverySurface {
            advertising: advertising_state,
            mcp_avail: mcp_available.clone(),
            mcp_active: mcp_active.clone(),
            validation: std::sync::Arc::new(crate::arg_validate::LoopBreaker::new()),
            // The shared endpoint-pool client every lazy MCP connect rides.
            http: Some(http_client.clone()),
        });
    let (tool_executor, _) = spawn_then_check_scopes(tool_executor, &tools, user_config);

    // `skutter`'s own frames (#939) ride their own bus, never the engine's.
    let coding = CodingBus::default();
    // Live MCP server management (#375): answers `McpList`/`McpAdd`/
    // `McpRemove`/`McpAuth` off the coding bus, since it alone holds `tools` +
    // `mcp_active` + `mcp_configs` — mirrors
    // `history::spawn_history_responder`'s answer to `ReplayFrom`.
    // The library changes only its in-memory server set (#966); this writes
    // it back to `config.yml` after each successful live add/remove.
    let mcp_config_writer = crate::state::spawn_mcp_config_writer(
        &coding,
        mcp_configs.clone(),
        config::user_config_path(),
    );
    let mcp_responder_handle = mcp::spawn_mcp_responder(
        &coding,
        tools.clone(),
        mcp_active.clone(),
        mcp_configs,
        mcp_available.clone(),
        catalog.key_envs(),
        http_client.clone(),
    );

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

    // Spawn the persistence subscriber to log all inbound + outbound frames.
    // One store for both: the log the tap writes is the one `ReplayFrom` reads.
    let sessions = crate::user_dirs::session_store(cwd);
    let persistence_handle = persistence::spawn_persistence_subscriber(&holly, sessions.clone());
    // Answer `ReplayFrom` late-subscriber history queries from that same log
    // (#160), off the coding bus. The handle is kept so it is aborted at
    // shutdown with the other responders.
    let history_handle = history::spawn_history_responder(&coding, sessions);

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
    .with_file_backups(file_backups);
    let (reload_tx, reload_rx) = tokio::sync::mpsc::unbounded_channel::<watch::ReloadNotice>();
    let watcher_handle = watch::spawn_watcher(cwd.to_path_buf(), live, Some(reload_tx));

    // Dedicated plans-folder watch (#627, ADR-0145 "Consequences"): notifies a
    // plan session's transcript the moment its bound file changes out of band
    // (an editor save, not this session's own tool calls) instead of only at
    // the next `propose_plan(path=...)` call. Deliberately its own watcher,
    // not folded into the definitions watcher above — that one reloads
    // agent/skill/config *definitions*, an unrelated reload action; this
    // shares only the `spawn_debounced_watcher` primitive. `plan_files` is the
    // exact instance the tool executor above reads/writes, so the two stay in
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
            avail: mcp_available,
            registry: tools,
            active: mcp_active,
        },
        coding,
        advertising_state: advertising_state_for_tui,
        attendance,
    };
    let services = Services {
        tool_executor,
        hooks: hooks_handle,
        mcp_responder: mcp_responder_handle,
        mcp_config_writer,
        throttle: throttle_handle,
        session_title: session_title_handle,
        narrate: narrate_handle,
        history: history_handle,
        watcher: watcher_handle,
        plans_watcher: plans_watcher_handle,
        persistence: persistence_handle,
    };
    Ok((holly, head, services))
}

impl Services {
    /// Shut the engine down and let the persistence task flush before exit: a
    /// one-shot `run` ends the instant the turn does, and the detached
    /// subscriber still holds broadcast-buffered events it hasn't written.
    /// `Holly::shutdown` closes the outbox however many clones survive (#700) —
    /// a `serve` connection or a detached task can no longer hold the drain
    /// open. The runtime services are still aborted so their own work (a
    /// `JoinSet` local to each future, the tool executor's `CancelAllOnDrop`
    /// guard, #545) stops too.
    pub(crate) async fn shutdown(self, holly: &Holly) {
        self.tool_executor.abort();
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
        holly.shutdown().await;
        // Backstop (#545): the drain above should now complete promptly, but a
        // future oversight in a detached task (or a sink write that never
        // returns) must not hang the process forever — a bounded wait beats an
        // unkillable `skutter run` again.
        if tokio::time::timeout(std::time::Duration::from_secs(5), self.persistence)
            .await
            .is_err()
        {
            tracing::warn!(
                "persistence subscriber did not shut down within 5s; exiting without a full drain"
            );
        }
    }
}
