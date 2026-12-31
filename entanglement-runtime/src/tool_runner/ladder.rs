//! The interception ladder (ADR-0207 §8's "the mask machinery is deleted" —
//! every route below grades from the session's permission mode instead):
//! [`Intercept::classify`] routes a `ToolExec` by tool name, and
//! [`route_tool_exec`] is the thin dispatcher that hands each route to its
//! handler — [`orchestration`] for the runtime-owned routes (the bookkeeping
//! and discovery ones bypass permission; `agent`/`agent_send` climb the
//! dispatch ladder before launching, ADR-0232) and [`graded`] for the two
//! that dispatch through the ladder outright. Split
//! out of `tool_runner.rs` (issue #451) — the executor loop (`lifecycle.rs`) folds
//! lifecycle events and calls into this module once per `ToolExec`;
//! everything about *which* handler a tool name reaches, and how that
//! handler is launched, lives in this module tree.
//!
//! [`LadderCtx`] bundles the executor's long-lived, cheaply-clonable shared
//! state (constructed once before the loop starts) so a handler takes one
//! reference instead of two dozen positional parameters. Only `spawn_guard`
//! (mutated by `SpawnGuard::try_spawn`) stays outside it, passed explicitly
//! — loop-owned state a handler only synchronously updates, never holds
//! across an `.await`.

mod graded;
mod orchestration;
mod probe;
pub(super) use probe::{serve as serve_probe, ProbeTasks};

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use entanglement_core::{AgentCatalog, Catalog, Holly, SessionId, ToolEnvelope};

use crate::agent_registry::AgentRegistry;
use crate::cancel::CancelRegistry;
use crate::mode::ModeTable;
use crate::plan_files::PlanFileRegistry;
use crate::policy::{GrantStore, PermissionResolver};
use crate::questions::OpenQuestions;
use crate::skills::SessionSkills;
use crate::subagent::SpawnGuard;
use crate::tool_advertising::SharedAdvertisingState;
use crate::tool_names::SCRIPT_TOOL;
use crate::tool_names::{
    AGENT_SEND_TOOL, AGENT_TOOL, ASK_USER_TOOL, LIST_AGENTS_TOOL, LIST_MCP_TOOL, LIST_MODELS_TOOL,
    LIST_SKILLS_TOOL, MCP_TOOLS_TOOL, POLL_TOOL, PROPOSE_PLAN_TOOL,
};
use crate::tools::SharedRegistry;

/// How the executor routes a `ToolExec`. The tool mask (#116, ADR-0038) that
/// used to precede this classification is retired (ADR-0207 §8) — every
/// route below grades from the session's permission mode instead.
///
/// Classification is a **pure function of the tool name** ([`Intercept::classify`]),
/// and the routes are a `match` (mutually exclusive) instead of a fall-through
/// chain of `if tool == X { … }` branches, so a newly added route can't be
/// silently mis-ordered. Adding a tool means adding a variant here and its
/// `match` arm in [`route_tool_exec`] — both checked by the compiler's
/// exhaustiveness rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Intercept {
    /// `agent`: starts a child session (#60/#119/#120; #606, ADR-0161 §1),
    /// bounded by the mode's spawn limits and graded like any tool before it
    /// launches (ADR-0232). Blocks for the answer by default; the parsed
    /// `background` flag picks the non-blocking launch instead — one guard
    /// path, two return shapes.
    Spawn,
    /// `agent_send`: sends a follow-up prompt to a sub-agent already launched
    /// with `agent` — steer a running child, or follow up a finished one
    /// (#609, ADR-0162; ADR-0207 §7 retires the `propose_plan` sponsored
    /// build this once also re-engaged). Graded like `Spawn` (ADR-0232),
    /// then gated by
    /// [`crate::agent_registry::AgentRegistry::begin_send`]'s ownership +
    /// lifecycle check.
    AgentSend,
    /// `poll`: joins a background `bash` job or a launched sub-agent (#605,
    /// ADR-0161 §1-4, replacing `bash_output`/`agent_poll`) — it reads
    /// accumulated job/spawn state, starting no session and touching no host.
    Poll,
    /// `ask_user`: a runtime-owned prompt tool (#90, ADR-0027) that surfaces a
    /// question to the head instead of running against the registry.
    AskUser,
    /// `propose_plan`: the plan agent's finalize step (#141, ADR-0042),
    /// force-parked on the `Ask` path since user approval *is* its semantics.
    ProposePlan,
    /// `list_agents`/`list_models`/`list_skills`/`list_mcp`/`mcp_tools`
    /// (ADR-0226): read-only catalog lookups, starting nothing and touching
    /// no host resource — `mcp_tools` may connect an MCP server, but reading
    /// a catalog grants nothing; every call through `mcp` is still graded.
    /// (`load_skill`, the sixth, takes the `Control` bypass in `dispatch`:
    /// the registry's tool, or the executor's own when a skill resolver is
    /// set — `graded::dispatcher` lays it over the call's snapshot.)
    Discover,
    /// `script`: a sandboxed script tool (#122, ADR-0046) that resolves its own
    /// permission live against the loop's profile snapshot inside the script task.
    Script,
    /// Every other host tool: the generic `Allow | Ask | Deny` dispatch.
    Permission,
}

