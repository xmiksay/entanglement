//! Engine bring-up shared by every engine-backed head: definitions discovery,
//! the shared HTTP client, the tool registry, the permission resolver, and
//! the [`Engine`] built from them with `Engine::builder` (#935). The runtime
//! services wired around it live in [`crate::services`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result};
use entanglement_core::{AgentCatalog, ConfigError};
use entanglement_provider::{Catalog, HttpClient, ModelInfo, RetryConfig, SharedStateLocation};
use entanglement_runtime::{Engine, EngineBuilder};
use tokio::task::JoinHandle;

use crate::engine_setup::{build_setup, Setup};
use crate::hooks::{HookResolver, Hooks};
use crate::policy::{ModeResolver, PermissionResolver};
use crate::providers::build_model_resolver;
use crate::{
    agents, capability, config, file_backup, logging, mcp, mode, plan_files, skills, SharedRegistry,
};

#[cfg(test)]
mod tests;

/// Everything [`boot`] produced that the services and heads still need.
pub(crate) struct Booted {
    pub(crate) engine: Engine,
    pub(crate) model_info: ModelInfo,
    pub(crate) provider_name: String,
    pub(crate) http_client: HttpClient,
    pub(crate) tools: SharedRegistry,
    /// The one MCP scope every session resolves to (#941).
    pub(crate) mcp: mcp::LocalMcp,
    pub(crate) mcp_capabilities: HashMap<String, Vec<String>>,
    pub(crate) file_backups: file_backup::FileBackups,
    /// The one session store the sink, backups and heads share (#1106).
    pub(crate) session_store: crate::session_store::SessionStore,
    /// Shared with the executor and the plans-folder watch (#627).
    pub(crate) plan_files: Arc<plan_files::PlanFileRegistry>,
    pub(crate) plan_root: PathBuf,
    /// The registry the tool executor reads: a watching head registers here
    /// so its sessions' cards wait for it (ADR-0247).
    pub(crate) attendance: entanglement_runtime::attendance::Attendance,
    pub(crate) hooks: Option<JoinHandle<()>>,
    pub(crate) live_skills: Arc<RwLock<Arc<entanglement_runtime::skills::SkillRegistry>>>,
    /// The skills' `lib.rn` files as the engine's script-library prelude
    /// (ADR-0271), swapped with the skills on a reload.
    pub(crate) live_libraries: entanglement_runtime::script_library::ScriptLibraries,
    pub(crate) live_profiles: Arc<RwLock<AgentCatalog>>,
    pub(crate) live_agent_models: Arc<Mutex<config::agent_models::AgentModelStore>>,
    pub(crate) live_agent_generation: Arc<Mutex<config::agent_generation::AgentGenerationStore>>,
    pub(crate) live_aux_models: Arc<Mutex<crate::aux_llm::AuxModelStore>>,
    pub(crate) aux_registry: crate::aux_llm::AuxLlmRegistry,
}

