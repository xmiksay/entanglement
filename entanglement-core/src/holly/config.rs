//! Engine configuration: the immutable inputs an embedder hands
//! [`Holly::spawn`][super::Holly::spawn]. Kept separate from the supervisor
//! loop so the config surface reads on its own; the agent catalog lives in
//! `agent_catalog.rs`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::protocol::{Agent, FileRevertReport, ModelChoice, SessionId};
use entanglement_provider::{
    AuxLlmResolver, EchoLlm, GenerationParams, GenerationResolver, Llm, LlmFactory, ModelPricing,
    ModelResolver, ToolSpec,
};

use super::{AgentCatalog, UnknownSession, WirePolicy, DEFAULT_AGENT};

/// Resolves the base tool schemas advertised to the model for a specific
/// session (#308). Its output **replaces** the engine-global
/// [`EngineConfig::tool_specs`][EngineConfig::tool_specs] for that session.
/// Nothing downstream filters the result — the session's permission mode
/// is dispatch-only — so this resolver is the single seam
/// that shapes a session's base advertised surface. Consulted
/// fresh at every turn build, so an embedder that mutates its backing store —
/// e.g. a per-user MCP-server set — sees the change on the *next* turn without
/// respawning the engine. The `Fn` is intentionally sync: an embedder keeps a
/// snapshot cache (`Arc<RwLock<HashMap<SessionId, Vec<ToolSpec>>>>`) hydrated
/// from its store rather than doing I/O on the turn path.
///
/// The second argument is the model the session is bound to at this round
/// ([`SessionModel`]). WHY: a resolver that pins per-session facts from the
/// session's model must
/// pin them at the first resolution itself — learning the model from a
/// broadcast event races the first round and changes the tools array between
/// rounds 1 and 2, a full prompt-cache miss. Within one round core resolves
/// the tool specs **before** the system prompt, so a `SystemPromptResolver`
/// may read whatever this resolver pinned.
pub type ToolSpecResolver =
    Arc<dyn Fn(&SessionId, SessionModel<'_>) -> Vec<ToolSpec> + Send + Sync>;

/// The model a session is bound to when a round resolves its tool specs.
/// Both halves are `None` until something rebinds the session (an agent's
/// model pin at start, `SetModel`, a resumed session's replayed binding) —
/// i.e. `None` means "the engine's startup default backend", which only the
/// embedder knows by name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionModel<'a> {
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
}

/// Resolves the system prompt for a specific session's turn (#310). Its output
/// **overrides** the active agent's
/// [`system_prompt`][Agent::system_prompt] for that turn; returning
/// `None` falls back to the agent's own prompt. Consulted fresh at every turn
/// build, so an embedder whose prompt is user-editable content — a site serving
/// its prompt from a CMS page — picks up an edit on the *next* turn without
/// respawning the engine (which would also tear down live sessions). The
/// resolver receives the running session's own [`SessionId`] + resolved agent,
/// so per-agent prompts (researcher / page-writer sub-agents) keep working and
/// an embedder can key off the root session for tenant context. The `Fn` is
/// intentionally sync: an embedder keeps a snapshot cache
/// (`Arc<RwLock<HashMap<SessionId, String>>>`) hydrated from its store rather
/// than doing I/O on the turn path — same guidance as [`ToolSpecResolver`].
pub type SystemPromptResolver = Arc<dyn Fn(&SessionId, &Agent) -> Option<String> + Send + Sync>;

