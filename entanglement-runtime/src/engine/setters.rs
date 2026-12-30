//! The optional knobs of [`EngineBuilder`]. An engine knob documents itself
//! on its [`EngineConfig`] field, an executor knob on its
//! [`ToolExecutorBuilder`] setter; this file only forwards. A data knob takes
//! its field's type as is (`Option` included), a seam the bare value.
//!
//! [`EngineConfig`]: entanglement_core::EngineConfig
//! [`ToolExecutorBuilder`]: crate::tool_runner::ToolExecutorBuilder

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use entanglement_core::{
    Agent, AgentCatalog, AuxLlmResolver, Catalog, FileReverter, GenerationParams,
    GenerationResolver, ModelPricing, ModelResolver, PermissionProfile, SessionId,
    SystemPromptResolver, ToolSpecResolver, UnknownSession, WirePolicy, WorkdirResolver,
};

use super::EngineBuilder;
use crate::attendance::Attendance;
use crate::host_ns::HostNamespace;
use crate::http_gate::HttpGate;
use crate::jobs::JobRegistry;
use crate::mcp::McpScopes;
use crate::mode::ModeTable;
use crate::path_grading::SessionWorkdirs;
use crate::plan_files::PlanFileRegistry;
use crate::policy::GrantStore;
use crate::retained_output::RetainedOutputRegistry;
use crate::script_ops::ScriptRegistry;
use crate::script_trust::TrustedFolders;
use crate::session_policy::SessionPolicyResolver;
use crate::skills::{SkillRegistry, SkillResolver};

/// The engine's knobs ([`EngineConfig`][entanglement_core::EngineConfig]).
impl EngineBuilder {
    /// A fixed agent catalog, for the engine and the executor alike.
    /// Default: [`AgentCatalog::new`] — the built-in `general` agent.
    pub fn agents(self, agents: AgentCatalog) -> Self {
        self.live_agents(Arc::new(RwLock::new(agents)))
    }

    /// A live-swappable agent catalog: the executor reads every swap, the
    /// engine keeps the catalog it held at [`Self::build`].
    pub fn live_agents(mut self, agents: Arc<RwLock<AgentCatalog>>) -> Self {
        self.agents = agents;
        self
    }

    /// Per-session tool schemas. Default: the one advertised surface,
    /// snapshotted at a session's first resolution.
    pub fn tool_spec_resolver(mut self, resolver: ToolSpecResolver) -> Self {
        self.config.tool_spec_resolver = Some(resolver);
        self
    }

    /// Per-turn system prompt. Default: the agent's prompt with its `<env>`
    /// date pinned per session.
    pub fn system_prompt_resolver(mut self, resolver: SystemPromptResolver) -> Self {
        self.config.system_prompt_resolver = Some(resolver);
        self
    }

    /// The static "what modes exist" text. Default: the built-in modes' text;
    /// set it with a custom [`Self::mode_table`].
    pub fn modes_preamble(mut self, preamble: Option<String>) -> Self {
        self.config.modes_preamble = preamble;
        self
    }

    /// The modes narrowest → widest — core's child-spawn clamp and the
    /// ladder `request_mode` widens along (ADR-0267); an empty ladder
    /// compares nothing, so `request_mode` is then not served. Default: the
    /// built-in ladder; set it with a custom [`Self::mode_table`].
    pub fn mode_ladder(mut self, ladder: Vec<String>) -> Self {
        self.config.mode_ladder = ladder;
        self
    }

    /// The default backend's provider name — only what a session policy's
    /// `PolicyContext::provider` says for an unpinned session. Default:
    /// none.
    pub fn default_provider(mut self, provider: Option<String>) -> Self {
        self.default_provider = provider;
        self
    }

    /// The default backend's model id, for pricing and an unpinned
    /// session's `PolicyContext::model`. Default: none.
    pub fn default_model(mut self, model: Option<String>) -> Self {
        self.config.default_model = model;
        self
    }

    /// The default model's context window. Default: core's flat fallback.
    pub fn context_window(mut self, window: Option<usize>) -> Self {
        self.config.context_window = window;
        self
    }

    /// The default model's generation knobs. Default: the backend's own.
    pub fn generation(mut self, generation: Option<GenerationParams>) -> Self {
        self.config.generation = generation;
        self
    }

    /// Per-model USD pricing. Default: empty (unknown cost).
    pub fn pricing(mut self, pricing: HashMap<String, ModelPricing>) -> Self {
        self.config.pricing = pricing;
        self
    }

    /// Live model switching (`SetModel`). Default: none — refused.
    pub fn model_resolver(mut self, resolver: ModelResolver) -> Self {
        self.config.model_resolver = Some(resolver);
        self
    }

    /// An agent's persisted generation override. Default: none.
    pub fn generation_resolver(mut self, resolver: GenerationResolver) -> Self {
        self.config.generation_resolver = Some(resolver);
        self
    }

    /// The backend per side purpose (compaction). Default: the session's own.
    pub fn aux_llm_resolver(mut self, resolver: AuxLlmResolver) -> Self {
        self.config.aux_llm_resolver = Some(resolver);
        self
    }

