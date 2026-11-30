//! Engine bring-up shared by every engine-backed head: definitions discovery,
//! the shared HTTP client, the engine config with its resolvers, and the
//! spawned [`Holly`]. The runtime services wired around it live in
//! [`crate::services`].

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result};
use entanglement_core::{AgentCatalog, Holly};
use entanglement_provider::{Catalog, HttpClient, ModelInfo, RetryConfig, SharedStateLocation};

use crate::engine_setup::build_config;
use crate::host::escape::EscapeRoot;
use crate::providers::build_model_resolver;
use crate::{
    agents, config, file_backup, host, logging, mcp, mode, retained_output, script_ops, skills,
    subagent, system_prompt, system_prompt_mode, tool_advertising, SharedRegistry,
};

/// Everything [`boot`] produced that the services and heads still need, past
/// the point where `engine_config` moved into [`Holly::spawn`].
pub(crate) struct Engine {
    pub(crate) holly: Holly,
    pub(crate) model_info: ModelInfo,
    pub(crate) provider_name: String,
    pub(crate) http_client: HttpClient,
    pub(crate) tools: SharedRegistry,
    /// The one MCP scope every session resolves to (#941).
    pub(crate) mcp: mcp::LocalMcp,
    /// `Always` grants in the managed `grants.yml` (#966), for the executor.
    pub(crate) grants: Arc<crate::state::FileGrantStore>,
    pub(crate) mcp_capabilities: HashMap<String, Vec<String>>,
    pub(crate) escape_root: EscapeRoot,
    pub(crate) sandbox_config: host::SandboxConfig,
    pub(crate) jobs: crate::jobs::JobRegistry,
    pub(crate) retained: retained_output::RetainedOutputRegistry,
    pub(crate) scripts: script_ops::ScriptRegistry,
    pub(crate) file_backups: file_backup::FileBackups,
    pub(crate) workdirs: crate::path_grading::SessionWorkdirs,
    pub(crate) live_skills: Arc<RwLock<Arc<entanglement_runtime::skills::SkillRegistry>>>,
    pub(crate) live_profiles: Arc<RwLock<AgentCatalog>>,
    pub(crate) live_agent_models: Arc<Mutex<config::agent_models::AgentModelStore>>,
    pub(crate) live_agent_generation: Arc<Mutex<config::agent_generation::AgentGenerationStore>>,
    pub(crate) live_aux_models: Arc<Mutex<crate::aux_llm::AuxModelStore>>,
    pub(crate) aux_registry: crate::aux_llm::AuxLlmRegistry,
    pub(crate) advertising_state: Arc<tool_advertising::AdvertisingState>,
}