/// Engine configuration: how to build per-session LLMs, which host tools to
/// advertise to the model, and the named agents sessions can switch
/// between.
///
/// Core advertises tool *schemas* ([`tool_specs`][Self::tool_specs]) but no
/// longer holds executable tools — the runtime owns execution and answers
/// [`OutEvent::ToolExec`][crate::protocol::OutEvent::ToolExec] with
/// [`InMsg::ToolResult`][crate::protocol::InMsg::ToolResult] (ADR-0006/0010).
#[derive(Clone)]
pub struct EngineConfig {
    pub llm_factory: LlmFactory,
    pub tool_specs: Vec<ToolSpec>,
    pub agents: AgentCatalog,
    /// Per-session override for the advertised base tool schemas (#308,
    /// ADR-0076). When set, it is consulted at every turn build and its output
    /// **replaces** the engine-global [`tool_specs`][Self::tool_specs] for that
    /// session. Its output is advertised as-is (the session's permission mode
    /// enforces at dispatch, never here), so a resolver that
    /// must keep a tool off one tenant's wire has to omit it — denying it will
    /// not.
    /// This is the seam a multi-tenant embedder needs: one `Holly`
    /// advertising a different tool surface per user (their per-user MCP-server
    /// tools, a site's `enabled_mcp_server_ids` restriction) without one engine
    /// per user. `None` (the default) keeps the engine-global `tool_specs` for
    /// every session. See [`ToolSpecResolver`] for the snapshot-cache pattern.
    pub tool_spec_resolver: Option<ToolSpecResolver>,
    /// Per-turn override for the active agent's system prompt (#310,
    /// ADR-0078). When set, it is consulted at every turn build; a `Some(prompt)`
    /// return **replaces** the agent's
    /// [`system_prompt`][Agent::system_prompt] for that turn, `None` falls
    /// back to it. This is the seam an embedder needs when the prompt is
    /// user-editable content — a site serving its prompt from a CMS page — so an
    /// edit lands on the *next* turn without respawning the engine (which would
    /// tear down every live session). The resolver sees the running session's own
    /// [`SessionId`] + resolved agent, so per-agent sub-agent prompts keep
    /// working and an embedder can key off the root session for tenant context.
    /// `None` (the default) keeps the agent's static prompt for every turn. See
    /// [`SystemPromptResolver`] for the snapshot-cache pattern.
    pub system_prompt_resolver: Option<SystemPromptResolver>,
    /// Static system-prompt text describing what permission modes exist
    /// (ADR-0207 §9), supplied by the runtime — core owns no mode table, so it
    /// authors no such text itself. Appended to the resolved system prompt on
    /// every turn ([`resolve_system_prompt`][crate::session::round_inputs::resolve_system_prompt]).
    /// Deliberately **not** per-session/per-turn like
    /// [`system_prompt_resolver`][Self::system_prompt_resolver]: it is
    /// identical for every session, so it stays in the provider's cached
    /// prefix — the *current* mode is a separate message appended fresh to
    /// every request instead ([`InMsg::SetMode`][crate::protocol::InMsg::SetMode],
    /// see `session::mode::mode_notice`), which is what keeps a mode switch
    /// cache-free. `None` (the default) appends nothing.
    pub modes_preamble: Option<String>,
    /// The engine's default `(provider, model)` (#1120): what a fresh
    /// session with no model choice of its own — no `Spawn.model`, an agent
    /// naming no model, not a compaction successor or fork — runs on. With a
    /// [`model_resolver`][Self::model_resolver] the supervisor resolves it
    /// **at the session's start**, exactly like a `Spawn.model` (#725): it
    /// follows a live catalog swap behind the resolver, is announced on
    /// `SessionStarted.model` plus a `ModelChanged`, and a failure refuses
    /// the spawn (a lazy root included) rather than run on the build-time
    /// [`llm_factory`][Self::llm_factory] the caller may have meant to
    /// retire. Without a resolver it only names what `llm_factory` runs, for
    /// pricing (#192). `None` (the default, the `EchoLlm` stub) keeps every
    /// such session on `llm_factory`, unbound.
    pub default_model: Option<ModelChoice>,
    /// The active model's context window in tokens (#178), from the provider
    /// catalog. Each session derives its history token budget from this (see
    /// [`Context::with_window`][crate::context::Context::with_window]) so the
    /// engine compacts/refuses against the *real* window instead of a fixed
    /// Anthropic-shaped ceiling. `None` (unknown model / `EchoLlm`) falls back to
    /// [`CONTEXT_LIMIT_TOKENS`][crate::context::CONTEXT_LIMIT_TOKENS].
    pub context_window: Option<usize>,
    /// Resolved generation knobs for the active model (#191), supplied by the
    /// runtime from the catalog [`ModelEntry`][entanglement_provider::ModelEntry]'s
    /// capability metadata (temperature/max-output/thinking). Core threads it onto
    /// every [`LlmRequest`][entanglement_provider::LlmRequest] so the previously
    /// write-only catalog flags actually reach the provider. `None` (echo / a model
    /// absent from the catalog) sends no knobs — the backend's own defaults win.
    pub generation: Option<GenerationParams>,
    /// Per-model USD pricing keyed by catalog model id (#192), supplied by the
    /// runtime from the provider catalog. The engine multiplies a turn's reported
    /// [`Usage`][entanglement_provider::Usage] by the entry for the effective
    /// model to fill [`OutEvent::Usage`][crate::protocol::OutEvent::Usage]'s
    /// `cost_usd`; a model absent from the map yields `None` (unknown cost).
    pub pricing: HashMap<String, ModelPricing>,
    /// Re-resolves a `(provider, model)` pair against the catalog for a live
    /// model/provider switch (#218) — the seam that lets a running session swap
    /// its [`Session::llm`][crate::session::Session] without restarting the
    /// engine. Supplied by the runtime capturing the provider catalog + the
    /// per-endpoint HTTP client (already warm, #217). `None` (the `EchoLlm`
    /// default, or an embedder that doesn't wire it) makes an
    /// [`InMsg::SetModel`][crate::protocol::InMsg::SetModel] a no-op that surfaces
    /// an [`OutEvent::Error`][crate::protocol::OutEvent::Error].
    pub model_resolver: Option<ModelResolver>,
    /// Resolves a named agent's **persisted** generation override (#374,
    /// ADR-0094), applied at session start with the same
    /// precedence as the model pin: per-session memory
    /// ([`Session::generation_by_agent`][crate::session::Session]) wins, then this
    /// resolver's persisted value, then the current binding (an agent with
    /// neither leaves generation untouched — no spurious
    /// [`OutEvent::GenerationChanged`][crate::protocol::OutEvent::GenerationChanged]).
    /// Supplied by the runtime wrapping its `AgentGenerationStore`. `None` (the
    /// default) means no agent carries a persisted override.
    pub generation_resolver: Option<GenerationResolver>,
    /// Resolves a **side-transformation purpose** to the provider/model pinned
    /// for it (Issue 5), so an out-of-band call can run on a cheaper/faster
    /// backend than the session's own. Consulted today by session compaction
    /// (both the `"compact"` oneshot op and the auto-summarize overflow path)
    /// under the [`AUX_PURPOSE_SUMMARIZE`] key.
    ///
    /// Core stays policy-free: it knows only the purpose *string* and calls the
    /// runtime's closure, which owns the managed `aux-models.yml` pin and the
    /// catalog lookup. `None` — the default, an unset pin, or a pin the catalog
    /// no longer knows — falls back to the session's own `llm`/`model`/
    /// `generation`, i.e. byte-identical to the pre-Issue-5 behavior.
    pub aux_llm_resolver: Option<AuxLlmResolver>,
    /// How long a turn may sit parked on unresolved tool calls before the engine
    /// **re-offers** the pending batch — re-emitting each pending `ToolExec` with
    /// the same `request_id` and a fresh `seq` (#274). `OutEvent::ToolExec` rides
    /// the lossy outbound broadcast, so an in-process executor that falls behind
    /// (`RecvError::Lagged`) can drop an offer and strand the parked turn until a
    /// restart/resume; after this much *silence* (no `ToolResult` arriving) the
    /// executor gets another chance to run it. Sound only because the runtime
    /// executor dedupes by `request_id` — a re-offer to a still-in-flight call is
    /// a no-op there, not a double-run
    /// ([ADR-0071](../../docs/adr/archive/0071-parked-turn-reoffer-timer.md)). `None`
    /// disables the timer (a turn parks indefinitely). Default: 60s.
    pub reoffer_interval: Option<Duration>,
    /// Cap on the inner LLM→tool loop within a single turn (#177): the maximum
    /// number of LLM round-trips (each possibly fanning out into tool calls)
    /// before a runaway turn is halted with an `Error`. The counter resets per
    /// prompt, so a legitimate long session (many prompts) is never capped —
    /// only a single wedged turn. User-configurable; default 200.
    pub max_turns: usize,
    /// Cap on consecutive *ambiguous*-stop retries within one LLM→tool loop
    /// stretch (ADR-0118): when a round ends with empty tool_calls and a
    /// stop_reason that isn't a confident `EndTurn`/`MaxTokens`/`StopSequence`
    /// (bare `None`, `Other`, or a contradictory `ToolUse`-with-no-calls —
    /// seen from providers like Ollama that close the stream without a
    /// `finish_reason`), the engine injects a short nudge and re-requests
    /// instead of silently ending the turn. Reset to 0 by any round with a
    /// confident outcome, so only a persistently confused model exhausts it.
    /// Separate from `max_turns`, the hard backstop on total round-trips.
    /// Default: 2.
    pub max_ambiguous_stop_retries: usize,
    /// Auto-hibernate a **settled** root session (and its spawn sub-tree) after
    /// this long with no activity (#363). Judged per root, strictly: every
    /// member of the sub-tree must be settled — `Session::turn.is_none()`, i.e.
    /// not mid-stream and not parked on a tool/approval/question result — a
    /// live turn or a single parked child pins the whole tree live no matter how
    /// long its siblings have been idle. The supervisor sweeps on a coarse
    /// interval (`max(idle_ttl / 4, 30s)`) rather than a per-session timer, and
    /// hibernates through the same [`InMsg::HibernateSession`][crate::protocol::InMsg::HibernateSession]
    /// path as a manual eviction — emitting the same [`OutEvent::SessionHibernated`][crate::protocol::OutEvent::SessionHibernated],
    /// resumable exactly like a manual hibernate
    /// ([ADR-0090](../../docs/adr/archive/0090-idle-ttl-auto-hibernation.md)). `None`
    /// (the default) disables the sweep entirely — eviction stays
    /// embedder-driven via [`Holly::hibernate`][crate::Holly::hibernate], the
    /// stance [ADR-0077](../../docs/adr/archive/0077-session-hibernation-evictable-resumable.md)
    /// originally left open.
    pub idle_ttl: Option<Duration>,
    /// Try an LLM-generated summary before falling back to placeholder pruning
    /// when a turn's context overflows the model's budget (#398, ADR-0103).
    /// `true` (default): `session/turn.rs` asks the model to summarize the
    /// oldest history and **forks a successor session** seeded with that
    /// summary plus the kept tail, retiring the source unchanged — the same
    /// copy-on-write shape the manual `/compact` has always had (ADR-0101),
    /// made universal by [ADR-0205](../../docs/adr/archive/0205-every-compaction-forks-a-successor-session.md).
    /// It falls through to the prune-only fork (a successor seeded from the
    /// pruned transcript) when the attempt's own guard trips (an oversized
    /// transcript/tail, an LLM error, or a truncated summary) or the result
    /// still doesn't fit. `false` restores the pre-#398 prune-only behavior
    /// unconditionally — no extra paid round-trip on overflow.
    pub auto_compact: bool,
    /// What a routable message addressed to a session with no live task does
    /// ([ADR-0210](../../docs/adr/archive/0210-unknown-session-policy.md)): spawn a
    /// blank root (the default — every in-tree single-user head), or resume it
    /// through the embedder's [`SessionLoader`][super::SessionLoader].
    pub unknown_session: UnknownSession,
    /// The mode names ordered narrowest → widest (#763, ADR-0218): clamps an
    /// [`Agent::default_mode`] hint to `DEFAULT_MODE` for a root and to the
    /// parent's mode for a child, and validates `InMsg::Spawn.mode`. A pair
    /// not both on the ladder (the empty default included) is incomparable,
    /// so the session falls back to `DEFAULT_MODE`/its parent's mode — never
    /// wider by construction.
    pub mode_ladder: Vec<String>,
    /// Performs an [`InMsg::RevertFiles`][crate::protocol::InMsg::RevertFiles]
    /// (#731, ADR-0212): restores the files a session's tracked edits touched
    /// after a turn, from the embedder's per-write backups (`skutter`'s). Core
    /// does no file I/O, so this is the embedder's seam; the session only calls it when it
    /// applies the request (idle, never mid-turn) and never on replay. `None`
    /// (the default) answers every `RevertFiles` with a recoverable `Error`.
    pub file_reverter: Option<FileReverter>,
    /// Validates a session working directory (#764, ADR-0224) — an
    /// [`InMsg::SetWorkdir`][crate::protocol::InMsg::SetWorkdir] `dir` or an
    /// `InMsg::Spawn.workdir`. Core does no file I/O, so the canonicalize /
    /// is-a-directory / containment / escape-root-grant checks are the
    /// runtime's; called by the supervisor on arrival, never on replay.
    /// `None` (the default) refuses every workdir change.
    pub workdir_resolver: Option<WorkdirResolver>,
    /// Which `InMsg` variants [`Holly::send_from_wire`][super::Holly::send_from_wire]
    /// admits (#937). The default is the built-in allowlist; an embedder that
    /// authenticates and gates a trusted-only frame in its own head admits it
    /// with [`WirePolicy::allow`].
    pub wire_policy: WirePolicy,
}