    /// Re-offer a parked tool batch after this much silence. Default: 60 s.
    pub fn reoffer_interval(mut self, interval: Option<Duration>) -> Self {
        self.config.reoffer_interval = interval;
        self
    }

    /// Cap on LLM round-trips per turn. Default: 200.
    pub fn max_turns(mut self, max: usize) -> Self {
        self.config.max_turns = max;
        self
    }

    /// Cap on ambiguous-stop retries. Default: 2.
    pub fn max_ambiguous_stop_retries(mut self, max: usize) -> Self {
        self.config.max_ambiguous_stop_retries = max;
        self
    }

    /// Hibernate a settled root after this long idle. Default: never.
    pub fn idle_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.config.idle_ttl = ttl;
        self
    }

    /// Summarize before pruning on context overflow. Default: `true`.
    pub fn auto_compact(mut self, auto: bool) -> Self {
        self.config.auto_compact = auto;
        self
    }

    /// What a message for a session with no live task does. Default: spawn
    /// a blank root.
    pub fn unknown_session(mut self, policy: UnknownSession) -> Self {
        self.config.unknown_session = policy;
        self
    }

    /// Performs `RevertFiles`. Default: none — refused.
    pub fn file_reverter(mut self, reverter: FileReverter) -> Self {
        self.config.file_reverter = Some(reverter);
        self
    }

    /// Validates a session working directory. Default: none — refused.
    pub fn workdir_resolver(mut self, resolver: WorkdirResolver) -> Self {
        self.config.workdir_resolver = Some(resolver);
        self
    }

    /// Which `InMsg` variants `send_from_wire` admits. Default: the
    /// built-in allowlist.
    pub fn wire_policy(mut self, policy: WirePolicy) -> Self {
        self.config.wire_policy = policy;
        self
    }
}

/// The executor's knobs ([`ToolExecutorBuilder`][crate::tool_runner::ToolExecutorBuilder]).
impl EngineBuilder {
    /// The mode table the session's mode resolves against. Default: the
    /// built-in modes. Set [`Self::mode_ladder`] and [`Self::modes_preamble`]
    /// to match it — [`Self::build`] warns when they still name or describe
    /// other modes.
    pub fn mode_table(mut self, table: Arc<ModeTable>) -> Self {
        self.mode_table = Some(table.clone());
        self.executor = self.executor.mode_table(table);
        self
    }

    /// The session→[`Agent`] map the executor folds `SessionStarted`/
    /// `AgentChanged` into — share it with a resolver that grades by the
    /// session's agent. Default: private.
    pub fn active(mut self, active: Arc<Mutex<HashMap<SessionId, Agent>>>) -> Self {
        self.executor = self.executor.active(active);
        self
    }

    /// The session→mode map the executor folds `ModeChanged` into — share
    /// it with a resolver that grades by mode. Default: private.
    pub fn perm_modes(mut self, modes: Arc<Mutex<HashMap<SessionId, String>>>) -> Self {
        self.executor = self.executor.perm_modes(modes);
        self
    }

    /// The permission ceiling every grade is clamped to. Default: allow-all.
    pub fn base(mut self, base: PermissionProfile) -> Self {
        self.executor = self.executor.base(base);
        self
    }

    /// Where "always allow" grants are kept. Default: in memory.
    pub fn grants(mut self, grants: Arc<dyn GrantStore>) -> Self {
        self.executor = self.executor.grants(grants);
        self
    }

    /// The project root path arguments grade against. Default: none.
    pub fn root(mut self, root: PathBuf) -> Self {
        self.executor = self.executor.root(root);
        self
    }

    /// Session-keyed MCP scopes — the one MCP attach route; their resolver
    /// is the default policy's MCP part (#1045). Default: none.
    pub fn mcp_scopes(mut self, scopes: Arc<McpScopes>) -> Self {
        self.executor = self.executor.mcp_scopes(scopes);
        self
    }

    /// Which sessions a head watches. Default: private — nobody watches.
    pub fn attendance(mut self, attendance: Attendance) -> Self {
        self.executor = self.executor.attendance(attendance);
        self
    }

    /// The live skill registry. Default: empty.
    pub fn live_skills(mut self, skills: Arc<RwLock<Arc<SkillRegistry>>>) -> Self {
        self.executor = self.executor.live_skills(skills);
        self
    }

    /// Each session's own skills (ADR-0249): `list_skills` and `load_skill`
    /// read the session's snapshot
    /// of `resolver(session)`, falling back to [`Self::live_skills`]. The
    /// executor serves that `load_skill` ahead of any registered one and
    /// `build` advertises it; the registry is never written (#998).
    /// Default: none.
    pub fn skill_resolver(mut self, resolver: SkillResolver) -> Self {
        self.executor = self.executor.skill_resolver(resolver);
        self
    }

    /// The script-library prelude (#1020, ADR-0271): named Rune libraries
    /// every session's scripts call as `<library>::<fn>`, live through the
    /// handle; a session policy's own libraries add to it. Default: none.
    pub fn script_libraries(mut self, libraries: crate::script_library::ScriptLibraries) -> Self {
        self.executor = self.executor.script_libraries(libraries);
        self
    }

