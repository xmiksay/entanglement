# 0259. Sub-agents and background work: one launcher flag, one join
- Status: Proposed
- Date: 2026-12-01

## Context

An agent delegates to sub-agents and starts long work (a shell job, a
script) it does not want to block on. The log before 0.8 had separate
blocking and non-blocking spawn tools, a per-kind poll tool for each kind of
work, and per-agent spawn rights. The 0.8 split asked whether the
orchestration routes and background scripts belong in the library or in
`skutter`.

## Decision

1. **A sub-agent is a child session.** The runtime-owned
   `agent { agent, prompt, background? }` route mints a child id and sends
   `Spawn`; the supervisor records the parent link and starts the child
   under the requested agent, so the tree is real
   ([ADR-0253](0253-session-lifecycle-and-persistence.md)). The spawn is
   graded on its target ([ADR-0257](0257-permission-modes-and-one-precedence.md))
   and bounded by the mode's `max_depth`/`max_agents`.
2. **One flag picks the shape, one tool joins.** Without `background` the
   call blocks until the child's answer. With `background: true` every
   launcher (`agent`, `bash` jobs, `rhai` scripts) returns a handle at once,
   and the always-on, non-maskable `poll { handle, timeout_secs? }` joins any
   kind; `timeout_secs: 0` waits for completion. A handle only resolves for
   the session that launched it.
3. **A failed child turn parks the parent for steering**, not unblocks it:
   the child stays alive and the parent is told to steer it.
4. **`agent_send` supervises** a running sub-agent (send it a message)
   instead of replacing it.
5. **The routes stay in the library** (#932 decision D): `agent`,
   `agent_send`, `request_mode` and `propose_plan` are generic executor
   routes for modes and sub-agents.
6. **Background work belongs to its session**, survives a compaction by
   moving to the successor ([ADR-0254](0254-compaction-forks-a-successor.md))
   and is bounded: a background `bash` job by its `timeout`, a script by its
   run budget. Background scripts stay in the library (#933 option A).

## Consequences

- One mental model for all async work: launch with `background`, collect
  with `poll`.
- An embedder gets sub-agents without writing orchestration, and narrows
  them through the same permission rules as any tool.
- Successor inheritance stays a library concern because the work it moves
  is library state.

## Alternatives considered

- **Separate `agent_spawn`/`agent_poll`/`bash_output` tools.** Replaced by
  the `background` flag and one `poll`: one launcher per kind of work and
  one join for all.
- **Per-agent spawn rights.** Superseded by modes: spawning is graded like
  any tool call.
- **Move background and trusted scripts to `skutter`** (#933 option C).
  Rejected: it needs a public detached-run hook and a new trusted grade —
  new abstractions for no behaviour gain. Deleting them (option B) can be
  decided later.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0022](archive/0022-subagent-spawn.md) — Sub-agent spawn and parent→child answer relay
- [ADR-0023](archive/0023-subagent-spawn-limits.md) — Sub-agent spawn recursion / fan-out limits
- [ADR-0026](archive/0026-async-subagent-spawn-and-poll.md) — Non-blocking sub-agent spawn with handle + `agent_poll`
- [ADR-0033](archive/0033-agent-tool-family-and-blocking-agent.md) — `agent_*` tool family — rename `spawn_agent` → `agent_spawn`, add blocking `agent`
- [ADR-0123](archive/0123-agent-poll-zero-timeout-waits-for-notification.md) — `agent_poll` `timeout_secs: 0` waits for the child's notification
- [ADR-0155](archive/0155-errored-subagent-turn-parks-for-steering.md) — An errored sub-agent turn parks the parent for steering, not unblocks it
- [ADR-0161](archive/0161-unified-async-work-background-flag-and-one-poll.md) — Unified async work: a `background` flag on every launcher, one `poll` to join
- [ADR-0162](archive/0162-agent-send-supervising-a-sub-agent.md) — `agent_send` — supervising a sub-agent instead of replacing it
- [ADR-0165](archive/0165-background-bash-jobs-are-bounded-by-timeout.md) — Background `bash` jobs are bounded by `timeout`, not exempt from it