/// The [`EngineConfig::workdir_resolver`] seam: `(current, dir, approve)` →
/// the validated absolute directory, or a message for an `OutEvent::Error`.
/// `current` is the session's (or, for a spawn, its parent's) workdir that a
/// relative `dir` resolves against — `None` means the project root; `approve`
/// is the escape-root approval a trusted head sent with it (ADR-0109).
pub type WorkdirResolver = Arc<
    dyn Fn(Option<&str>, &str, Option<crate::protocol::ApprovalScope>) -> Result<String, String>
        + Send
        + Sync,
>;

/// The [`EngineConfig::file_reverter`] seam: `(session, to_turn)` →
/// the revert's outcome, or a message for an `OutEvent::Error` when the
/// revert could not run at all (no session log, no backup store). Async
/// because the runtime's implementation touches the disk.
pub type FileReverter = Arc<
    dyn Fn(
            SessionId,
            Option<u32>,
        ) -> futures::future::BoxFuture<'static, Result<FileRevertReport, String>>
        + Send
        + Sync,
>;

impl EngineConfig {
    /// Fail if the config can't back a running engine — currently, the agent
    /// catalog missing the required `general` agent. Lets an embedder reject a
    /// bad config up front instead of relying on the supervisor's fallback.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.agents.validate()
    }

    /// The default model's id, the pricing fallback of an unbound session.
    pub(crate) fn default_model_id(&self) -> Option<&str> {
        self.default_model.as_ref().map(|c| c.model.as_str())
    }

    /// The default a fresh session under `agent` resolves at start (#1120):
    /// `None` when the agent names a model of its own (a pin, or a
    /// model-only profile's request-level model) or the engine has no
    /// default or no resolver to resolve it through.
    pub(crate) fn default_choice_for(&self, agent: &Agent) -> Option<&ModelChoice> {
        match (&agent.model, &self.model_resolver) {
            (None, Some(_)) => self.default_model.as_ref(),
            _ => None,
        }
    }
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            llm_factory: Arc::new(|| Box::new(EchoLlm) as Box<dyn Llm>),
            tool_specs: Vec::new(),
            agents: AgentCatalog::new(),
            tool_spec_resolver: None,
            system_prompt_resolver: None,
            modes_preamble: None,
            default_model: None,
            context_window: None,
            generation: None,
            pricing: HashMap::new(),
            model_resolver: None,
            generation_resolver: None,
            aux_llm_resolver: None,
            reoffer_interval: Some(Duration::from_secs(60)),
            max_turns: 200,
            max_ambiguous_stop_retries: 2,
            idle_ttl: None,
            auto_compact: true,
            unknown_session: UnknownSession::default(),
            mode_ladder: Vec::new(),
            file_reverter: None,
            workdir_resolver: None,
            wire_policy: WirePolicy::default(),
        }
    }
}

