//! [`InMsg`] routing (`session`) and trust classification (`wire_allowed`).

use crate::protocol::{InMsg, SessionId};

impl InMsg {
    /// The session this message targets, or `None` for a supervisor-global query
    /// that names no session — [`ListSessions`][InMsg::ListSessions],
    /// [`ListQuestions`][InMsg::ListQuestions] (#515),
    /// [`ListOperations`][InMsg::ListOperations] (#607) and
    /// [`ListPending`][InMsg::ListPending] (#726; all three carry an optional
    /// `session`/`root` that is a result *filter*, not a routing target — a `None`
    /// filter spans every session). Every other variant carries one.
    pub fn session(&self) -> Option<&SessionId> {
        match self {
            InMsg::Prompt { session, .. }
            | InMsg::Approve { session, .. }
            | InMsg::Reject { session, .. }
            | InMsg::ToolResult { session, .. }
            | InMsg::AnswerQuestion { session, .. }
            | InMsg::Stop { session }
            | InMsg::CloseSession { session }
            | InMsg::HibernateSession { session }
            | InMsg::SetMode { session, .. }
            | InMsg::SetModel { session, .. }
            | InMsg::SetGeneration { session, .. }
            | InMsg::SetSessionMeta { session, .. }
            | InMsg::Oneshot { session, .. }
            | InMsg::Compact { session, .. }
            | InMsg::RevertFiles { session, .. }
            | InMsg::ForkSession { session, .. }
            | InMsg::SetWorkdir { session, .. }
            | InMsg::Spawn { session, .. }
            | InMsg::Resume { session, .. } => Some(session),
            InMsg::ListSessions { .. }
            | InMsg::ListQuestions { .. }
            | InMsg::ListOperations { .. }
            | InMsg::ListPending { .. } => None,
        }
    }

