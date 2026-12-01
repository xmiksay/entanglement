# 0252. A deterministic turn loop with tool execution as a protocol round-trip
- Status: Proposed
- Date: 2026-12-01

## Context

The epic's first goal (#914) is a simple, **deterministic** agent loop: the
same transcript must produce the same events, a session must be replayable
from its log, and a parked turn must survive hibernation and resume. The
loop also has to stay correct when prompts, stops and tool results arrive
while a round is in flight, and when an LLM stream fails or ends ambiguously.
0.7 had grown per-mode run budgets beside the engine's own round cap.

## Decision

1. **One task per session runs the turn loop in core.** A round streams one
   LLM request, commits the assistant message to `Context` and collects its
   tool calls. With no tool call and a confident stop, the turn ends
   (`Done` + `Status`).
2. **Tool execution is a protocol round-trip, parked as data.** Core holds
   no executable tool. It emits one `ToolExec` batch, parks the turn as a
   serde `TurnState` and resumes when every call of the batch has a
   `ToolResult`, in any order. The runtime executor answers `ToolExec`; the
   profile on it is authoritative and permission falls back closed. A parked
   batch is re-offered on a timer, and the executor dedupes by `request_id`.
3. **Steering is explicit.** A `Prompt` mid-turn folds into the live turn;
   `Stop` cancels the turn, never the session; commands that arrive while a
   round is streaming are stashed and applied in arrival order.
4. **Failure handling is bounded and persisted.** A stream that drops before
   any delta was shown is re-requested once; after a shown delta the partial
   is committed with an error, so `Context` matches what the user saw. An ambiguous stop (no
   tool call, no confident stop reason) retries in place up to
   `max_ambiguous_stop_retries` and emits `AmbiguousRetry`, so replay sees
   the same retries.
5. **One bound.** A turn is capped at `EngineConfig.max_turns` rounds (reset
   per prompt, a runaway guard, not a quota). Context overflow forks a
   successor ([ADR-0254](0254-compaction-forks-a-successor.md)) or refuses
   the turn. The per-mode `Limits.max_turns`/`max_duration` run budgets are
   removed (#924).
6. **Replay rebuilds the live history byte for byte.** The request a resumed
   session sends equals the one the live session would have sent, which is
   also what keeps the provider's cached prefix valid
   ([ADR-0256](0256-one-advertised-tool-surface.md)).

## Consequences

- A turn's state is data: hibernate, resume and replay need no live handle,
  and a guard test (#934) asserts that one scripted transcript yields one
  `OutEvent` sequence.
- Any executor, in-process or remote, can answer `ToolExec`; core never
  learns what a tool does.
- Retries are visible on the wire and in the log, never hidden timing.

## Alternatives considered

- **Execute tools inside core through a trait.** Rejected: it couples core
  to execution and loses the parked-state property that makes resume exact.
- **Unbounded or silent retries.** Rejected: a wedged model loops forever,
  and replay diverges from the live run.
- **Per-mode run budgets** (`Limits.max_turns`/`max_duration`). Removed by
  #924: they duplicated the engine's round cap and the embedder's own
  timeouts.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0017](archive/0017-stop-cancels-turn-not-session.md) — `InMsg::Stop` cancels the turn, not the session
- [ADR-0018](archive/0018-turn-loop-stash-discipline.md) — Turn-loop command stash discipline
- [ADR-0057](archive/0057-mid-stream-error-partial-commit-and-retry.md) — Mid-stream error: commit the partial, retry once before output
- [ADR-0058](archive/0058-mid-turn-prompt-folds-into-live-turn.md) — Mid-turn `Prompt` folds into the live turn
- [ADR-0061](archive/0061-parked-turn-state-batch-tool-resolution.md) — Parked turn state: batch tool resolution as explicit session state
- [ADR-0070](archive/0070-authoritative-tool-exec-profile-and-fail-closed-fallback.md) — Authoritative `ToolExec` profile, fail-closed permission/mask fallback, lag-proof decision delivery
- [ADR-0071](archive/0071-parked-turn-reoffer-timer.md) — In-process parked-turn re-offer timer + executor request_id dedupe
- [ADR-0088](archive/0088-session-aware-tool-execution.md) — Session-aware tool execution: thread `SessionId` through `ToolRegistry::execute`/`Tool::run`
- [ADR-0089](archive/0089-user-configurable-max-turns.md) — User-configurable `max_turns`
- [ADR-0118](archive/0118-ambiguous-stop-reason-bounded-retry.md) — Bounded retry on an ambiguous LLM stop, instead of ending the turn