/// A malformed [`EngineConfig`]/[`AgentCatalog`] the engine can't run with.
/// Surfaced by [`EngineConfig::validate`]/[`AgentCatalog::validate`] so an
/// embedder gets a clean error instead of a panicking supervisor task.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    /// The catalog lacks the `general` agent every new session starts under.
    #[error("agent catalog is missing the required `{DEFAULT_AGENT}` agent")]
    MissingDefaultAgent,
    /// [`WirePolicy::allow`] named no trusted-only `InMsg` kind (an unknown
    /// tag, one the default already admits, or the internal `resume`).
    #[error("`{0}` is not a trusted-only InMsg kind a wire policy can admit")]
    NotWireAdmittable(String),
    /// Two settings of an embedder's builder contradict each other — e.g.
    /// the runtime's script tool turned off while script bindings are
    /// configured (#1029). The text names both.
    #[error("conflicting engine configuration: {0}")]
    Conflicting(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use entanglement_provider::ResolvedModel;

    fn agent(provider: Option<&str>, model: Option<&str>) -> Agent {
        let mut a = AgentCatalog::new().resolve(DEFAULT_AGENT);
        a.provider = provider.map(str::to_string);
        a.model = model.map(str::to_string);
        a
    }

    fn with_default(resolver: bool) -> EngineConfig {
        let resolver: Option<ModelResolver> = resolver.then(|| {
            Arc::new(
                |_: Option<&_>, _: &str, _: &str| -> Result<ResolvedModel, String> {
                    Err("unused".into())
                },
            ) as ModelResolver
        });
        EngineConfig {
            default_model: Some(ModelChoice::new("p", "m")),
            model_resolver: resolver,
            ..EngineConfig::default()
        }
    }

    #[test]
    fn an_agent_naming_no_model_takes_the_resolvable_default() {
        let cfg = with_default(true);
        assert_eq!(
            cfg.default_choice_for(&agent(None, None)),
            Some(&ModelChoice::new("p", "m"))
        );
        assert_eq!(cfg.default_model_id(), Some("m"));
    }

    #[test]
    fn an_agent_with_its_own_model_keeps_it() {
        let cfg = with_default(true);
        // A pin resolves on its own at start; a model-only profile keeps its
        // request-level model on the default backend.
        assert_eq!(cfg.default_choice_for(&agent(Some("q"), Some("n"))), None);
        assert_eq!(cfg.default_choice_for(&agent(None, Some("n"))), None);
    }

    #[test]
    fn no_resolver_or_no_default_resolves_nothing() {
        // Without a resolver the default only names what `llm_factory` runs.
        assert_eq!(
            with_default(false).default_choice_for(&agent(None, None)),
            None
        );
        let cfg = EngineConfig::default();
        assert_eq!(cfg.default_choice_for(&agent(None, None)), None);
        assert_eq!(cfg.default_model_id(), None);
    }
}
