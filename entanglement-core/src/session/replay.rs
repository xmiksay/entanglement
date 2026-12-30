//! Replay/fold: reconstruct a [`Session`]'s in-memory state from a persisted
//! log of `(Option<InMsg>, OutEvent)` records. Separable from the live turn
//! loop — this is pure state reconstruction, no LLM or tool round-trip.

use anyhow::Result;

use super::replay_pending::TurnFold;
use super::Session;
use crate::holly::DEFAULT_AGENT;
use crate::protocol::{AgentState, InMsg, OutEvent, SessionId, UsagePurpose};
use crate::EngineConfig;
use entanglement_provider::{ContentPart, ToolCall};

impl Session {
    /// Resume a session from replayed log records.
    ///
    /// This reconstructs the session state from the provided records and returns
    /// the `Session` that can be passed to `session_loop_with_initial`.
    ///
    /// # Parameters
    ///
    /// - `records`: A slice of `(Option<InMsg>, OutEvent)` tuples representing the
    ///   log — a whole root file, which may interleave a spawned child's events
    ///   with the root's own (#275)
    /// - `cfg`: Engine configuration for constructing the per-session LLM
    /// - `target`: which session in the log to reconstruct — the root itself, or
    ///   one of its (grand)children when a cascaded resume rebuilds the whole
    ///   spawn sub-tree (#415)
    ///
    /// # Returns
    ///
    /// A reconstructed `Session` with all state folded from the log.
    pub fn replay(
        records: &[(Option<InMsg>, OutEvent)],
        cfg: &EngineConfig,
        target: &SessionId,
    ) -> Result<Self> {
        let default_agent = cfg
            .agents
            .get(DEFAULT_AGENT)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("default `{DEFAULT_AGENT}` agent not found"))?;

        // Fold only the subject's own records — otherwise a sibling/child
        // session's text/tool events are misattributed to `target`'s `Context`
        // (#275). See [`replay_subject`] for a log that never starts `target`.
        let subject = replay_subject(records, target);
        if subject.is_some_and(|s| mode_missing(records.iter().map(|(_, ev)| ev), s)) {
            anyhow::bail!(MISSING_MODE);
        }
        let is_target = |sid: &SessionId| subject.is_none_or(|s| sid == s);

        // Reconstruct `target`'s live `children` by inverting the parent edges
        // recorded across the shared root log (#child-lineage): a child's
        // `SessionStarted { parent: target }` adds it, its `SessionEnded` /
        // `SessionHibernated` removes it, and a `ParentChanged` (ADR-0234)
        // moves it toward or away from `target`. The supervisor's `parent_links` stays
        // the authoritative tree; this only re-seeds the per-session mirror so a
        // resumed session still knows its live children. Only direct children of
        // `target` (grandchildren belong to their own parent).
        let mut children: Vec<SessionId> = Vec::new();
        for (_, ev) in records {
            match ev {
                OutEvent::SessionStarted {
                    session: child,
                    parent: Some(p),
                    ..
                } if p == target => {
                    if !children.contains(child) {
                        children.push(child.clone());
                    }
                }
                OutEvent::ParentChanged {
                    session: child,
                    parent,
                } if parent == target => {
                    if !children.contains(child) {
                        children.push(child.clone());
                    }
                }
                OutEvent::SessionEnded { session: gone, .. }
                | OutEvent::SessionHibernated { session: gone, .. }
                | OutEvent::ParentChanged { session: gone, .. } => {
                    children.retain(|c| c != gone);
                }
                _ => {}
            }
        }

        let mut session = Self::new_empty(cfg, default_agent);
        session.children = children;
        let mut fold = TurnFold::default();
        let mut max_seq: u64 = 0;

