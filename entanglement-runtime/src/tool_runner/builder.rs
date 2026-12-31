//! [`ToolExecutor::builder`] (#724): the lower-level constructor of the
//! runtime tool executor. An embedder starts from
//! [`Engine::builder`][crate::Engine::builder] (#935), which composes the
//! engine, this executor and the persistence tap and forwards every setter
//! below; this builder stays for the integration suites that drive a bare
//! `Holly` with a hand-picked executor.
//!
//! Required inputs (the engine handle and the tool registry) go into
//! [`ToolExecutor::builder`] itself, so a half-configured executor can't be
//! spawned. Every other seam is optional; its default is documented on its
//! setter and summarized in `docs/embedding/tool-execution.md`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use entanglement_core::{Agent, AgentCatalog, Holly, Permission, PermissionProfile, SessionId};

use crate::jobs::JobRegistry;
use crate::mcp::McpScopes;
use crate::mode::ModeTable;
use crate::plan_files::PlanFileRegistry;
use crate::policy::{GrantStore, PermissionResolver};
use crate::retained_output::RetainedOutputRegistry;
use crate::script_ops::ScriptRegistry;
use crate::skills::{SessionSkills, SkillRegistry, SkillResolver};
use crate::tools::SharedRegistry;

use super::DiscoverySurface;

/// Namespace for [`ToolExecutor::builder`]; the spawned executor itself is
/// just its `JoinHandle` (abort it to shut the executor down).
pub struct ToolExecutor;

impl ToolExecutor {
    /// Start configuring the per-engine tool executor over `holly`'s outbox,
    /// dispatching against `tools` (a [`SharedRegistry`] so a live MCP
    /// add/remove is visible without a restart, ADR-0096 — an owned
    /// [`crate::tools::ToolRegistry`] converts with `.shared()`).
    pub fn builder(holly: &Holly, tools: SharedRegistry) -> ToolExecutorBuilder {
        ToolExecutorBuilder {
            holly: Some(holly.clone()),
            ..ToolExecutorBuilder::unbound(tools)
        }
    }
}

impl ToolExecutorBuilder {
    /// A builder with no engine yet: [`crate::Engine`]'s builder collects the
    /// executor's setters before the `Holly` it spawns on exists, and binds
    /// it with [`Self::spawn_on`].
    pub(crate) fn unbound(tools: SharedRegistry) -> Self {
        Self {
            holly: None,
            tools,
            jobs: JobRegistry::new(),
            retained: RetainedOutputRegistry::new(),
            scripts: ScriptRegistry::new(),
            agents: Arc::new(RwLock::new(AgentCatalog::new())),
            skills: SessionSkills::default(),
            base: PermissionProfile::new(Permission::Allow),
            active: Arc::new(Mutex::new(HashMap::new())),
            perm_modes: Arc::new(Mutex::new(HashMap::new())),
            resolver: None,
            grants: None,
            root: None,
            mode_table: None,
            plan_files: Arc::new(PlanFileRegistry::new()),
            mcp_scopes: None,
            catalog: None,
            discovery: DiscoverySurface::default(),
            workdirs: crate::path_grading::SessionWorkdirs::default(),
            http_gate: None,
            script_trusted: Default::default(),
            skill_dirs: Vec::new(),
            attendance: crate::attendance::Attendance::new(),
            host_namespaces: Vec::new(),
            binding_sets: Default::default(),
            script_limits: Default::default(),
            script_libraries: Default::default(),
            session_policy: None,
            legacy_skills: None,
            policies: Default::default(),
            policy_key: None,
            default_backend: (None, None),
            request_mode: true,
            script: true,
            mode_ladder: None,
            probes: None,
            finished: Default::default(),
            resumes_hibernated: false,
        }
    }

    pub(crate) fn session_skills(&self) -> &SessionSkills {
        &self.skills
    }

    /// Spawn on `holly` — the [`Self::unbound`] counterpart of [`Self::spawn`]
    /// — serving the engine handle's script checks and test runs from
    /// `probes` (#1042).
    pub(crate) fn spawn_on(
        mut self,
        holly: &Holly,
        probes: tokio::sync::mpsc::UnboundedReceiver<super::Probe>,
    ) -> tokio::task::JoinHandle<()> {
        self.holly = Some(holly.clone());
        self.probes = Some(probes);
        super::spawn_executor(self)
    }
}