/// Discover definitions, assemble the tools and the resolver, and build the
/// engine.
pub(crate) async fn boot(
    cwd: &Path,
    sessions: crate::session_store::SessionStore,
    user_config: &config::Config,
    catalog: &Catalog,
    hooks: Hooks,
) -> Result<Booted> {
    // Skills (#114) then agents (#112): embedded, then user, then project; a
    // malformed file is a loud error. Each agent body is composed with the
    // shared preamble, project brief and env block (#113) as it loads, and
    // its `skills:` preload bodies (#117) resolve against the skill registry.
    let skill_registry = Arc::new(
        skills::load_registry(cwd, &crate::user_dirs::skills_layer())
            .context("loading skill definitions")?,
    );
    // The live mirror a definitions watcher swaps (#329, ADR-0084).
    let live_skills = Arc::new(RwLock::new(skill_registry.clone()));
    let live_libraries = entanglement_runtime::script_library::ScriptLibraries::new(
        skills::libraries(&skill_registry),
    )
    .context("loading skill script libraries")?;
    let prompt_ctx =
        crate::system_prompt::PromptContext::load_with(cwd, sessions.scratch_dir().ok());
    // The MCP capability index (#426): config-side `capabilities:` hints,
    // computed once here rather than on every reload.
    let mcp_capabilities = entanglement_runtime::mcp::capability_index(&user_config.mcp)
        .context("resolving MCP capability hints")?;
    let mut profiles = agents::load_registry(
        cwd,
        &crate::user_dirs::agents_layer(),
        &prompt_ctx,
        &skill_registry,
        &mcp_capabilities,
    )
    .context("loading agent definitions")?;
    // Per-agent model pins (#323, ADR-0081): a persisted pin wins over
    // frontmatter; the watcher re-applies it on reload.
    let agent_models = config::agent_models::AgentModelStore::load();
    agent_models.apply(&mut profiles);
    let live_agent_models = Arc::new(Mutex::new(agent_models));
    logging::startup_mark("skills+agents");
    // Per-agent generation overrides (#374, ADR-0094), resolved by name at
    // session start; the TUI's `/set` writes them (#376).
    let live_agent_generation = Arc::new(Mutex::new(
        config::agent_generation::AgentGenerationStore::load(),
    ));

    // Per-endpoint limits come from each catalog entry's `limits:`; sibling
    // `skutter` processes on one key share them (ADR-0144).
    let http_client =
        HttpClient::with_shared_state(SharedStateLocation::from_env(), RetryConfig::default())?;
    // Per-write file backups (ADR-0212) beside the session logs; limits from
    // `config.yml` `undo:` (#787).
    let file_backups =
        file_backup::FileBackups::with_backup_limits(sessions.clone(), user_config.undo);
    // `skutter`'s managed-state files behind the library's seams (#966).
    let stores = crate::state::Stores::load();
    let setup = build_setup(
        catalog,
        &http_client,
        live_skills.clone(),
        user_config,
        file_backups.clone(),
    )
    .await;
    logging::startup_mark("tools");
    // Per-purpose aux-model pins (Issue 5): a side transformation routes to
    // its pinned provider/model, falling back to the primary. The primary's
    // own concurrency cap (#589) lets a caller tell whether an aux call
    // would contend with a live turn.
    let live_aux_models = Arc::new(Mutex::new(
        config::aux_models::AuxModelsPath::managed().load(),
    ));
    let provider = &setup.provider;
    let aux_registry = crate::aux_llm::AuxLlmRegistry::new(
        live_aux_models.clone(),
        build_model_resolver(catalog.clone(), http_client.clone()),
        provider.llm_factory.clone(),
        catalog.clone(),
        catalog.effective_concurrency(&provider.name, &provider.info.id),
        (provider.name.clone(), provider.info.id.clone()),
    );
    // One MCP scope over the user `mcp:` map for every session (#941);
    // nothing connects here (ADR-0226). The config set keeps the whole map so
    // a live add/remove round-trips unrelated entries.
    let mcp = mcp::LocalMcp::new(
        Arc::new(Mutex::new(user_config.mcp.clone())),
        stores.tokens.clone(),
        http_client.clone(),
        catalog.key_envs(),
    );
    let live_profiles = Arc::new(RwLock::new(profiles));
    let hooks = Arc::new(hooks);
    let wired = wire_engine(WireInputs {
        setup,
        cwd,
        user_config,
        catalog,
        http_client: &http_client,
        hooks: &hooks,
        grants: stores.grants,
        mcp: &mcp,
        file_backups: &file_backups,
        live_skills: &live_skills,
        live_libraries: &live_libraries,
        live_profiles: &live_profiles,
        live_agent_generation: &live_agent_generation,
        aux_registry: &aux_registry,
    })?;
    let hooks = crate::hooks::spawn(wired.engine.holly(), hooks);
    Ok(Booted {
        engine: wired.engine,
        model_info: wired.model_info,
        provider_name: wired.provider_name,
        http_client,
        tools: wired.tools,
        mcp,
        mcp_capabilities,
        file_backups,
        session_store: sessions,
        plan_files: wired.plan_files,
        plan_root: wired.plan_root,
        attendance: wired.attendance,
        hooks,
        live_skills,
        live_libraries,
        live_profiles,
        live_agent_models,
        live_agent_generation,
        live_aux_models,
        aux_registry,
    })
}