        for (in_msg, out_event) in records {
            // A file revert (#731, ADR-0212): re-append the note the live
            // session pushed — only the note; replay never calls the
            // runtime's reverter, so a resume never touches the disk. Folded
            // *before* a paired prompt: a prompt sent while the revert ran is
            // logged ahead of `FilesReverted` and so pairs with it, yet the
            // live session applied the revert first.
            if let OutEvent::FilesReverted {
                session: s,
                to_turn,
                restored,
                skipped,
                ..
            } = out_event
            {
                if is_target(s) {
                    if let Some(note) = super::revert::revert_note(restored, skipped, *to_turn) {
                        session.ctx.push_user(note);
                    }
                }
            }
            // A prompt is scoped by its own session, not the event it was
            // paired with: interleaved child events must neither drop a root
            // prompt nor claim a child's.
            match in_msg {
                Some(InMsg::Prompt {
                    session: to,
                    content,
                }) if is_target(to) => fold.prompt(&mut session.ctx, content.clone()),
                Some(InMsg::Stop { session: to }) if is_target(to) => fold.stop(),
                _ => {}
            }
            // Skip any record belonging to a sibling/child session (#275): the
            // whole fold below stays scoped to `target`. A session-less query
            // reply (SessionList, #160) never appears in a log.
            if out_event.session().is_some_and(|s| !is_target(s)) {
                continue;
            }
            max_seq = max_seq.max(out_event.seq().unwrap_or(0));
            let ctx = &mut session.ctx;

            match out_event {
                OutEvent::SessionStarted {
                    parent,
                    predecessor,
                    user,
                    agent,
                    ..
                } => {
                    session.parent = parent.clone();
                    session.predecessor = predecessor.clone();
                    session.user = user.clone();
                    // Seed from the session's own authoritative statement of what
                    // it was spawned as (#638), rather than depending solely on the
                    // startup `AgentChanged` record surviving in the log — a hole in
                    // the retained prefix that drops just that record must not
                    // silently degrade a restricted leaf back to the base default
                    // seed. An unknown agent name falls back to the base seed
                    // (same behavior `AgentChanged` already has below); the two
                    // records agree by construction (ADR-0207 §9: an agent is fixed
                    // at spawn, so there is no later switch to fold over), but the
                    // `AgentChanged` fold stays as a defensive re-application.
                    if let Some(p) = cfg.agents.get(agent) {
                        session.agent = p.clone();
                    }
                }
                OutEvent::TextDelta { text, .. } => fold.push_text(ctx, text),
                // Display-only rails, never folded into context — but they
                // prove the round began streaming. The replayable reasoning
                // arrives as `ReasoningBlock`; the assembled call as `ToolCall`.
                OutEvent::ReasoningDelta { .. } | OutEvent::ToolCallDelta { .. } => {
                    fold.round_event(ctx)
                }
                // Persisted reasoning blocks (ADR-0160) join the round's
                // assistant message after its text.
                OutEvent::ReasoningBlock { part, .. } => fold.push_block(ctx, part.clone()),
                // Context gets the call as emitted: the fold rebuilds an
                // unwrapped `mcp` call (or an old log's `invoke`) from its
                // envelope (ADR-0226).
                OutEvent::ToolCall {
                    request_id,
                    tool,
                    input,
                    provider_meta,
                    envelope,
                    ..
                } => {
                    let call = ToolCall {
                        id: request_id.clone(),
                        name: tool.clone(),
                        input: input.clone(),
                        provider_meta: provider_meta.clone(),
                    };
                    fold.push_call(ctx, call, envelope.as_ref());
                }
                OutEvent::ToolOutput {
                    request_id,
                    output,
                    content,
                    ..
                } => {
                    // `content` rides whenever `output` can't rebuild the
                    // result exactly (an image, #221); an empty text yields no
                    // parts, matching the live fold.
                    let parts = if !content.is_empty() {
                        content.clone()
                    } else if output.is_empty() {
                        Vec::new()
                    } else {
                        vec![ContentPart::text(output.clone())]
                    };
                    fold.tool_output(ctx, request_id, parts);
                }
                OutEvent::Usage {
                    purpose: UsagePurpose::Turn,
                    ..
                } => fold.round_event(ctx),
                OutEvent::Status {
                    state: AgentState::Done,
                    ..
                } => fold.cancelled(ctx),
                OutEvent::SessionHibernated { .. } => fold.hibernated(ctx),
                OutEvent::AgentChanged { agent, .. } => {
                    if let Some(profile) = cfg.agents.get(agent) {
                        session.agent = profile.clone();
                    }
                }
                // Reconstruct the mode axis (ADR-0207): overwrite — last write
                // wins, same as every other lifecycle fold in this match.
                // State only, no `ctx` push: the model-visible notice is
                // rebuilt fresh from `session.mode` every round (`stream.rs`),
                // never persisted — see `mode::mode_notice`'s doc for why a
                // persisted push would desync from the live session's history
                // (the pairing-order hazard around a session's very first
                // `Prompt`).
                OutEvent::ModeChanged { mode, .. } => session.mode = mode.clone(),
                OutEvent::WorkdirChanged { dir, .. } => session.workdir = Some(dir.clone()),
                OutEvent::SystemPromptChanged { system_prompt, .. } => {
                    session.system_prompt = Some(system_prompt.clone());
                }
                OutEvent::ParentChanged { parent, .. } => session.parent = Some(parent.clone()),
                // Re-bind a resumed session to the model it was switched to
                // (#218) so the continued turn runs under the same provider/model
                // + generation + context budget the user picked. Best-effort: an
                // embedder replaying without a resolver (or a provider whose key
                // is now unset) keeps the startup default rather than failing.
                OutEvent::ModelChanged {
                    provider, model, ..
                } => {
                    if let Some(resolver) = cfg.model_resolver.as_ref() {
                        match resolver(session.user.as_ref(), provider, model) {
                            Ok(resolved) => session.bind(resolved),
                            Err(e) => tracing::warn!(
                                provider, model, error = %e,
                                "replay: could not re-resolve switched model; keeping default"
                            ),
                        }
                    }
                }
                // Re-bind a resumed session's generation knobs to whatever they
                // were last set to (#374, ADR-0094), mirroring the `ModelChanged`
                // fold above: the logged value is already the full effective
                // params, so replay just overwrites `generation` and reconstructs
                // the per-profile session memory keyed by the active profile the
                // preceding `AgentChanged` fold set. A later `GenerationChanged`/
                // `ModelChanged` record in the log still wins (last-write, same as
                // the live engine).
                OutEvent::GenerationChanged { generation, .. } => {
                    session.generation = Some(*generation);
                    session
                        .generation_by_agent
                        .insert(session.agent.name.clone(), *generation);
                }
                // Display metadata: the logged values are the full merged
                // state, so replay overwrites — last write wins.
                OutEvent::SessionMetaChanged { name, action, .. } => {
                    session.name = name.clone();
                    session.action = action.clone();
                }
                // `Plan`/`TaskList` are the runtime's display state now (#231,
                // ADR-0049): they carry nothing the engine's `Context` needs, so
                // replay ignores them. A resuming head folds them from the log
                // itself to restore its plan/task panels.
                OutEvent::Done { .. } => fold.done(ctx),
                // Session compaction (#324, ADR-0082 → ADR-0101/0103/0205):
                // **always a no-op**, on every path. Since ADR-0205 no
                // compaction mutates the session it is emitted on — each one
                // forks a successor seeded through that successor's own
                // `Spawn` prompt, and retires the source unchanged. So this
                // session's history is exactly what the rest of the log
                // reconstructs, with or without this record.
                //
                // That covers the legacy shapes too. A pre-ADR-0101 in-place
                // record and a pre-ADR-0205 `auto: true` one both land here
                // and are likewise ignored: replaying their mutation would
                // clobber the full pre-compaction history the log still holds
                // — and for a source that was retired at the fork, that
                // history is precisely what a reader of this log wants back.
                OutEvent::Compacted { .. } => {}
                // An ambiguous-stop retry (#ADR-0118): the live engine committed
                // the round's partial text as an assistant message, then injected
                // `nudge` as a user-role steering message and re-queried in place.
                // Reconstruct that exact boundary so a resumed session's history
                // matches what the live model saw, instead of merging both
                // rounds' text.
                OutEvent::AmbiguousRetry { nudge, .. } => fold.ambiguous_retry(ctx, nudge),
                // A user fork's inherited history (#786, ADR-0223): the
                // verbatim copy the live fork started from.
                OutEvent::SessionForked { context, .. } => ctx.seed(context.clone()),
                // `FilesReverted` was folded above, ahead of its paired prompt.
                _ => {}
            }
        }

