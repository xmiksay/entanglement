//! Startup assembly of the provider and the tool registry: provider
//! selection, host/exec tool registration and skill tools — the inputs
//! `boot` hands `Engine::builder`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use entanglement_core::WorkdirResolver;
use entanglement_provider::{Catalog, HttpClient};

use crate::host::escape::EscapeRoot;
use crate::mode::ModeTable;
use crate::providers::{select_provider, Selected};

pub(crate) mod default_tools;
use crate::{file_backup, host, jobs, path_grading, retained_output, script_ops, SharedRegistry};
use default_tools::{register_default_tools, register_session_tools, DefaultTools};

/// What [`build_setup`] assembled for the engine builder.
pub(crate) struct Setup {
    pub(crate) provider: Selected,
    pub(crate) tools: SharedRegistry,
    pub(crate) escape_root: EscapeRoot,
    pub(crate) sandbox_config: host::SandboxConfig,
    pub(crate) jobs: jobs::JobRegistry,
    pub(crate) retained: retained_output::RetainedOutputRegistry,
    pub(crate) scripts: script_ops::ScriptRegistry,
    pub(crate) workdirs: path_grading::SessionWorkdirs,
    pub(crate) workdir_resolver: WorkdirResolver,
}

/// Pick a provider and register the tools.
///
/// Selection order:
/// 1. `ENTANGLEMENT_PROVIDER` env, one of `zai | openai | ollama | anthropic | echo`
///    (explicit; errors loudly if the matching key is missing).
/// 2. Auto-detect by key presence, z.ai first (the project's primary), then
///    OpenAI, then Anthropic.
/// 3. Nothing configured: the TUI onboards first (or the user picks echo);
///    every other head prints a hint and exits 2 — no silent `EchoLlm`
///    fallback (#732, ADR-0222).
///
/// Set `ENTANGLEMENT_PROVIDER=ollama` to use a local keyless Ollama (it has no key to
/// auto-detect on). Set `ENTANGLEMENT_PROVIDER=echo` to use the EchoLlm stub,
/// which returns a summary of the messages it received (useful for debugging
/// history propagation without a real provider). Every catalog entry is built
/// by [`entanglement_provider::resolve_model`].
///
/// The root-contained host quintet (`read`/`glob`/`grep`/`edit`/`write`),
/// `load_skill`, and `bash` are always registered, rooted at the current
/// working directory (`glob`/`grep` registered but only reachable as rhai
/// bindings, ADR-0226), so the permission modes gate something real out of
/// the box (ADR-0195 retired the old `ENTANGLEMENT_ENABLE_BASH` opt-in —
/// registration is not where `bash`'s security story lives; the permission
/// profiles and the config ceiling are). `bash` runs unsandboxed with the
/// engine's full privileges by default (ADR-0009); per-mode permission
/// (`Allow`/`Ask`/`Deny`) is the dispatch gate, same as any other tool. It may
/// instead run confined under bubblewrap — set `ENTANGLEMENT_SANDBOX=bwrap`
/// (`ENTANGLEMENT_SANDBOX_NETWORK=1` to keep network access) — fail-closed: a
/// sandboxed spawn that can't enter the sandbox errors rather than falling
/// back to unsandboxed (#399, ADR-0104).
///
/// Core executes no tools (#58): the returned registry is what the engine
/// builder's executor dispatches against, and its advertised tools are the
/// surface the builder snapshots per session.
pub(crate) async fn build_setup(
    catalog: &Catalog,
    http_client: &HttpClient,
    skills: Arc<RwLock<Arc<entanglement_runtime::skills::SkillRegistry>>>,
    user_config: &crate::config::Config,
    file_backups: file_backup::FileBackups,
) -> Setup {
    let provider = select_provider(catalog, http_client, user_config);
    // Canonicalize the working root once at startup (#163, ADR-0054): host-tool
    // containment checks against this, so a symlinked cwd must resolve to its
    // real path here or every resolved target would look like an escape.
    let root = std::env::current_dir()
        .and_then(|p| p.canonicalize())
        .unwrap_or_else(|_| std::path::PathBuf::from("."));
    let secret_env = catalog.key_envs();
    // Per-session permission mode (ADR-0207 stage 4), folded from
    // `OutEvent::ModeChanged` by the tool executor — constructed here,
    // *before* `register_default_tools`, so `bash`'s sandbox resolver
    // (below) and the executor's `ModeResolver` (wired much later, once
    // `Holly` exists) share the exact same map and mode table instead of two
    // copies that could drift. `skutter` always runs the four built-in modes
    // — code, not configuration (ADR-0207 §2).
    let perm_modes = Arc::new(Mutex::new(HashMap::new()));
    let mode_table = Arc::new(ModeTable::builtin().expect("built-in permission modes must parse"));
    // Sandbox confinement is a **mode** fact now (ADR-0207 §6, stage 5b):
    // `SandboxConfig` reads `perm_modes` directly and layers
    // `ENTANGLEMENT_SANDBOX`/`ENTANGLEMENT_SANDBOX_NETWORK` on top as a
    // tighten-only env override (`SandboxPolicy::most_confined`). Off by
    // default — an unset `ENTANGLEMENT_SANDBOX` and a mode with no
    // `sandbox:` key mean unsandboxed, full-privilege execution.
    let sandbox_config = host::SandboxConfig::new(perm_modes.clone(), mode_table.clone());
    // Per-project scratch dir (#524, ADR-0142) — a pre-trusted write location
    // the model is steered toward over `/tmp` (see `system_prompt`'s env
    // block) — a general-purpose scratch carve-out.
    let scratch_base = crate::user_dirs::session_store(&root).scratch_dir().ok();
    // Escape-root grants (ADR-0109, #968): what `/cd` records and the
    // escape-root check (`host::EscapeResolver`, wrapped around the resolver
    // in `services`) lets through without asking. The scratch dir itself is
    // pre-trusted (#524, ADR-0142): every path under it is durably allowed
    // with no grant, for every tool, in every mode.
    let mut extra_root_store = crate::state::ExtraRootStore::managed();
    if let Some(scratch) = &scratch_base {
        extra_root_store = extra_root_store.with_scratch(scratch.clone());
    }
    let extra_root_store = Arc::new(extra_root_store);
    // Session working directories (#764, ADR-0224): core validates a
    // `/cd` through this seam (same root + escape-root store the host tools
    // check), and the executor's per-session view feeds the search tools.
    let workdir_resolver = host::workdir::resolver(root.clone(), Some(extra_root_store.clone()));
    let workdirs = path_grading::SessionWorkdirs::default();
    // The one `JobRegistry` for this process's whole lifetime (#605): shared by
    // `bash` (registered at startup alongside every other built-in, ADR-0195)
    // and `poll`'s job-handle path, so a background job is always pollable
    // through whichever `BashTool` actually spawned it. This also closes #616's
    // job-orphaning — there is only ever one registry.
    let jobs = jobs::JobRegistry::new();
    // The one `RetainedOutputRegistry` for this process's whole lifetime
    // (#608): sub-agent answers write there and `poll`'s
    // retained-output-handle path reads it back — the same shared-instance
    // shape `jobs` above uses.
    let retained = retained_output::RetainedOutputRegistry::new();
    // The one `ScriptRegistry` for this process's whole lifetime (#637,
    // ADR-0185): the executor's `rhai` arm writes a `background: true`
    // script's handle/output there, `poll`'s `x-` path reads it back.
    let scripts = script_ops::ScriptRegistry::new();
    // Undo/rewind (ADR-0212): the file tools back up what they replace;
    // `boot` hands core's `RevertFiles` the same store.
    let mut tools = register_default_tools(
        root.clone(),
        DefaultTools {
            host: host::HostToolOptions {
                backups: Some(file_backups),
                workdirs: Some(workdirs.clone()),
                extra_roots: Some(extra_root_store.clone()),
            },
            secret_env: secret_env.clone(),
            sandbox_resolver: sandbox_config.resolver(),
            jobs: jobs.clone(),
        },
    );
    let escape_root = EscapeRoot {
        root: root.clone(),
        store: extra_root_store,
    };
    // `bash` is always registered (ADR-0195), so the sandbox notice fires
    // whenever confinement is on.
    if sandbox_config.base.is_sandboxed() {
        eprintln!(
            "skutter: bash sandboxed via bubblewrap (ENTANGLEMENT_SANDBOX=bwrap, \
             network: {})",
            if sandbox_config.base.network {
                "allowed"
            } else {
                "cut"
            }
        );
    }
    register_session_tools(&mut tools, root.clone(), skills, workdirs.clone());
    Setup {
        provider,
        tools: tools.shared(),
        escape_root,
        sandbox_config,
        jobs,
        retained,
        scripts,
        workdirs,
        workdir_resolver,
    }
}