/// Configures and spawns the tool executor; see [`ToolExecutor::builder`].
/// Fields are `pub(super)` so `tool_runner::spawn_executor` can destructure
/// them — the builder is the executor's whole input set.
#[must_use = "a ToolExecutorBuilder does nothing until `.spawn()` is called"]
pub struct ToolExecutorBuilder {
    /// `None` only on a crate-internal [`Self::unbound`] builder, which is
    /// always spawned through [`Self::spawn_on`].
    pub(super) holly: Option<Holly>,
    pub(super) tools: SharedRegistry,
    pub(super) jobs: JobRegistry,
    pub(super) retained: RetainedOutputRegistry,
    pub(super) scripts: ScriptRegistry,
    pub(super) agents: Arc<RwLock<AgentCatalog>>,
    pub(super) skills: SessionSkills,
    pub(super) base: PermissionProfile,
    pub(super) active: Arc<Mutex<HashMap<SessionId, Agent>>>,
    pub(super) perm_modes: Arc<Mutex<HashMap<SessionId, String>>>,
    pub(super) resolver: Option<Arc<dyn PermissionResolver>>,
    pub(super) grants: Option<Arc<dyn GrantStore>>,
    pub(super) root: Option<std::path::PathBuf>,
    pub(super) mode_table: Option<Arc<ModeTable>>,
    pub(super) plan_files: Arc<PlanFileRegistry>,
    pub(super) mcp_scopes: Option<Arc<McpScopes>>,
    pub(super) catalog: Option<Arc<RwLock<entanglement_core::Catalog>>>,
    pub(super) discovery: DiscoverySurface,
    pub(super) workdirs: crate::path_grading::SessionWorkdirs,
    pub(super) http_gate: Option<Arc<crate::http_gate::HttpGate>>,
    pub(super) script_trusted: crate::script_trust::TrustedFolders,
    pub(super) skill_dirs: Vec<std::path::PathBuf>,
    pub(super) attendance: crate::attendance::Attendance,
    pub(super) host_namespaces: Vec<crate::host_ns::HostNamespace>,
    pub(super) binding_sets: crate::binding_set::BindingSets,
    /// `None` until set, so [`Self::script_conflicts`] sees an explicit
    /// setting; spawn falls back to the default limits.
    pub(super) script_limits: Option<crate::script::ScriptLimits>,
    pub(super) script_libraries: crate::script_library::ScriptLibraries,
    pub(super) session_policy: Option<crate::session_policy::SessionPolicyResolver>,
    /// A `skill_resolver`, kept for the default policy (#1045).
    pub(super) legacy_skills: Option<SkillResolver>,
    pub(super) policies: crate::session_policy::SessionPolicies,
    pub(super) policy_key: Option<Arc<[u8]>>,
    /// `(provider, model)` a session runs on when nothing pins it.
    pub(super) default_backend: (Option<String>, Option<String>),
    pub(super) request_mode: bool,
    pub(super) script: bool,
    pub(super) mode_ladder: Option<Vec<String>>,
    /// The engine handle's script checks and test runs (#1042).
    pub(super) probes: Option<tokio::sync::mpsc::UnboundedReceiver<super::Probe>>,
    pub(crate) finished: crate::subagent::FinishedSubagent,
    /// Whether the engine lazily resumes a hibernated id (#1026).
    pub(crate) resumes_hibernated: bool,
}

impl ToolExecutorBuilder {
    /// The per-session workdir view (#764, ADR-0224) this executor writes
    /// from each `ToolExec` — share it with the `glob`/`grep` tools so they
    /// print paths relative to the session's workdir. Default: private.
    pub fn workdirs(mut self, workdirs: crate::path_grading::SessionWorkdirs) -> Self {
        self.workdirs = workdirs;
        self
    }

    /// The background-job registry (#605) the caller's `BashTool` writes, so
    /// `poll`'s job-handle path reaches the jobs `bash` actually spawned.
    /// Default: a private registry — fine when no external `BashTool` shares it.
    pub fn jobs(mut self, jobs: JobRegistry) -> Self {
        self.jobs = jobs;
        self
    }

    /// The retained-output registry (#608) a truncated sub-agent answer is
    /// written into, read back by `poll`. Default: private.
    pub fn retained(mut self, retained: RetainedOutputRegistry) -> Self {
        self.retained = retained;
        self
    }

    /// The background-script registry (#637, ADR-0185). Default: private —
    /// the executor's own `script` and `poll` arms share it.
    pub fn scripts(mut self, scripts: ScriptRegistry) -> Self {
        self.scripts = scripts;
        self
    }