        // A copy into a fresh id succeeds nobody: the source root's own
        // `predecessor` would claim the copy as that session's successor.
        if subject.is_some_and(|s| s != target) {
            session.predecessor = None;
        }

        // A log ending mid-turn parks as `TurnState` so resume can re-offer
        // the unanswered calls (#271, ADR-0061). The fold above already
        // dropped every child record, so this tail is the resumed root's own.
        session.turn = fold.into_parked_turn(&mut session.ctx);

        // Seed the shared counter past the reconstructed tail so a resumed
        // session — and any runtime event minted for it — continues the sequence
        // rather than colliding with a replayed seq (#157).
        session.seq.raise(max_seq);
        Ok(session)
    }
}

/// Whether `records` start `id`: log a `SessionStarted` for it.
pub(crate) fn starts(records: &[(Option<InMsg>, OutEvent)], id: &SessionId) -> bool {
    records
        .iter()
        .any(|(_, ev)| matches!(ev, OutEvent::SessionStarted { session, .. } if session == id))
}

/// Why a log whose session lost its mode record does not replay (#1027).
pub(crate) const MISSING_MODE: &str = "cannot resume: the log starts this session but holds no \
     `ModeChanged` for it (a record lost to a persistence gap), so its permission mode is \
     unknown; resume an intact log or start a fresh session";

