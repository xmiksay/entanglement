//! [`Engine::builder`] (#935): the embedder's one constructor. It spawns the
//! core engine ([`Holly`]), the tool executor that answers its `ToolExec`
//! round-trip and the persistence tap over a [`RecordSink`], and wires the
//! state they must share — the agent catalog, the advertising state behind
//! the one advertised surface, the discovery tools — so an embedder no
//! longer hand-assembles an [`EngineConfig`] and a
//! [`ToolExecutorBuilder`] that have to agree with each other.
//!
//! Four inputs are required: the LLM factory, the tool registry, the
//! permission resolver and the record sink. Every other knob is a setter
//! with a working default (see `engine/setters.rs` and
//! `docs/embedding/tool-execution.md`).

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use entanglement_core::{
    AgentCatalog, ConfigError, EngineConfig, Holly, LlmFactory, UnknownSession,
};
use tokio::task::JoinHandle;

use crate::mode::ModeTable;
use crate::persistence::{spawn_persistence_subscriber_with_sink, RecordSink};
use crate::policy::PermissionResolver;
use crate::session_policy::SessionPolicies;
use crate::subagent::FinishedSubagent;
use crate::tool_advertising::surface::{build_surface, tool_spec_resolver, SurfaceSources};
use crate::tool_advertising::{AdvertisingState, SharedAdvertisingState};
use crate::tool_runner::{DiscoverySurface, ToolExecutorBuilder};
use crate::{mode, system_prompt_mode, SharedRegistry};

// Script checks and test runs against a session (#1042).
mod scripts;
mod setters;
#[cfg(test)]
mod tests;

/// How long [`Engine::shutdown`] waits for the persistence tap to drain
/// before giving up on it: a sink write that never returns must not hang the
/// embedder's shutdown forever.
const PERSISTENCE_DRAIN: Duration = Duration::from_secs(5);

/// A running engine: the core actor plus the runtime tasks around it.
/// Talk to it through [`Self::holly`] (`send`/`subscribe`); stop it with
/// [`Self::shutdown`].
pub struct Engine {
    holly: Holly,
    advertising: SharedAdvertisingState,
    policies: SessionPolicies,
    /// The executor's script checks and test runs (#1042).
    probes: tokio::sync::mpsc::UnboundedSender<crate::tool_runner::Probe>,
    executor: JoinHandle<()>,
    persistence: JoinHandle<()>,
}

/// Configures and starts an [`Engine`]; see [`Engine::builder`].
#[must_use = "an EngineBuilder does nothing until `.build()` is called"]
pub struct EngineBuilder {
    config: EngineConfig,
    tools: SharedRegistry,
    sink: Arc<dyn RecordSink>,
    agents: Arc<RwLock<AgentCatalog>>,
    advertising: SharedAdvertisingState,
    executor: ToolExecutorBuilder,
    /// The custom table [`Self::mode_table`] forwarded, kept to check the
    /// engine-side ladder and preamble against it at [`Self::build`].
    mode_table: Option<Arc<ModeTable>>,
    /// The default backend's provider, for the session policy's context.
    default_provider: Option<String>,
}

impl Engine {
    /// Start configuring an engine.
    ///
    /// - `llm` builds each session's backend (`entanglement_provider::factory_for`
    ///   for a catalog entry, or `EchoLlm` for an offline stub);
    /// - `tools` is the registry the executor dispatches against — the tools
    ///   that set `Tool::advertised` plus the executor's own routes are the
    ///   model's surface;
    /// - `resolver` grades every call `Allow | Ask | Deny` (wrapped in the
    ///   agent narrowing, #936). A resolver that grades off the session's
    ///   mode must share its mode map through [`EngineBuilder::perm_modes`];
    /// - `sink` receives every log record of the persistence tap.
    ///
    /// The defaults match each other: the built-in mode table, its ladder and
    /// its `modes_preamble`; the built-in `general` agent; the one advertised
    /// surface snapshotted per session; the `<env>` date pin as the system
    /// prompt resolver; in-memory grants.
    pub fn builder(
        llm: LlmFactory,
        tools: SharedRegistry,
        resolver: Arc<dyn PermissionResolver>,
        sink: Arc<dyn RecordSink>,
    ) -> EngineBuilder {
        EngineBuilder {
            config: EngineConfig {
                llm_factory: llm,
                modes_preamble: Some(mode::describe::modes_preamble()),
                mode_ladder: mode::BUILTIN_LADDER.map(String::from).to_vec(),
                ..EngineConfig::default()
            },
            executor: ToolExecutorBuilder::unbound(tools.clone()).resolver(resolver),
            tools,
            sink,
            agents: Arc::new(RwLock::new(AgentCatalog::new())),
            advertising: Arc::new(AdvertisingState::new()),
            mode_table: None,
            default_provider: None,
        }
    }

