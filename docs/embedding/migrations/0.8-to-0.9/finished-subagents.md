# Migration notes — 0.8 → 0.9: a finished sub-agent's lifecycle (#1026)

> Part of the [0.8 → 0.9 migration notes](../0.8-to-0.9.md) of the [embedding guide](../../../embedding.md).

## A finished sub-agent's lifecycle (#1026)

What it is now: [persistence §3](../../persistence.md),
[engine §sub-agents](../../../architecture/engine/subagents-and-plans.md).

By default a sub-agent whose answer its parent collected still stays live
until its root's `idle_ttl` sweep, a `CloseSession` or `Holly::shutdown`.
One change applies without opting in: with `UnknownSession::Resume`,
`agent_send` to a hibernated child now resumes it instead of refusing it —
under every `finished_subagents` value, `Keep` included (see the last
bullet). The `agent_send` tool description changed with it, so the
advertised surface differs from 0.8 once (the same text on every engine).
And a sub-agent a cold resume revives idle (its log shows no turn in
flight, a `Stop`-cancelled one included) is now tracked `Complete` with its
last answer instead of `Running`, under `Keep` too: its ancestors' `poll`
and `ListOperations` show it done, and it keeps no ancestor busy.

- **New knob `EngineBuilder::finished_subagents(FinishedSubagent)`** (also
  on `ToolExecutorBuilder`): `Keep` (default), `Hibernate` or `Close`. A
  finished child is then hibernated (`SessionHibernated`) or closed
  (`SessionEnded`) right after its answer is recorded, before the parent
  gets it — no new event. A child with a running sub-agent, background
  `script` or background job under it is kept. Prefer `Hibernate` when
  children should stay reachable: `agent_send` resumes a hibernated child
  through your `SessionLoader` (resume by id, #1025), and its log survives
  a clean shutdown resumable by id, where a kept one is ended (#1093) —
  your `Holly::resume` reaches it in a later process, its parent's
  `agent_send`/`poll` there do not yet (#1098). A child whose turn failed
  or answered nothing is not finished: it stays live to be steered.
- **`Hibernate` needs `unknown_session(UnknownSession::Resume(..))`**:
  `build` fails with `ConfigError::Conflicting` otherwise. A bare
  `ToolExecutorBuilder` cannot know the engine's policy, so its `agent_send`
  still refuses a hibernated child.
- **`agent_send` to a hibernated child now resumes it** when the engine was
  built with `UnknownSession::Resume` (any hibernated child, whoever
  hibernated it — the `idle_ttl` sweep too, under `Keep`); before, it was
  always refused. A load your loader refuses is the call's tool error, and
  the child's last answer stays pollable; one with no word within 30 s is a
  tool error too, but the prompt stays queued and its answer is recorded
  for `poll`. To a closed child it is still refused; the message now points
  at `poll` and a fresh `agent`.

Changed public API (`entanglement-runtime`):

| 0.8 | 0.9 |
| --- | --- |
| `subagent::launch_subagent(..)` / `run_agent(..)` / `agent_send::run_agent_send(..)` | each takes a trailing `finish: subagent::Finisher` (`Finisher::keep()` for the old behaviour) |
| `AgentRegistry::begin_send(poller, child)` | `begin_send(poller, child, resume: bool)`; new `SendOutcome::Resume(tx, started, target, prior)` when `resume` and the child is hibernated (`prior`: the status the send replaced) — a `match` adds an arm |
| — | `AgentRegistry::retire(session, ChildLifecycle) -> bool` / `unretire(session)` / `handle_of(session)`; `AgentRegistry::learn_resume(records)` (a revived idle sub-agent is tracked complete, not `Running`); `subagent::collect_child_turn` returning `ChildTurn { answer, settled }` beside `collect_child_answer` |