/// What [`wire_engine`] reads.
struct WireInputs<'a> {
    setup: Setup,
    cwd: &'a Path,
    user_config: &'a config::Config,
    catalog: &'a Catalog,
    http_client: &'a HttpClient,
    hooks: &'a Arc<Hooks>,
    grants: Arc<crate::state::FileGrantStore>,
    mcp: &'a mcp::LocalMcp,
    file_backups: &'a file_backup::FileBackups,
    live_skills: &'a Arc<RwLock<Arc<entanglement_runtime::skills::SkillRegistry>>>,
    live_libraries: &'a entanglement_runtime::script_library::ScriptLibraries,
    live_profiles: &'a Arc<RwLock<AgentCatalog>>,
    live_agent_generation: &'a Arc<Mutex<config::agent_generation::AgentGenerationStore>>,
    aux_registry: &'a crate::aux_llm::AuxLlmRegistry,
}

/// What [`wire_engine`] built.
struct Wired {
    engine: Engine,
    model_info: ModelInfo,
    provider_name: String,
    tools: SharedRegistry,
    plan_files: Arc<plan_files::PlanFileRegistry>,
    plan_root: PathBuf,
    attendance: entanglement_runtime::attendance::Attendance,
}

/// Build the permission resolver over the finished registry and the engine
/// around it.
fn wire_engine(inputs: WireInputs<'_>) -> Result<Wired> {
    let WireInputs {
        setup,
        cwd,
        user_config,
        catalog,
        http_client,
        hooks,
        grants,
        mcp,
        file_backups,
        live_skills,
        live_libraries,
        live_profiles,
        live_agent_generation,
        aux_registry,
    } = inputs;
    let Setup {
        provider,
        tools,
        escape_root,
        jobs,
        retained,
        scripts,
        workdirs,
        workdir_resolver,
    } = setup;
    // Per-session permission mode (ADR-0207), folded from
    // `OutEvent::ModeChanged` by the executor. The grading table carries the
    // `config.yml` `modes:` tuning, which needs the finished registry to
    // validate against.
    let perm_modes = Arc::new(Mutex::new(HashMap::new()));
    let mode_table = Arc::new({
        let registry = tools.read().expect("tool registry lock poisoned");
        mode::build_table(&user_config.modes, &|name| {
            capability::capability_of(name, &registry)
        })
        .context("building the permission mode table from config.yml `modes:`")?
    });
    // The executor and the plans-folder watch (#627) must agree on what the
    // agent last knew of a plan file.
    let plan_files = Arc::new(plan_files::PlanFileRegistry::new());
    // `ModeResolver` with root-relative arg normalization (#485, ADR-0125),
    // wrapped by the `pre_tool_use` hooks (#199, the library runs none, #964)
    // and, outermost, the escape-root check (#968).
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
    // `post_tool_use` runs inside `skutter`'s own tools (#968); the hook
    // watcher fires it for every other tool.
    crate::hooks::wrap_host_tools(
        &mut tools.write().expect("tool registry lock poisoned"),
        hooks,
    );
    // The credentialed-`http` gate (ADR-0227): `http_auth:` is user-layer
    // only; the executor registers the script-only `http` tool over it.
    let http_gate = Arc::new(http_gate(user_config));
    let attendance = entanglement_runtime::attendance::Attendance::new();
    let sink = crate::persistence::FileSink::new(file_backups.store().clone());
    let mut builder = Engine::builder(
        provider.llm_factory,
        tools.clone(),
        resolver,
        Arc::new(sink),
    )
    .live_agents(live_profiles.clone())
    .default_model(provider.default_model)
    // What an unpinned session's policy context names as its provider (#1045).
    .default_provider(Some(provider.name.clone()))
    .generation(provider.generation)
    .pricing(provider.pricing)
    // The real window (#178), not a fixed ceiling; `None` keeps core's.
    .context_window(provider.info.context_window.map(|w| w as usize))
    // Live model/provider switch (#218) over the warm endpoint pools (#217).
    .model_resolver(build_model_resolver(catalog.clone(), http_client.clone()))
    .generation_resolver(config::agent_generation::AgentGenerationStore::resolver(
        live_agent_generation.clone(),
    ))
    // Compaction runs on the `summarize` pin when one is set.
    .aux_llm_resolver(aux_registry.clone().resolver())
    // Idle-TTL auto-hibernation (#401, ADR-0090); unset keeps it off.
    .idle_ttl(user_config.idle_ttl)
    .workdir_resolver(workdir_resolver)
    .file_reverter(file_backups.reverter())
    .attendance(attendance.clone())
    .http_gate(http_gate)
    .script_trusted(user_config.script_trusted.clone())
    .skill_dirs(skills::skill_dirs(cwd, &crate::user_dirs::skills_layer()))
    .jobs(jobs.clone())
    .retained(retained)
    .scripts(scripts.clone())
    .workdirs(workdirs)
    .live_skills(live_skills.clone())
    .script_libraries(live_libraries.clone())
    .base(user_config.permissions.clone())
    .perm_modes(perm_modes)
    // `Always` grants in the managed `grants.yml` (#966).
    .grants(grants)
    .root(escape_root.root.clone())
    .mode_table(mode_table)
    .plan_files(plan_files.clone())
    .catalog(Arc::new(catalog.clone()))
    .mcp_scopes(mcp.scopes.clone());
    // A persisted fingerprint key: `PolicyChanged` fingerprints stay
    // comparable across restarts, so a resume reports only real changes.
    let key_file = config::state_dir::state_file(config::state_dir::POLICY_KEY_FILE);
    if let Some(key) = crate::state::policy_key::load_or_create(key_file.as_deref()) {
        builder = builder.policy_fingerprint_key(key);
    }
    // `config.yml` turn cap (#177) and auto-summarize (ADR-0103); unset
    // keeps the engine default.
    if let Some(max) = user_config.max_turns {
        builder = builder.max_turns(max);
    }
    if let Some(auto) = user_config.auto_compact {
        builder = builder.auto_compact(auto);
    }
    let engine = match build_then_check_scopes(builder, &tools, user_config) {
        Ok((engine, _)) => engine,
        Err(e) => {
            eprintln!("skutter: invalid engine configuration: {e}");
            std::process::exit(2);
        }
    };
    file_backups.track_roots(engine.holly());
    // A revert refuses while a background job or detached script could still
    // write under it (ADR-0212).
    file_backups.set_busy_probe(file_backup::detached_work_probe(jobs, scripts));
    Ok(Wired {
        engine,
        model_info: provider.info,
        provider_name: provider.name,
        tools,
        plan_files,
        plan_root: escape_root.root,
        attendance,
    })
}

/// Build `builder`, then check `config.yml`'s scoped rules (#962) against
/// the registry the build completed — it registers the script-only `http`
/// tool, so a check any earlier calls every `http(...)` rule dead. Returns
/// the engine and how many rules warned.
fn build_then_check_scopes(
    builder: EngineBuilder,
    tools: &SharedRegistry,
    user_config: &config::Config,
) -> Result<(Engine, usize), ConfigError> {
    let engine = builder.build()?;
    let registry = tools.read().expect("tool registry lock poisoned");
    let warned = user_config.warn_unscopable_rules(&registry);
    Ok((engine, warned))
}

/// The credentialed-`http` gate over `config.yml`'s `http_auth:`. Its
/// `${VAR}`s resolve from this process's env, where the managed `.env`
/// lands at startup — the library takes the lookup from us (#976).
fn http_gate(user_config: &config::Config) -> entanglement_runtime::http_gate::HttpGate {
    entanglement_runtime::http_gate::HttpGate::new(user_config.http_auth.clone(), |var| {
        std::env::var(var).ok()
    })
    .with_untrusted_rules(user_config.untrusted_http_rules.clone())
}