    /// The engine handle every head talks to. Cheap to clone.
    pub fn holly(&self) -> &Holly {
        &self.holly
    }

    /// The per-session advertising state (ADR-0226) the surface resolver,
    /// the system-prompt resolver and the discovery tools share — what a
    /// head reads to show which tools a session was advertised.
    pub fn advertising(&self) -> &SharedAdvertisingState {
        &self.advertising
    }

    /// Each session's policy snapshot (#1045, ADR-0270) — where a trusted
    /// embedder refreshes one session's, or a tenant's, after its policy
    /// changed. Never reachable from the wire.
    pub fn policies(&self) -> &SessionPolicies {
        &self.policies
    }

    /// Stop the executor, shut the engine down and let the persistence tap
    /// write what is still buffered, waiting at most 5 s for it.
    pub async fn shutdown(self) {
        self.executor.abort();
        self.holly.shutdown().await;
        if tokio::time::timeout(PERSISTENCE_DRAIN, self.persistence)
            .await
            .is_err()
        {
            tracing::warn!("persistence tap did not drain within 5s; shutting down without it");
        }
    }
}

impl EngineBuilder {
    /// The `request_mode` the built engine will serve and advertise, from
    /// the current [`Self::request_mode`] knob and
    /// [`Self::mode_ladder`]: `None` when it is off or the ladder has
    /// nothing to widen into (ADR-0267). A custom `tool_spec_resolver`
    /// passes this to `build_surface`/`SurfaceSources` so its surface
    /// matches what the executor serves.
    pub fn request_mode_spec(&self) -> Option<crate::request_mode::ServedRequestMode> {
        self.executor
            .request_mode_spec_along(&self.config.mode_ladder)
    }

    /// Whether the built engine serves `script` ([`Self::script`]) — what a
    /// custom `tool_spec_resolver` passes to `build_surface`/`SurfaceSources`.
    pub fn script_enabled(&self) -> bool {
        self.executor.script_enabled()
    }

    /// Advertise `list_skills` under `text` instead of the runtime's
    /// neutral default — one engine-wide text, so every session's surface
    /// stays identical (#1022). Default: the runtime's text.
    pub fn list_skills_description(mut self, text: impl Into<String>) -> Self {
        self.executor = self.executor.list_skills_description(text);
        self
    }

    /// Advertise the `load_skill` the executor serves (with a
    /// [`Self::skill_resolver`] or [`Self::session_policy`]) under `text`
    /// — engine-wide, like [`Self::list_skills_description`]; a registered
    /// [`LoadSkillTool`](crate::skills::LoadSkillTool) takes its own
    /// `with_description`, and `build` warns when this text would reach no
    /// served one. Default: the runtime's neutral text.
    pub fn load_skill_description(mut self, text: impl Into<String>) -> Self {
        self.executor = self.executor.load_skill_description(text);
        self
    }