impl Intercept {
    /// Route an (already-unmasked) tool by name. skutter's `post_tool_use`
    /// skips exactly these routes plus `request_mode` (`hooks::lifecycle`'s
    /// `ROUTE_TOOLS`): a new route here must be added there too.
    pub(super) fn classify(tool: &str) -> Self {
        match tool {
            AGENT_TOOL => Self::Spawn,
            AGENT_SEND_TOOL => Self::AgentSend,
            POLL_TOOL => Self::Poll,
            ASK_USER_TOOL => Self::AskUser,
            PROPOSE_PLAN_TOOL => Self::ProposePlan,
            LIST_AGENTS_TOOL | LIST_MODELS_TOOL | LIST_SKILLS_TOOL | LIST_MCP_TOOL
            | MCP_TOOLS_TOOL => Self::Discover,
            SCRIPT_TOOL => Self::Script,
            _ => Self::Permission,
        }
    }

    /// Whether this route skips the per-tool `Allow | Ask | Deny` decision.
    /// The poll/prompt/plan/discover routes touch no host resource, so
    /// permission does not apply (`propose_plan` grades only its own `plan`
    /// class); the spawning routes climb the dispatch ladder before launching
    /// (ADR-0232); `Script` resolves permission itself inside the script task;
    /// the generic `Permission` route *is* the permission decision.
    pub(super) fn bypasses_permission(self) -> bool {
        matches!(
            self,
            Self::Poll | Self::AskUser | Self::ProposePlan | Self::Discover
        )
    }
}

/// The executor's long-lived, cheaply-clonable shared state (issue #451):
/// built once, right before the loop starts, from exactly the parameters/
/// loop-locals [`route_tool_exec`]'s handlers already cloned per call — this
/// is the same cloning, just off a struct field instead of a bare loop-local
/// variable. Owned (not `&'a` borrows) so a `LadderCtx` needs no lifetime
/// parameter and outlives every detached task the ladder spawns.
pub(super) struct LadderCtx {
    pub holly: Holly,
    pub registry: AgentRegistry,
    pub retained: crate::retained_output::RetainedOutputRegistry,
    pub jobs: crate::jobs::JobRegistry,
    pub scripts: crate::script_ops::ScriptRegistry,
    pub pending: crate::pending::PendingDecisions,
    pub open_questions: OpenQuestions,
    pub resolver: Arc<dyn PermissionResolver>,
    pub agents: Arc<RwLock<AgentCatalog>>,
    pub perm_modes: Arc<Mutex<HashMap<SessionId, String>>>,
    pub mode_table: Arc<ModeTable>,
    /// Whether `request_mode` is served, and the ladder it widens along
    /// (ADR-0267).
    pub request_mode: bool,
    pub mode_ladder: Arc<[String]>,
    /// Whether `script` is served (#1029): off, a call is an unknown tool
    /// and discovery mentions no script.
    pub script: bool,
    pub plan_files: Arc<PlanFileRegistry>,
    pub plan_root: std::path::PathBuf,
    pub cancels: CancelRegistry,
    pub tools: SharedRegistry,
    pub skills: SessionSkills,
    /// The executor's own `load_skill` when a skill resolver is set
    /// (ADR-0266), built once per spawn and laid over every call's registry
    /// snapshot.
    pub served_load_skill: Option<Arc<dyn crate::tools::Tool>>,
    pub mcp_scopes: Option<Arc<crate::mcp::McpScopes>>,
    pub advertising: SharedAdvertisingState,
    /// The project root path arguments grade relative to (ADR-0125).
    pub grading_root: Option<std::path::PathBuf>,
    pub grants: Arc<dyn GrantStore>,
    pub active_skill: Arc<Mutex<std::collections::HashSet<SessionId>>>,
    pub validation: Arc<crate::arg_validate::LoopBreaker>,
    pub denials: Arc<crate::run_limits::DenialTracker>,
    pub attendance: crate::attendance::Attendance,
    /// The active provider/model catalog (#560 P12, ADR-0207 §12): read by
    /// `list_models` and by `agent`'s `model` parameter validation. `None` — every lean/test wrapper with no
    /// catalog wired — degrades both to "no catalog configured" rather than
    /// panicking.
    pub catalog: Option<Arc<RwLock<Catalog>>>,
    /// Each session's workdir as its latest `ToolExec` carried it (#764).
    pub workdirs: crate::path_grading::SessionWorkdirs,
    /// The credentialed-`http()` gate (ADR-0227).
    pub http_gate: Arc<crate::http_gate::HttpGate>,
    /// `script.trusted` folders and skill dirs (ADR-0228), canonical.
    pub trust: Arc<crate::script_trust::Trust>,
    /// Host script namespaces (ADR-0249): only read by the `script` arm.
    pub host_namespaces: Vec<crate::host_ns::HostNamespace>,
    /// The embedder binding sets (#1021): the `script` arm binds a
    /// session's selection, `list_skills` lists it.
    pub binding_sets: crate::binding_set::BindingSets,
    /// Each session's policy snapshot (#1045): its script limits are read
    /// here; its skills and MCP scope through `skills` and `mcp_scopes`.
    pub policies: crate::session_policy::SessionPolicies,
    /// The script-library prelude and parse cache (ADR-0271).
    pub libraries: crate::script_library::Libraries,
    /// Foreground script calls a hibernate or restart cut off (#1019):
    /// answered with an error when re-offered, never run again.
    pub interrupted: crate::script::Interrupted,
    /// What a finished sub-agent becomes (#1026).
    pub finish: crate::subagent::Finisher,
}