    /// Whether this variant may originate from an **untrusted wire head** (#155)
    /// under the default [`WirePolicy`][crate::WirePolicy]; an embedder admits
    /// further trusted-only variants with
    /// [`WirePolicy::allow`][crate::WirePolicy::allow] (#937).
    ///
    /// The trusted/untrusted frame split. A head deserializing attacker-adjacent
    /// bytes (stdio `pipe`, WebSocket `serve`) forwards only the allowlisted
    /// frames below. Everything else is **runtime-authored in process** (or an
    /// engine-privileged control), never wire-forgeable:
    ///
    /// - [`ToolResult`][InMsg::ToolResult] resolves a parked turn matched on
    ///   `request_id` alone — a forged one bypasses execution *and* permission;
    /// - [`Spawn`][InMsg::Spawn] mints a child session bypassing the tool path's
    ///   `spawn_refusal` gate;
    /// - [`Resume`][InMsg::Resume] is internal (`#[serde(skip)]`, never on wire);
    /// - [`HibernateSession`][InMsg::HibernateSession] is an embedder memory-eviction
    ///   control (#318) — a wire head must not be able to evict another session's
    ///   in-memory state;
    /// - [`SetMode`][InMsg::SetMode] (ADR-0207): a mode *is* the session's
    ///   authority — unlike the agent, which is identity fixed at session
    ///   start and carries no live switch message at all (ADR-0207 §9). A
    ///   wire-forged `SetMode` would let an unauthenticated head widen its own
    ///   permission posture (e.g. `research` → `build`), so it is
    ///   trusted-only by default; the analogous widening the model itself may
    ///   request is the graded `request_mode` tool, not this frame. A head
    ///   that checks who may switch to which mode admits it (#937).
    /// - [`RevertFiles`][InMsg::RevertFiles] (#731, ADR-0212): it rewrites and
    ///   deletes files on disk from the session's backups — an
    ///   unauthenticated wire frame must not be able to roll back the user's
    ///   working tree.
    /// - [`ForkSession`][InMsg::ForkSession] (#786, ADR-0223): it mints a
    ///   session, exactly as `Spawn` does — session creation stays a
    ///   trusted head's call.
    /// - [`SetWorkdir`][InMsg::SetWorkdir] (#764, ADR-0224): its `approve`
    ///   records an escape-root grant (ADR-0109), which only the user's own
    ///   trusted head may give.
    /// - [`Compact`][InMsg::Compact] (#1047, ADR-0274): its `system_prompt`
    ///   replaces the successor's whole instruction set — a wire head keeps
    ///   `Oneshot { op: "compact" }`, which never reads one.
    ///
    /// [`ListQuestions`][InMsg::ListQuestions] (#515) is wire-allowed: it is a
    /// read-only snapshot query, exactly like `ListSessions`. [`ListOperations`][InMsg::ListOperations]
    /// (#607, ADR-0161 §6) is wire-allowed for the same reason: it only reads
    /// the caller's own outstanding background jobs/sub-agents, mutating
    /// nothing; [`ListPending`][InMsg::ListPending] (#726) likewise only reads
    /// the parked approvals a head is already entitled to answer.
    ///
    /// The executor submits `ToolResult`/`Spawn` over the privileged in-process
    /// [`Holly::send`][crate::Holly::send] (it holds the handle); a wire head uses
    /// [`Holly::send_from_wire`][crate::Holly::send_from_wire], which enforces the
    /// engine's wire policy.
    ///
    /// An explicit allow-list `match` — not a negated blocklist — so a **new**
    /// variant fails closed: it is wire-refused until someone adds it here
    /// deliberately, and the exhaustive match makes that decision a compile
    /// error to skip (mirroring [`session`][Self::session] /
    /// [`variant_name`][Self::variant_name]).
    pub fn wire_allowed(&self) -> bool {
        match self {
            InMsg::Prompt { .. }
            | InMsg::Approve { .. }
            | InMsg::Reject { .. }
            | InMsg::AnswerQuestion { .. }
            | InMsg::Stop { .. }
            | InMsg::ListSessions { .. }
            | InMsg::ListQuestions { .. }
            | InMsg::ListOperations { .. }
            | InMsg::ListPending { .. }
            | InMsg::CloseSession { .. }
            | InMsg::SetModel { .. }
            | InMsg::SetGeneration { .. }
            | InMsg::SetSessionMeta { .. }
            | InMsg::Oneshot { .. } => true,
            InMsg::ToolResult { .. }
            | InMsg::Spawn { .. }
            | InMsg::Resume { .. }
            | InMsg::HibernateSession { .. }
            | InMsg::SetMode { .. }
            | InMsg::RevertFiles { .. }
            | InMsg::ForkSession { .. }
            | InMsg::SetWorkdir { .. }
            | InMsg::Compact { .. } => false,
        }
    }

    /// The serde `kind` tag of this variant, for diagnostics (e.g. a rejected
    /// wire frame). Matches the `snake_case` wire discriminant.
    pub fn variant_name(&self) -> &'static str {
        match self {
            InMsg::Prompt { .. } => "prompt",
            InMsg::Approve { .. } => "approve",
            InMsg::Reject { .. } => "reject",
            InMsg::ToolResult { .. } => "tool_result",
            InMsg::AnswerQuestion { .. } => "answer_question",
            InMsg::Stop { .. } => "stop",
            InMsg::ListSessions { .. } => "list_sessions",
            InMsg::ListQuestions { .. } => "list_questions",
            InMsg::ListOperations { .. } => "list_operations",
            InMsg::ListPending { .. } => "list_pending",
            InMsg::CloseSession { .. } => "close_session",
            InMsg::HibernateSession { .. } => "hibernate_session",
            InMsg::SetMode { .. } => "set_mode",
            InMsg::SetModel { .. } => "set_model",
            InMsg::SetGeneration { .. } => "set_generation",
            InMsg::SetSessionMeta { .. } => "set_session_meta",
            InMsg::Oneshot { .. } => "oneshot",
            InMsg::Compact { .. } => "compact",
            InMsg::RevertFiles { .. } => "revert_files",
            InMsg::ForkSession { .. } => "fork_session",
            InMsg::SetWorkdir { .. } => "set_workdir",
            InMsg::Spawn { .. } => "spawn",
            InMsg::Resume { .. } => "resume",
        }
    }
}