    /// A fixed agent catalog (the runtime's read-only copy of the engine's).
    /// Default: [`AgentCatalog::new`] — the built-in profiles only.
    pub fn agents(self, agents: AgentCatalog) -> Self {
        self.live_agents(Arc::new(RwLock::new(agents)))
    }

    /// A live-swappable agent catalog (#329): a definitions watcher replaces
    /// the inner value and the executor sees it on its next lookup.
    pub fn live_agents(mut self, agents: Arc<RwLock<AgentCatalog>>) -> Self {
        self.agents = agents;
        self
    }

    /// The live skill registry `load_skill` resolves against (#400) — the
    /// executor emits `OutEvent::SkillActive` off it. Default: empty.
    pub fn live_skills(mut self, skills: Arc<RwLock<Arc<SkillRegistry>>>) -> Self {
        self.skills.set_live(skills);
        self
    }

    /// The global permission ceiling (#172, `config.yml` `permissions:`):
    /// every resolved grade is clamped least-privilege against it, and the
    /// default resolver is built over it. Default: allow-all, i.e. no clamp —
    /// the same profile an absent `permissions:` section yields.
    pub fn base(mut self, base: PermissionProfile) -> Self {
        self.base = base;
        self
    }

    /// The shared session→[`Agent`] map the executor folds lifecycle events
    /// into (spawn gating). Default: a private map;
    /// pass one only if the caller reads it too.
    pub fn active(mut self, active: Arc<Mutex<HashMap<SessionId, Agent>>>) -> Self {
        self.active = active;
        self
    }

    /// The session→permission-mode map (ADR-0207) folded from
    /// `OutEvent::ModeChanged`; the default resolver grades from it. Default:
    /// private.
    ///
    /// A custom [`Self::resolver`] that reads a mode map
    /// **must** be handed the same `Arc` here: otherwise the executor folds
    /// `ModeChanged` into its private map and the resolver silently grades
    /// from a map that never changes.
    pub fn perm_modes(mut self, perm_modes: Arc<Mutex<HashMap<SessionId, String>>>) -> Self {
        self.perm_modes = perm_modes;
        self
    }

    /// The `Allow | Ask | Deny` decider (#311) — a multi-tenant embedder's
    /// own rules. Default: a [`crate::policy::ModeResolver`] over this
    /// builder's final `perm_modes`, `mode_table`, `tools` and `base`, with
    /// root-relative path normalization when [`Self::root`] is set.
    /// A custom resolver that grades off a session→mode map must share that
    /// map via [`Self::perm_modes`], or it never sees a mode change. Either
    /// way the executor wraps it in the agent narrowing (#936): a session's
    /// agent `disallowed_tools` deny on top of its grade.
    pub fn resolver(mut self, resolver: Arc<dyn PermissionResolver>) -> Self {
        self.resolver = Some(resolver);
        self
    }

    /// Where "always allow" grants are recorded (#311). Default: an
    /// [`InMemoryGrantStore`][crate::policy::InMemoryGrantStore] — an `Always`
    /// grant lasts until the process exits. A head that persists grants
    /// passes its own store (`skutter` keeps them in a managed file).
    pub fn grants(mut self, grants: Arc<dyn GrantStore>) -> Self {
        self.grants = Some(grants);
        self
    }

    /// The canonical project root: a path argument is graded relative to
    /// it (ADR-0125) and `propose_plan` resolves plan files against it. The
    /// library keeps no containment of its own — a head that confines its
    /// tools to the root does so in its tools and its resolver (#968).
    /// Default: none — path arguments grade verbatim and plans resolve
    /// against the process cwd.
    pub fn root(mut self, root: std::path::PathBuf) -> Self {
        self.root = Some(root);
        self
    }

    /// The mode table `perm_modes` names resolve against (ADR-0207) — the
    /// default resolver's rules and a spawn's `max_depth`/`max_agents`.
    /// Default: [`ModeTable::builtin`] (no `config.yml` `modes:` tuning).
    pub fn mode_table(mut self, mode_table: Arc<ModeTable>) -> Self {
        self.mode_table = Some(mode_table);
        self
    }

    /// Plan-file staleness tracking (#513), shared with a plans-folder watch
    /// (`plan_watch::spawn_plans_watcher`, #627). Default: private.
    pub fn plan_files(mut self, plan_files: Arc<PlanFileRegistry>) -> Self {
        self.plan_files = plan_files;
        self
    }

