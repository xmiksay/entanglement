//! The optional engine knobs of [`EngineBuilder`]; the executor's are in
//! `executor_setters.rs`. An engine knob documents itself on its
//! [`EngineConfig`] field; this file only forwards. A data knob takes its
//! field's type as is (`Option` included), a seam the bare value.
//!
//! [`EngineConfig`]: entanglement_core::EngineConfig

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use entanglement_core::{
    AgentCatalog, AuxLlmResolver, FileReverter, GenerationParams, GenerationResolver, ModelChoice,
    ModelPricing, ModelResolver, SystemPromptResolver, ToolSpecResolver, UnknownSession,
    WirePolicy, WorkdirResolver,
};

use super::EngineBuilder;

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

    /// The `(provider, model)` a session with no model choice of its own
    /// starts on (#1120): with a [`Self::model_resolver`] it is resolved at
    /// each such session's start — following a live catalog swap, announced
    /// like any binding, refusing the spawn when it no longer resolves —
    /// else it only names what the `llm` factory runs, for pricing and the
    /// session policy's context. Default: none — such a session runs on the
    /// `llm` factory, unbound.
    pub fn default_model(mut self, model: Option<ModelChoice>) -> Self {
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