impl LadderCtx {
    /// The provider catalog as it is at this call (#1030). A poisoned lock
    /// still holds a whole catalog: the writer swaps it in one assignment.
    pub(super) fn catalog_snapshot(&self) -> Option<std::sync::RwLockReadGuard<'_, Catalog>> {
        let catalog = self.catalog.as_ref()?;
        Some(
            catalog
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// The module roots the claimed bindings ([`crate::script::Claims`]),
    /// the binding sets and the host namespaces own: a script library of
    /// one of these names is left out (ADR-0271).
    pub(super) fn taken_roots(
        &self,
        claims: &crate::script::Claims,
    ) -> std::collections::BTreeSet<String> {
        let mut roots = claims.roots().clone();
        roots.extend(self.binding_sets.roots());
        roots
    }

    /// The binding sets under `policy`: its choice, else the defaults.
    pub(super) fn binding_sets(
        &self,
        policy: &crate::session_policy::SessionPolicy,
    ) -> Vec<Arc<crate::binding_set::BindingSet>> {
        self.binding_sets.select(policy.binding_sets.as_deref())
    }

    /// The script libraries under `policy` (ADR-0271): the prelude plus
    /// its own, less a name in `taken` ([`Self::taken_roots`]) — what a
    /// launch compiles in and `list_skills` lists alike.
    pub(super) fn script_libraries(
        &self,
        policy: &crate::session_policy::SessionPolicy,
        taken: &std::collections::BTreeSet<String>,
    ) -> Vec<crate::script_library::Library> {
        self.libraries.resolve(&policy.script_libraries, taken)
    }

    /// The eager hand-over on a successor's `SessionStarted` (ADR-0231,
    /// ADR-0238): every retired ancestor's jobs, scripts, retained outputs
    /// and detached cards move to `session` — the whole chain back, not one
    /// hop, so a fold that missed a middle link still reaches the oldest
    /// (ADR-0242).
    pub(super) fn adopt_lineage(&self, session: &SessionId) {
        let holly = &self.holly;
        let ancestors = holly.predecessors_of(session);
        for p in &ancestors {
            self.jobs.reassign_owner(p, session);
            self.scripts.reassign_owner(p, session);
            self.retained.reassign_owner(p, session);
        }
        self.pending.reassign_detached(&ancestors, session, |_, p| {
            crate::pending::announce(holly, p)
        });
    }
}

/// Dispatch one `ToolExec` per its [`Intercept`] route. `spawn_guard` is the
/// executor loop's own mutable state — see the module doc for why it stays
/// outside [`LadderCtx`].
#[allow(clippy::too_many_arguments)]
pub(super) async fn route_tool_exec(
    ctx: &LadderCtx,
    spawn_guard: &mut SpawnGuard,
    route: Intercept,
    // The call exactly as the model emitted it, when core unwrapped an
    // `mcp` envelope (ADR-0226). Only the `Permission` route's schema
    // validation needs it (`graded::permission`'s duplicate-key re-scan) —
    // every other route ignores it, same as `tool`/`input` themselves are
    // ignored by routes that never dispatch a call.
    envelope: Option<ToolEnvelope>,
    session: SessionId,
    // The `ToolExec`'s own seq: the file-tool routes carry it into their
    // call task for per-write backups (ADR-0212).
    seq: u64,
    request_id: String,
    tool: String,
    input: String,
) {
    match route {
        Intercept::Spawn => {
            orchestration::spawn(ctx, spawn_guard, session, request_id, input).await;
        }
        Intercept::AgentSend => {
            orchestration::agent_send(ctx, spawn_guard, session, request_id, input).await;
        }
        Intercept::Poll => {
            orchestration::poll(ctx, session, request_id, input).await;
        }
        Intercept::AskUser => {
            orchestration::ask_user(ctx, spawn_guard, session, request_id, input).await;
        }
        Intercept::ProposePlan => {
            orchestration::propose_plan(ctx, spawn_guard, session, request_id, input).await;
        }
        Intercept::Discover => {
            orchestration::discover(ctx, tool, session, request_id, input).await;
        }
        Intercept::Script => {
            graded::script(ctx, spawn_guard, session, seq, request_id, input).await;
        }
        Intercept::Permission => {
            graded::permission(
                ctx,
                spawn_guard,
                tool,
                envelope,
                session,
                seq,
                request_id,
                input,
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_names::SCRIPT_TOOL;
    use crate::tool_names::{
        AGENT_SEND_TOOL, AGENT_TOOL, ASK_USER_TOOL, DISCOVERY_TOOLS, LOAD_SKILL_TOOL, MCP_TOOL,
        POLL_TOOL, PROPOSE_PLAN_TOOL,
    };

    #[test]
    fn classify_maps_each_orchestration_tool_to_its_route() {
        assert_eq!(Intercept::classify(AGENT_TOOL), Intercept::Spawn);
        assert_eq!(Intercept::classify(AGENT_SEND_TOOL), Intercept::AgentSend);
        assert_eq!(Intercept::classify(POLL_TOOL), Intercept::Poll);
        assert_eq!(Intercept::classify(ASK_USER_TOOL), Intercept::AskUser);
        assert_eq!(
            Intercept::classify(PROPOSE_PLAN_TOOL),
            Intercept::ProposePlan
        );
        for tool in DISCOVERY_TOOLS.iter().filter(|t| **t != LOAD_SKILL_TOOL) {
            assert_eq!(Intercept::classify(tool), Intercept::Discover, "{tool}");
        }
        assert_eq!(Intercept::classify(SCRIPT_TOOL), Intercept::Script);
    }

    #[test]
    fn classify_routes_every_other_tool_to_permission() {
        // Host-registry tools and runtime state tools take the generic path.
        for tool in [
            "read",
            "write",
            "edit",
            "bash",
            crate::tool_names::UPDATE_TASKS_TOOL,
            // A registry tool (Control bypass in `dispatch`), and the envelope
            // core declined to unwrap (declined there as malformed).
            LOAD_SKILL_TOOL,
            MCP_TOOL,
            "",
        ] {
            assert_eq!(
                Intercept::classify(tool),
                Intercept::Permission,
                "`{tool}` should fall through to the permission dispatch"
            );
        }
    }

    #[test]
    fn only_bookkeeping_routes_bypass_permission() {
        // The poll/prompt/plan routes touch no host resource; spawning is
        // graded (ADR-0232); `script` resolves permission itself and the
        // generic path *is* the decision.
        assert!(!Intercept::Spawn.bypasses_permission());
        assert!(!Intercept::AgentSend.bypasses_permission());
        assert!(Intercept::Poll.bypasses_permission());
        assert!(Intercept::AskUser.bypasses_permission());
        assert!(Intercept::ProposePlan.bypasses_permission());
        assert!(Intercept::Discover.bypasses_permission());
        assert!(!Intercept::Script.bypasses_permission());
        assert!(!Intercept::Permission.bypasses_permission());
    }
}