    /// The provider/model catalog `list_models` lists and `agent`'s `model`
    /// parameter is validated against. Default: none — both report "no
    /// catalog configured".
    pub fn catalog(self, catalog: Arc<entanglement_core::Catalog>) -> Self {
        self.live_catalog(Arc::new(RwLock::new(Arc::unwrap_or_clone(catalog))))
    }

    /// A live-swappable provider catalog (#1030): replace the inner value
    /// and the next `list_models` or `agent` `model` check reads it.
    pub fn live_catalog(mut self, catalog: Arc<RwLock<entanglement_core::Catalog>>) -> Self {
        self.catalog = Some(catalog);
        self
    }

    /// The user and project skill layer dirs (`skutter`'s `skills::skill_dirs`
    /// is one source):
    /// a `write`/`edit`/`apply_patch` of a `SKILL.md`/`lib.rn` under one
    /// always asks (ADR-0228). Default: none.
    pub fn skill_dirs(mut self, dirs: Vec<std::path::PathBuf>) -> Self {
        self.skill_dirs = dirs;
        self
    }

    /// The discovery tools' shared state (ADR-0226), shared with the
    /// caller's tool-spec resolver. Default: [`DiscoverySurface::default`] —
    /// private state and an empty MCP roster.
    pub fn discovery(mut self, discovery: DiscoverySurface) -> Self {
        self.discovery = discovery;
        self
    }

    /// The attendance registry the heads register their watchers in
    /// (ADR-0247): a watched session — or a child of one — parks an `Ask`
    /// instead of collapsing it, and its cards and questions never time
    /// out. Default: private, so nobody watches and a mode's
    /// `question_timeout` alone decides.
    pub fn attendance(mut self, attendance: crate::attendance::Attendance) -> Self {
        self.attendance = attendance;
        self
    }

    /// Serve the `request_mode` tool (ADR-0267). Off: a call gets a tool
    /// error and never parks a card; it stays non-maskable, so this is the
    /// one way to drop it — pass [`Self::request_mode_spec`] to a custom
    /// surface ([`crate::Engine::builder`] does that for its own). Default:
    /// on.
    pub fn request_mode(mut self, enabled: bool) -> Self {
        self.request_mode = enabled;
        self
    }

    /// The modes narrowest → widest that `request_mode` widens along
    /// (ADR-0267) — the engine's `EngineConfig::mode_ladder`, which
    /// [`crate::Engine::builder`] forwards here. As in core, an empty
    /// ladder compares nothing, so nothing widens and the tool is not
    /// served. Default (never called): the built-in ladder.
    pub fn mode_ladder(mut self, ladder: Vec<String>) -> Self {
        self.mode_ladder = Some(ladder);
        self
    }

    /// The `request_mode` this executor serves, for the advertised surface
    /// ([`crate::tool_advertising::surface::SurfaceSources`]): `None` when
    /// [`Self::request_mode`] is off or the ladder has nothing to widen into
    /// — the executor then refuses every call to it (ADR-0267).
    pub fn request_mode_spec(&self) -> Option<crate::request_mode::ServedRequestMode> {
        match &self.mode_ladder {
            Some(ladder) => self.request_mode_spec_along(ladder),
            None => self.request_mode_spec_along(&crate::mode::BUILTIN_LADDER),
        }
    }

    /// [`Self::request_mode_spec`] as if `ladder` were set — what
    /// [`crate::EngineBuilder`] serves before it forwards its ladder here.
    pub(crate) fn request_mode_spec_along<S: AsRef<str>>(
        &self,
        ladder: &[S],
    ) -> Option<crate::request_mode::ServedRequestMode> {
        self.request_mode
            .then(|| crate::request_mode::ServedRequestMode::for_ladder(ladder))
            .flatten()
    }

    /// What happens to a sub-agent once its parent collected its turn's
    /// answer (#1026): kept live, hibernated or closed — see
    /// [`FinishedSubagent`](crate::subagent::FinishedSubagent). A bare
    /// executor's `agent_send` refuses a hibernated child; only
    /// [`crate::Engine::builder`] knows the engine resumes it. Default: keep.
    pub fn finished_subagents(mut self, policy: crate::subagent::FinishedSubagent) -> Self {
        self.finished = policy;
        self
    }

    /// Spawn the executor. Subscribes to the engine synchronously, before
    /// returning, so no `ToolExec`/`Prompt` sent right after is missed; runs
    /// until the engine's outbox closes.
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        super::spawn_executor(self)
    }
}

// The per-session policy setters (#1045) and the script tool's own
// (#1029), split out along the 400-line cap.
mod policy;
mod script;
#[cfg(test)]
mod tests;