/// Discover definitions, build the engine config and spawn the engine.
pub(crate) async fn boot(
    cwd: &Path,
    user_config: &config::Config,
    catalog: &Catalog,
) -> Result<Engine> {
    // Discover file-based agent definitions (#112): embedded built-ins, then the
    // user dir, then the project dir. A malformed file is a loud error. Each
    // agent body is composed with the shared preamble, project brief and env
    // block into its final system prompt (#113) as it is loaded.
    // Discover skills (#114): embedded stock skills, then user, then project. A
    // malformed SKILL.md is a loud error. The model learns them from
    // `list_skills` (ADR-0226 — the roster left the system prompt).
    let skill_registry = std::sync::Arc::new(
        skills::load_registry_in(cwd, &crate::user_dirs::skills_layer())
            .context("loading skill definitions")?,
    );
    // The runtime's own live-reloadable mirror (#329, ADR-0084): a definitions
    // watcher swaps this for a freshly-loaded registry on a debounced dir
    // change. `load_skill` (below) and the watcher both share this handle;
    // core's own copy (built into `engine_config` below) has no such seam.
    let live_skills: Arc<RwLock<Arc<entanglement_runtime::skills::SkillRegistry>>> =
        Arc::new(RwLock::new(skill_registry.clone()));
    let prompt_ctx = system_prompt::PromptContext::load_with(
        cwd,
        crate::user_dirs::session_store(cwd).scratch_dir().ok(),
    );
    // The MCP capability index (#426): config-side `capabilities:` hints on
    // `user_config.mcp`, folded into any bare `read`/`write`/`call` permission key alongside the
    // fixed built-in set — computed once here (like the ceiling permission
    // below) rather than re-derived on every reload.
    let mcp_capabilities = entanglement_runtime::mcp::capability_index(&user_config.mcp)
        .context("resolving MCP capability hints")?;
    // The skill registry also resolves per-agent `skills:` preload bodies (#117).
    let mut profiles = agents::load_registry_in(
        cwd,
        &crate::user_dirs::agents_layer(),
        &prompt_ctx,
        &skill_registry,
        &mcp_capabilities,
    )
    .context("loading agent definitions")?;
    // Per-agent model pins (#323, ADR-0081): overlay the persisted
    // `agent-models.yml` onto the freshly-loaded profiles *before* the engine
    // builds — a persisted pin wins over frontmatter. The store is then threaded
    // into the TUI so a `/model` choice under an active profile persists back.
    let agent_models = config::agent_models::AgentModelStore::load();
    agent_models.apply(&mut profiles);
    // Shared with the definitions watcher (#329): a reload re-reads the managed
    // file and re-applies it onto the freshly-loaded profiles the same way.
    let live_agent_models = Arc::new(Mutex::new(agent_models));
    logging::startup_mark("skills+agents");
    // Per-agent generation-parameter overrides (#374, ADR-0094): unlike the model
    // pin above, this doesn't overlay onto `profiles` (`GenerationParams` isn't
    // `Eq`, so it can't join `Agent`'s derive) — instead it's wrapped in a
    // `GenerationResolver` closure threaded onto `EngineConfig` below, resolved
    // by profile name at session start / `SetAgent`. Also threaded straight into
    // the TUI (#376), the only surface that writes to it (`/set`'s
    // persist-on-confirmation).
    let live_agent_generation = Arc::new(Mutex::new(
        config::agent_generation::AgentGenerationStore::load(),
    ));

    // Per-endpoint limits come from each catalog entry's `limits:` (client
    // default 50 rpm / 3 in flight), so a sub-agent spawn-storm queues
    // instead of 429-storming. Sibling `skutter` processes on one key share
    // those limits through the env-resolved state dir (ADR-0144).
    let http_client =
        HttpClient::with_shared_state(SharedStateLocation::from_env(), RetryConfig::default())?;
    // Per-write file backups (ADR-0212), kept beside the session logs in the
    // same store the persistence tap writes — a revert reads that log's turns.
    // Limits from `config.yml` `undo:` (#787); the watcher re-applies them.
    let file_backups = file_backup::FileBackups::with_backup_limits(
        crate::user_dirs::session_store(cwd),
        user_config.undo,
    );
    // `skutter`'s managed-state files behind the library's in-memory seams
    // (#966): the MCP roster takes the token/tool-name stores, the executor
    // the grants.
    let stores = crate::state::Stores::load();
    // The skill registry is shared: `list_skills` and `load_skill` (#115)
    // resolve against it at runtime.
    let (
        mut engine_config,
        model_info,
        provider_name,
        tools,
        escape_root,
        sandbox_config,
        jobs,
        retained,
        scripts,
        workdirs,
    ) = build_config(
        catalog,
        &http_client,
        profiles,
        live_skills.clone(),
        user_config,
        file_backups.clone(),
    )
    .await;
    logging::startup_mark("tools");
    // Per-agent generation-parameter overrides (#374, ADR-0094): resolved by
    // profile name at session start / `SetAgent`, same precedence tier the model
    // pin's persisted file occupies (persisted store > profile/catalog default).
    engine_config.generation_resolver = Some(
        config::agent_generation::AgentGenerationStore::resolver(live_agent_generation.clone()),
    );
    // The per-session advertising state (ADR-0226): surface snapshots, the
    // delivered-schema set, the env-date pin. One `Arc`, shared by the
    // system-prompt resolver just below, the tool-spec resolver further
    // down, and the tool executor (`services::start`).
    let advertising_state = std::sync::Arc::new(tool_advertising::AdvertisingState::new());
    // Per-session system prompt (#566): the `<env>` date pin (ADR-0202 §5)
    // in the one `SystemPromptResolver` slot — a no-op except on a date
    // rollover, keeping the cached system block byte-stable per session.
    engine_config.system_prompt_resolver =
        Some(system_prompt_mode::resolver(advertising_state.clone()));
    // The static "what modes exist" preamble (ADR-0207 §9/§12): the runtime
    // owns the mode table, so it supplies this text; core folds it once into
    // the cached system prompt. Must stay static across every session — see
    // `mode::describe::modes_preamble`'s own doc for why.
    engine_config.modes_preamble = Some(mode::describe::modes_preamble());
    // Per-purpose aux-model pins (Issue 5): a managed `aux-models.yml` sibling
    // of `agent-models.yml`, consulted by the `AuxLlmRegistry` to route a side
    // transformation (session-title generation today; compaction summary once
    // wired) to a separate provider/model, falling back to the primary when a
    // purpose is unset or its pin won't resolve. Threaded into the TUI so
    // `/aux-model` persists back to disk.
    let live_aux_models = Arc::new(Mutex::new(
        config::aux_models::AuxModelsPath::managed().load(),
    ));
    // The registry reuses the same catalog resolver the engine calls on
    // `SetModel` (capturing the warm per-endpoint pool) + the primary
    // `LlmFactory` as the no-pin fallback, so an unset purpose is byte-identical
    // to "use the main model". The catalog + the primary model's own effective
    // concurrency cap (#589) back `AuxLlmRegistry::concurrency_cap`, so a caller
    // firing an aux call alongside a live primary-turn call (the session-title
    // generator) can tell whether it would contend for the same per-model
    // permit before doing so.
    let primary_concurrency = catalog.effective_concurrency(&provider_name, &model_info.id);
    let aux_registry = crate::aux_llm::AuxLlmRegistry::new(
        live_aux_models.clone(),
        build_model_resolver(catalog.clone(), http_client.clone()),
        engine_config.llm_factory.clone(),
        catalog.clone(),
        primary_concurrency,
        (provider_name.clone(), model_info.id.clone()),
    );
    // Route session compaction (both `/compact` and the auto-summarize overflow
    // path) through the `summarize` pin when one is set — core calls this with
    // the purpose string and falls back to the session's own backend on `None`.
    engine_config.aux_llm_resolver = Some(aux_registry.clone().resolver());
    // The one advertised surface (ADR-0226) behind the per-session resolver
    // core consults every round (ADR-0076): snapshotted at a session's first
    // resolution, identical on every wire. Lives in the library
    // (`tool_advertising::surface`) so tests run the same resolver.
    engine_config.tool_spec_resolver = Some(tool_advertising::surface::tool_spec_resolver(
        tool_advertising::surface::SurfaceSources {
            tools: tools.clone(),
            advertising: advertising_state.clone(),
            agent_specs: subagent::agent_specs(),
        },
    ));
    // External MCP tool servers (#198): one scope over the user `mcp:` map
    // for every session (#941). Registered = available and nothing connects
    // here (ADR-0226): the first `mcp_tools` or `mcp(...)` on a server
    // connects it, so a down server never delays startup. The config set
    // starts from the *whole* user-configured map (including a disabled one)
    // — the wider map `save_mcp` must round-trip so a live add/remove never
    // drops an unrelated entry. Credentials live in `skutter`'s managed
    // `mcp-tokens.yml` (#966); the provider-key scrub (#164) applies to every
    // stdio server spawned.
    let mcp = mcp::LocalMcp::new(
        Arc::new(Mutex::new(user_config.mcp.clone())),
        stores.tokens.clone(),
        http_client.clone(),
        catalog.key_envs(),
    );
    // Fail fast on a malformed config (e.g. a profile registry without `build`)
    // rather than leaning on the supervisor's synthesized fallback.
    if let Err(e) = engine_config.validate() {
        eprintln!("skutter: invalid engine configuration: {e}");
        std::process::exit(2);
    }
    // The runtime keeps its own live-reloadable mirror of the profile registry
    // (#329, ADR-0084) to resolve permissions (#59) and drive the TUI picker;
    // the engine gets its own (immutable-for-the-process-lifetime) copy via
    // `engine_config`, captured here *before* it moves into `Holly::spawn`.
    let live_profiles: Arc<RwLock<AgentCatalog>> =
        Arc::new(RwLock::new(engine_config.agents.clone()));
    let holly = Holly::spawn(engine_config);
    // Detached like the other engine subscribers: it ends when the outbox closes.
    file_backups.track_roots(&holly);
    // A revert refuses while a background job or detached script could still
    // write under it (ADR-0212).
    file_backups.set_busy_probe(file_backup::detached_work_probe(
        jobs.clone(),
        scripts.clone(),
    ));
    Ok(Engine {
        holly,
        model_info,
        provider_name,
        http_client,
        tools,
        mcp,
        grants: stores.grants,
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
    })
}