/// Whether a log's `events` start `subject` yet hold no `ModeChanged` for it
/// while they do for another session (#1027): replay refuses such a log
/// ([`MISSING_MODE`]), and a head can check it before resuming.
///
/// WHY: `SessionStarted` carries the agent (#638) but not the mode, which
/// only the start-up `ModeChanged` records; without it replay would rebuild
/// the session under `DEFAULT_MODE` — wider than a `plan`/`research` one.
/// A log with no `ModeChanged` at all predates modes (0.6.0, ADR-0214): its
/// sessions resume under the default as they always did.
pub fn mode_missing<'a>(
    events: impl IntoIterator<Item = &'a OutEvent>,
    subject: &SessionId,
) -> bool {
    let (mut started, mut own, mut any) = (false, false, false);
    for ev in events {
        match ev {
            OutEvent::SessionStarted { session, .. } => started |= session == subject,
            OutEvent::ModeChanged { session, .. } => {
                any = true;
                own |= session == subject;
            }
            _ => {}
        }
    }
    started && any && !own
}

/// A log's root: the session its first parentless `SessionStarted` starts
/// (`root`, or no parent). A root's log holds its whole spawn tree, so this
/// is the root every session of the log logs to unless it was started under
/// another log's root; `None` for a bare log that starts nobody.
pub fn log_root(records: &[(Option<InMsg>, OutEvent)]) -> Option<&SessionId> {
    records.iter().find_map(|(_, ev)| match ev {
        OutEvent::SessionStarted {
            session,
            parent,
            root,
            ..
        } if *root || parent.is_none() => Some(session),
        _ => None,
    })
}