    /// The embedder binding sets (#1021, ADR-0272): typed Rust functions
    /// every session's scripts call as `<module>::<fn>(…).await`, graded
    /// like a tool call; a session policy's `binding_sets` picks a
    /// session's own. Default: none.
    pub fn binding_sets(mut self, sets: crate::binding_set::BindingSets) -> Self {
        self.executor = self.executor.binding_sets(sets);
        self
    }

    /// One resolver for a session's whole policy (#1045, ADR-0270), asked
    /// lazily at its first round or snapshot read and kept as one snapshot
    /// until [`Engine::policies`][crate::Engine::policies] marks it stale —
    /// it then re-resolves once, at its next round or call. Must not block
    /// or do I/O. It replaces [`Self::skill_resolver`] and the [`Self::mcp_scopes`]
    /// resolver, and overrides [`Self::script_limits`] per session.
    /// Default: the policy those setters describe.
    pub fn session_policy(mut self, resolver: SessionPolicyResolver) -> Self {
        self.executor = self.executor.session_policy(resolver);
        self
    }

    /// The HMAC key of every policy fingerprint. Default: random per
    /// engine — fingerprints compare only within its lifetime; set a stable
    /// secret to compare them across restarts and resumes.
    pub fn policy_fingerprint_key(mut self, key: impl Into<Vec<u8>>) -> Self {
        self.executor = self.executor.policy_fingerprint_key(key);
        self
    }

    /// Serve and advertise `request_mode` (ADR-0267). Off, it is left off
    /// the default surface, a call gets a tool error, never an approval
    /// card, and the default modes preamble stops naming it. Default: on.
    pub fn request_mode(mut self, enabled: bool) -> Self {
        self.executor = self.executor.request_mode(enabled);
        self
    }

    /// Serve the `script` tool (#1029). Off removes it entirely: not
    /// advertised, a call is an unknown tool, and no discovery or tool
    /// text names scripts — the default modes preamble included. Combined
    /// with a script-only setting (`binding_sets`, `script_libraries`,
    /// `host_namespace`, `http_gate`, `script_limits`) [`Self::build`] fails
    /// with
    /// [`ConfigError::Conflicting`](entanglement_core::ConfigError::Conflicting).
    /// Default: on.
    pub fn script(mut self, enabled: bool) -> Self {
        self.executor = self.executor.script(enabled);
        self
    }

    /// The skill layer dirs whose files always ask before a write. Default:
    /// none.
    pub fn skill_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.executor = self.executor.skill_dirs(dirs);
        self
    }

    /// A host script namespace backed by a registered tool. Default: none.
    pub fn host_namespace(mut self, ns: HostNamespace) -> Self {
        self.executor = self.executor.host_namespace(ns);
        self
    }

    /// Enable the script `http` module over this gate. Default: off.
    pub fn http_gate(mut self, gate: Arc<HttpGate>) -> Self {
        self.executor = self.executor.http_gate(gate);
        self
    }

    /// Folders whose scripts run trusted. Default: none.
    pub fn script_trusted(mut self, folders: impl Into<TrustedFolders>) -> Self {
        self.executor = self.executor.script_trusted(folders);
        self
    }

    /// The engine default for a script run's instruction budget, memory
    /// limit and wall-clock ceiling (#1019); a session policy overrides it
    /// per session. Default: 10M instructions, 64 MiB, no ceiling.
    pub fn script_limits(mut self, limits: crate::script::ScriptLimits) -> Self {
        self.executor = self.executor.script_limits(limits);
        self
    }

    /// The provider catalog `list_models` lists. Default: none.
    pub fn catalog(mut self, catalog: Arc<Catalog>) -> Self {
        self.executor = self.executor.catalog(catalog);
        self
    }

    /// The background-job registry a `bash`-like tool writes. Default:
    /// private.
    pub fn jobs(mut self, jobs: JobRegistry) -> Self {
        self.executor = self.executor.jobs(jobs);
        self
    }

    /// What a sub-agent becomes once its parent collected its turn's
    /// answer (#1026); `Hibernate` needs a `UnknownSession::Resume`
    /// [`Self::unknown_session`]. Default: keep it live.
    pub fn finished_subagents(mut self, policy: crate::subagent::FinishedSubagent) -> Self {
        self.executor = self.executor.finished_subagents(policy);
        self
    }

    /// The retained sub-agent output registry. Default: private.
    pub fn retained(mut self, retained: RetainedOutputRegistry) -> Self {
        self.executor = self.executor.retained(retained);
        self
    }

    /// The background-script registry. Default: private.
    pub fn scripts(mut self, scripts: ScriptRegistry) -> Self {
        self.executor = self.executor.scripts(scripts);
        self
    }

    /// The per-session workdir view. Default: private.
    pub fn workdirs(mut self, workdirs: SessionWorkdirs) -> Self {
        self.executor = self.executor.workdirs(workdirs);
        self
    }

    /// Plan-file staleness tracking. Default: private.
    pub fn plan_files(mut self, plan_files: Arc<PlanFileRegistry>) -> Self {
        self.executor = self.executor.plan_files(plan_files);
        self
    }
}
