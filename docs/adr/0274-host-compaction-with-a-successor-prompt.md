# 0274. A host compaction can start its successor on a new system prompt
- Status: Proposed
- Date: 2026-12-30

Amends [ADR-0254](0254-compaction-forks-a-successor.md) (what a successor
inherits) and [ADR-0251](0251-session-multiplexed-wire-protocol.md) (one more
trusted-only frame) (#1047, epic #1018).

## Context

An embedder lets a user switch a chat's agent, and so its system prompt,
mid-chat. It wants the conversation to go on in a compaction successor that
runs on the new prompt, while the old session keeps its own. 0.8 had no way
to say this. The infra embedder parked a "pending successor prompt" next to
a `Oneshot { op: "compact" }` and had its `system_prompt_resolver` find it
through the lineage. That state lived outside the log: it was lost on a
restart and stuck after a failed compaction. The summary call and the
successor's first turn also had to be told apart by lineage alone.
`ForkSession` does not fit, because it makes a new root with no
predecessor.

A session's prompt was never in its log. Every round asked the resolver
again, and fell back to the agent's static prompt.

## Decision

1. **`InMsg::Compact { session, system_prompt?, instructions?, kept? }`**
   is the host's typed compaction. It runs the same op as `Oneshot`'s
   `"compact"`, with the same deferral while a turn is live. The summary
   is made under the source's own resolved prompt. `system_prompt`, when
   set, reaches only the successor. `None` keeps the source's prompt.
2. **The prompt is pinned to the successor and lives in its log.** The
   successor gets the prompt in-process, on the same `Inherited` hand-over
   as its model and workdir. At its fresh start it emits
   `OutEvent::SystemPromptChanged { session, system_prompt }`: a
   point-in-time event with no `seq`, emitted once, and persisted like any
   session event. Replay folds the event into `Session::system_prompt`, so a
   resume runs on the pinned prompt with no resolver or embedder state.
   The predecessor's log is unchanged, apart from the inbound `Compact`
   frame, which replay ignores, and the `Error` + `Done` answers to
   compaction requests queued behind the fork (§4), which follow its
   `Compacted`. The pin is announced at the fresh start only, never
   re-announced on resume, which would re-log the whole prompt each time.
3. **A pin wins.** A pinned prompt is the session's base prompt, ahead of
   `system_prompt_resolver` and the agent's own. If a resolver were asked
   first, it could hand a resumed successor a prompt the successor never
   ran on. The static `modes_preamble` is still appended. A pin is carried
   on by every later successor (manual or automatic) and by a `ForkSession`
   copy. It is not inherited by sub-agents, which run their own agents.
4. **Outcome.** Success is the source's `Compacted`, then the successor's
   `SessionStarted { predecessor }` and `SystemPromptChanged`. Failure is
   the existing `Error` + `Done` on the source, which stays live on its old
   prompt, with nothing left pending. The host retries or rolls back. A
   blank `system_prompt` is such a failure. A compaction request the
   source can no longer run because it forked first (an overflow fork of
   the turn it waited behind, or an earlier compaction) is never dropped:
   the source answers it with an `Error` naming the successor and a `Done`,
   then ends, before the successor is spawned. After `Compacted`, a
   source's later `Error`/`Done` therefore only close the compaction op
   itself (its own `Done`) or answer such queued commands,
   never the turn a head follows: a head waiting for that turn's `Done`
   follows the successor and ignores them. A closed or unknown id refuses a
   compaction request with an `Error` + `Done` as well.
5. **Trusted-only.** A system prompt replaces the successor's whole
   instruction set, so `Compact` is refused by the default wire policy.
   An embedder that gates it itself admits it with
   `WirePolicy::allow("compact")`. `Oneshot`, which stays wire-allowed,
   never reads a `system_prompt` arg.

## Consequences

- The prompt text goes out on the outbox and into the persisted log. A head
  that relays events to end users sees it. An embedder that keeps its
  prompts confidential filters `SystemPromptChanged` there.
- A pinned session no longer follows resolver edits, such as a CMS prompt
  change. The way to change it is another `Compact`. A pin is never
  cleared: there is no way back to the resolver for the lineage (#1085).
- A pin freezes everything the resolver would re-render for a new session,
  notably the `<env>` date
  ([ADR-0202](archive/0202-prompt-cache-discipline-anchors-deferral-replay-compaction-date.md)
  §5): a successor normally starts on today's date, a pinned one keeps the
  date in the host's text, on every later day (#1085).
- Only the prompt changes. The successor keeps the source's agent, which
  stays fixed for the session's life (ADR-0257). The agent's
  `disallowed_tools`, model pin and `default_mode` therefore still apply.
  A true agent switch is #1086.
- A failure `Error` is not correlated to its request (#1084). It is the `Error`
  before the `Done` that closes the deferred op, as for every other
  session command.

## Alternatives considered

- **A `system_prompt` arg on `Oneshot`.** Rejected: `Oneshot` is
  wire-allowed, and per-argument trust in the wire policy would break its
  one-kind-one-decision shape.
- **An engine-handle method returning `Result`.** Rejected: a reply channel
  cannot ride the serde `InMsg` inbox, and a bypass would skip the inbound
  fan-out, and with it persistence and other heads. Every host operation
  (`ForkSession`, `SetWorkdir`, `HibernateSession`) is a frame.
- **A `system_prompt` field on `SessionStarted`.** Rejected: it changes the
  most-constructed event for every session, and a resume would re-log the
  prompt. A separate event costs nothing for unpinned sessions and matches
  `WorkdirChanged`.
- **Replacing only the agent's prompt, still asking the resolver.**
  Rejected: a resolver that always answers would silently override the
  pin, which brings back the embedder-side bookkeeping this change removes.