/// The session whose records a resume as `target` folds: `target` when the
/// log starts it; else the log's root, which a copy into a fresh id
/// (`Holly::resume_copy`) is; `None` for a bare log that starts nobody (a
/// standalone session captured before `SessionStarted` existed), folded
/// whole.
fn replay_subject<'a>(
    records: &'a [(Option<InMsg>, OutEvent)],
    target: &'a SessionId,
) -> Option<&'a SessionId> {
    if starts(records, target) {
        return Some(target);
    }
    log_root(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(session: &str, parent: Option<&str>, predecessor: Option<&str>) -> OutEvent {
        started_as(session, parent, predecessor, "general")
    }

    fn started_as(
        session: &str,
        parent: Option<&str>,
        predecessor: Option<&str>,
        agent: &str,
    ) -> OutEvent {
        OutEvent::SessionStarted {
            session: SessionId::new(session),
            parent: parent.map(SessionId::new),
            predecessor: predecessor.map(SessionId::new),
            agent: agent.into(),
            model: None,
            root: parent.is_none(),
            ts: 0,
            user: None,
        }
    }

    /// A registry carrying a restricted `Subagent` leaf alongside the built-in
    /// `build`, for the #638 profile-fold tests below.
    fn cfg_with_leaf_profile(name: &str) -> EngineConfig {
        use crate::protocol::Agent;

        let mut cfg = EngineConfig::default();
        cfg.agents.insert(Agent {
            name: name.into(),
            description: "restricted leaf".into(),
            system_prompt: "leaf".into(),
            model: None,
            provider: None,
            default_mode: None,
            disallowed_tools: Vec::new(),
        });
        cfg
    }

    /// The resumed root's live `children` are reconstructed by inverting the
    /// parent edges in the shared root log; an ended child is dropped.
    #[test]
    fn replay_reconstructs_children_from_parent_edges() {
        let cfg = EngineConfig::default();
        let records: Vec<(Option<InMsg>, OutEvent)> = vec![
            (None, started("root", None, None)),
            (None, started("child-a", Some("root"), None)),
            (None, started("child-b", Some("root"), None)),
            // A grandchild belongs to child-a, not the root.
            (None, started("grand", Some("child-a"), None)),
            // child-b ends → pruned from the root's live children.
            (
                None,
                OutEvent::SessionEnded {
                    session: SessionId::new("child-b"),
                    ts: 1,
                },
            ),
        ];
        let s = Session::replay(&records, &cfg, &SessionId::new("root")).unwrap();
        assert_eq!(s.parent, None);
        assert_eq!(s.children, vec![SessionId::new("child-a")]);
    }

    /// ADR-0234: a `ParentChanged` moves a child out of its old parent's
    /// mirror and into the new one's, and re-links the child itself.
    #[test]
    fn replay_folds_a_parent_change() {
        let cfg = EngineConfig::default();
        let moved = || OutEvent::ParentChanged {
            session: SessionId::new("child"),
            parent: SessionId::new("succ"),
        };
        let records: Vec<(Option<InMsg>, OutEvent)> = vec![
            (None, started("pred", None, None)),
            (None, started("child", Some("pred"), None)),
            (None, moved()),
        ];
        let pred = Session::replay(&records, &cfg, &SessionId::new("pred")).unwrap();
        assert!(pred.children.is_empty(), "{:?}", pred.children);
        let succ = Session::replay(&records, &cfg, &SessionId::new("succ")).unwrap();
        assert_eq!(succ.children, vec![SessionId::new("child")]);
        let child = Session::replay(&records, &cfg, &SessionId::new("child")).unwrap();
        assert_eq!(child.parent, Some(SessionId::new("succ")));
    }

    /// A successor's `predecessor` is reconstructed from its own `SessionStarted`.
    #[test]
    fn replay_reconstructs_predecessor() {
        let cfg = EngineConfig::default();
        let records: Vec<(Option<InMsg>, OutEvent)> =
            vec![(None, started("successor", None, Some("source")))];
        let s = Session::replay(&records, &cfg, &SessionId::new("successor")).unwrap();
        assert_eq!(s.predecessor, Some(SessionId::new("source")));
        assert_eq!(s.parent, None);
    }

    /// An ambiguous-stop retry (ADR-0118) folds back into three distinct
    /// messages — the truncated partial, the injected nudge, and the recovered
    /// reply — not one merged assistant message. Without folding
    /// `AmbiguousRetry` the two rounds' `TextDelta`s coalesce and the nudge
    /// vanishes, resuming from a history the live model never saw.
    #[test]
    fn replay_reconstructs_ambiguous_retry_boundary_and_nudge() {
        let cfg = EngineConfig::default();
        let sid = SessionId::new("root");
        let text = |t: &str, seq: u64| OutEvent::TextDelta {
            session: sid.clone(),
            seq,
            text: t.into(),
        };
        let records: Vec<(Option<InMsg>, OutEvent)> = vec![
            (None, started("root", None, None)),
            (
                Some(InMsg::prompt(sid.clone(), "do it")),
                text("partial", 1),
            ),
            (
                None,
                OutEvent::AmbiguousRetry {
                    session: sid.clone(),
                    seq: 2,
                    nudge: "[nudge]".into(),
                },
            ),
            (None, text("final", 3)),
            (
                None,
                OutEvent::Done {
                    session: sid.clone(),
                    seq: 4,
                },
            ),
        ];
        let s = Session::replay(&records, &cfg, &sid).unwrap();
        let msgs = s.ctx.messages();
        let rendered: Vec<(_, String)> = msgs.iter().map(|m| (m.role, m.text())).collect();
        use entanglement_provider::MessageRole::*;
        assert_eq!(
            rendered,
            vec![
                (User, "do it".to_string()),
                (Assistant, "partial".to_string()),
                (User, "[nudge]".to_string()),
                (Assistant, "final".to_string()),
            ],
            "the retry boundary and nudge must survive replay distinctly"
        );
    }

    /// A `ReasoningBlock` folds into the same assistant message as the
    /// surrounding `TextDelta`s, not a separate one — mirroring the live
    /// commit in `session/round.rs`, which appends content blocks after the
    /// round's text in one `Message::assistant_content` push.
    #[test]
    fn replay_folds_reasoning_block_into_the_assistant_message_content() {
        let cfg = EngineConfig::default();
        let sid = SessionId::new("root");
        let part = entanglement_provider::ContentPart::reasoning(
            "anthropic",
            "thinking",
            serde_json::json!({ "type": "thinking", "thinking": "thinking", "signature": "sig" }),
        );
        let records: Vec<(Option<InMsg>, OutEvent)> = vec![
            (None, started("root", None, None)),
            (
                Some(InMsg::prompt(sid.clone(), "think it over")),
                OutEvent::TextDelta {
                    session: sid.clone(),
                    seq: 1,
                    text: "looking it up".into(),
                },
            ),
            (
                None,
                OutEvent::ReasoningBlock {
                    session: sid.clone(),
                    seq: 2,
                    part: part.clone(),
                },
            ),
            (
                None,
                OutEvent::Done {
                    session: sid.clone(),
                    seq: 3,
                },
            ),
        ];
        let s = Session::replay(&records, &cfg, &sid).unwrap();
        let msgs = s.ctx.messages();
        assert_eq!(msgs.len(), 2, "user prompt + one assistant message");
        let assistant = &msgs[1];
        assert_eq!(
            assistant.role,
            entanglement_provider::MessageRole::Assistant
        );
        assert_eq!(
            assistant.content,
            vec![
                entanglement_provider::ContentPart::text("looking it up"),
                part,
            ]
        );
    }

    /// Replaying a *child*'s own id (not the log's flagged root) reconstructs its
    /// own context/lineage, scoped to its own records — the seam a cascaded
    /// resume (#415) relies on to rebuild a whole spawn sub-tree from one root
    /// log.
    #[test]
    fn replay_reconstructs_a_non_root_target() {
        let cfg = EngineConfig::default();
        let records: Vec<(Option<InMsg>, OutEvent)> = vec![
            (None, started("root", None, None)),
            (None, started("child", Some("root"), None)),
            (None, started("grand", Some("child"), None)),
        ];
        let s = Session::replay(&records, &cfg, &SessionId::new("child")).unwrap();
        assert_eq!(s.parent, Some(SessionId::new("root")));
        assert_eq!(s.children, vec![SessionId::new("grand")]);
    }

    /// A log resumed into a fresh id (`resumable_prefix`'s copy) is a copy
    /// of the log's root: its sub-agents' records and the root's own
    /// `predecessor` stay out.
    #[test]
    fn replay_into_a_fresh_id_copies_the_logs_root() {
        let cfg = EngineConfig::default();
        let text = |sid: &str, t: &str| OutEvent::TextDelta {
            session: SessionId::new(sid),
            seq: 1,
            text: t.into(),
        };
        let done = |sid: &str| OutEvent::Done {
            session: SessionId::new(sid),
            seq: 2,
        };
        let records: Vec<(Option<InMsg>, OutEvent)> = vec![
            (None, started("root", None, Some("older"))),
            (None, text("root", "mine")),
            (None, done("root")),
            (None, started("child", Some("root"), None)),
            (None, text("child", "theirs")),
            (None, done("child")),
        ];
        let s = Session::replay(&records, &cfg, &SessionId::new("fresh")).unwrap();
        assert_eq!(s.parent, None);
        assert_eq!(s.predecessor, None);
        assert!(s.children.is_empty());
        let folded = format!("{:?}", s.ctx);
        assert!(
            folded.contains("mine") && !folded.contains("theirs"),
            "{folded}"
        );
    }

    /// #638: a resumed sub-agent's profile must come back from its own
    /// `SessionStarted.agent`, not depend on the startup `AgentChanged` record
    /// surviving in the log — a hole in the retained prefix that drops just
    /// that record must not silently degrade a restricted leaf back to the
    /// base default seed (the privilege-escalating direction).
    #[test]
    fn replay_seeds_profile_from_session_started_without_agent_changed() {
        let cfg = cfg_with_leaf_profile("page-writer");
        let records: Vec<(Option<InMsg>, OutEvent)> =
            vec![(None, started_as("child", Some("root"), None, "page-writer"))];
        let s = Session::replay(&records, &cfg, &SessionId::new("child")).unwrap();
        assert_eq!(s.agent.name, "page-writer");
    }

    /// A startup `AgentChanged` record that disagrees with `SessionStarted`'s
    /// own seed still wins — the fold order documented at the fix site.
    #[test]
    fn replay_agent_changed_overrides_session_started_profile() {
        let cfg = cfg_with_leaf_profile("page-writer");
        let sid = SessionId::new("child");
        let records: Vec<(Option<InMsg>, OutEvent)> = vec![
            (None, started_as("child", Some("root"), None, "general")),
            (
                None,
                OutEvent::AgentChanged {
                    session: sid.clone(),
                    agent: "page-writer".into(),
                },
            ),
        ];
        let s = Session::replay(&records, &cfg, &sid).unwrap();
        assert_eq!(s.agent.name, "page-writer");
    }

    /// An unknown `SessionStarted.agent` (a name the replaying registry
    /// doesn't carry) falls back to the base seed rather than erroring —
    /// mirroring the existing `AgentChanged` fallback below it.
    #[test]
    fn replay_unknown_session_started_profile_falls_back_to_base_seed() {
        let cfg = EngineConfig::default();
        let records: Vec<(Option<InMsg>, OutEvent)> = vec![(
            None,
            started_as("child", Some("root"), None, "no-such-profile"),
        )];
        let s = Session::replay(&records, &cfg, &SessionId::new("child")).unwrap();
        assert_eq!(s.agent.name, "general");
    }

    fn mode(session: &str, mode: &str) -> (Option<InMsg>, OutEvent) {
        let session = SessionId::new(session);
        let mode = mode.into();
        (None, OutEvent::ModeChanged { session, mode })
    }

    /// #1027: a log that starts a session but lost its mode record is a gap,
    /// not a session to rebuild under the default mode — for the root and
    /// for a child of its tree alike.
    #[test]
    fn replay_refuses_a_started_session_without_its_mode() {
        let cfg = EngineConfig::default();
        let tree = |root_mode: bool, kid_mode: bool| {
            let mut log = vec![(None, started("root", None, None))];
            log.extend(root_mode.then(|| mode("root", "plan")));
            log.push((None, started("kid", Some("root"), None)));
            log.extend(kid_mode.then(|| mode("kid", "plan")));
            log
        };
        for (log, target) in [(tree(false, true), "root"), (tree(true, false), "kid")] {
            let err = Session::replay(&log, &cfg, &SessionId::new(target))
                .err()
                .unwrap_or_else(|| panic!("`{target}` must be refused"));
            assert_eq!(err.to_string(), MISSING_MODE);
        }
        let whole = tree(true, true);
        for target in ["root", "kid"] {
            let s = Session::replay(&whole, &cfg, &SessionId::new(target)).unwrap();
            assert_eq!(s.mode, "plan");
        }
    }

    /// A log with no `ModeChanged` at all predates modes (0.6.0, ADR-0214)
    /// and still resumes under the default; a bare log that starts nobody
    /// is no gap either.
    #[test]
    fn mode_missing_spares_pre_mode_and_bare_logs() {
        let legacy = vec![
            (None, started("root", None, None)),
            (None, started("kid", Some("root"), None)),
        ];
        let root = SessionId::new("root");
        assert!(!mode_missing(legacy.iter().map(|(_, ev)| ev), &root));
        let cfg = EngineConfig::default();
        let s = Session::replay(&legacy, &cfg, &root).unwrap();
        assert_eq!(s.mode, crate::holly::DEFAULT_MODE);

        let bare = vec![mode("other", "plan")];
        assert!(
            !mode_missing(bare.iter().map(|(_, ev)| ev), &root),
            "never starts `root`"
        );
        assert!(Session::replay(&bare, &cfg, &root).is_ok());
    }
}