    /// Validate the configuration and start the engine, the executor and
    /// the persistence tap. Both subscribe before this returns, so nothing
    /// sent afterwards is missed. Must run inside a Tokio runtime.
    ///
    /// [`ConfigError::Conflicting`] when `script` is off but a script-only
    /// setting is set (#1029).
    pub fn build(self) -> Result<Engine, ConfigError> {
        let request_mode = self.request_mode_spec();
        let script = self.script_enabled();
        let conflicts = self.executor.script_conflicts();
        if !conflicts.is_empty() {
            return Err(ConfigError::Conflicting(format!(
                "the script tool is off, but {} only configure scripts",
                conflicts.join(", ")
            )));
        }
        let Self {
            mut config,
            tools,
            sink,
            agents,
            advertising,
            mut executor,
            mode_table,
            default_provider,
        } = self;
        // A hibernated child is reachable again only through a lazy resume
        // (#1026): `agent_send` resumes it on its next prompt.
        executor.resumes_hibernated = matches!(config.unknown_session, UnknownSession::Resume(_));
        if executor.finished == FinishedSubagent::Hibernate && !executor.resumes_hibernated {
            return Err(ConfigError::Conflicting(
                "finished_subagents(Hibernate) needs unknown_session(UnknownSession::Resume(..)) \
                 to reach a hibernated sub-agent again"
                    .to_string(),
            ));
        }
        if let Some(why) = mode_table.as_deref().and_then(|table| {
            mode_mismatch(table, &config.mode_ladder, config.modes_preamble.as_deref())
        }) {
            tracing::warn!("Engine::builder: {why}");
        }
        // A poisoned lock still holds a whole catalog: the writer replaces it
        // in one assignment.
        config.agents = agents
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        config.validate()?;
        // The executor's own routes, advertised from here because the
        // registry never holds them: `agent`/`agent_send`, `load_skill`
        // when a skill resolver makes the executor serve it (ADR-0266) and
        // `list_skills` under an overridden description (#1022) — the
        // caller's registry is shared and never written. They beat a
        // registered tool of the same name on the surface, as at dispatch.
        // This `load_skill` instance only yields the spec: the executor's own is
        // private to its spawn, and the schema is deterministic, so the
        // advertised and the validated specs match.
        let routes = executor.route_specs();
        let served_load_skill = routes
            .iter()
            .any(|s| s.name == crate::tool_names::LOAD_SKILL_TOOL);
        if !script
            && !served_load_skill
            && load_skill_points_at_script(&tools.read().unwrap_or_else(PoisonError::into_inner))
        {
            tracing::warn!(
                "Engine::builder: the script tool is off, but the registered load_skill still \
                 points a skill's .rn refs at it — build it with LoadSkillTool::script(false)"
            );
        }
        if executor.session_skills().load_skill_overridden() && !served_load_skill {
            tracing::warn!(
                "Engine::builder: load_skill_description applies to the load_skill the \
                 executor serves (with a skill resolver or session policy); the registered \
                 one keeps its own — build it with LoadSkillTool::with_description"
            );
        }
        // `request_mode` widens along this engine's ladder — an empty one
        // widens nothing, as in core — so its schema names that ladder's
        // targets; off, or with none, it is not advertised and the default
        // preamble stops pointing at it (ADR-0267) — as it stops naming
        // scripts with `script` off (#1029).
        let executor = executor
            .mode_ladder(config.mode_ladder.clone())
            .default_backend(default_provider, config.default_model.clone());
        if config.modes_preamble.as_deref() == Some(mode::describe::modes_preamble().as_str()) {
            config.modes_preamble = Some(mode::describe::modes_preamble_with(
                request_mode.is_some(),
                script,
            ));
        }
        // The engine-global fallback for a session no resolver shapes; the
        // default resolver below snapshots the same surface per session.
        config.tool_specs = build_surface(
            &tools.read().unwrap_or_else(PoisonError::into_inner),
            routes.clone(),
            request_mode.clone(),
            script,
        );
        if config.tool_spec_resolver.is_none() {
            config.tool_spec_resolver = Some(tool_spec_resolver(SurfaceSources {
                tools: tools.clone(),
                advertising: advertising.clone(),
                agent_specs: routes,
                request_mode,
                script,
            }));
        }
        if config.system_prompt_resolver.is_none() {
            config.system_prompt_resolver = Some(system_prompt_mode::resolver(advertising.clone()));
        }
        let holly = Holly::spawn(config);
        let policies = executor.policies();
        let (probes, probed) = tokio::sync::mpsc::unbounded_channel();
        let executor = executor
            .live_agents(agents)
            .discovery(DiscoverySurface {
                advertising: advertising.clone(),
                validation: Default::default(),
            })
            .spawn_on(&holly, probed);
        let persistence = spawn_persistence_subscriber_with_sink(&holly, sink);
        Ok(Engine {
            holly,
            advertising,
            policies,
            probes,
            executor,
            persistence,
        })
    }
}

/// Whether a registered `load_skill` points a skill's `.rn` refs at
/// `script` — with the tool off, one the executor does not shadow runs as
/// is, so a [`crate::skills::LoadSkillTool`] left at its default
/// `script(true)` would name a tool that is not there (#1029).
fn load_skill_points_at_script(tools: &crate::ToolRegistry) -> bool {
    tools
        .get(crate::tool_names::LOAD_SKILL_TOOL)
        .is_some_and(|t| t.points_at_script())
}

/// Why the engine-side mode knobs (`mode_ladder`, `modes_preamble`) disagree
/// with a custom mode table, if they do: the builder defaults them to the
/// built-in modes, and nothing else ties them to a table set afterwards.
fn mode_mismatch(table: &ModeTable, ladder: &[String], preamble: Option<&str>) -> Option<String> {
    if let Some(name) = ladder.iter().find(|name| table.get(name).is_none()) {
        return Some(format!(
            "mode_ladder names `{name}`, which the custom mode_table lacks — set .mode_ladder(..) to match it"
        ));
    }
    let builtin_names = table.names().count() == mode::BUILTIN_LADDER.len()
        && table
            .names()
            .all(|name| mode::BUILTIN_LADDER.contains(&name));
    if !builtin_names && preamble == Some(mode::describe::modes_preamble().as_str()) {
        return Some(
            "modes_preamble is still the built-in modes' text but the custom mode_table has other \
             modes — set .modes_preamble(..) to describe them, or None"
                .to_string(),
        );
    }
    None
}
