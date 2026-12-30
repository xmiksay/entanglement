# Migration notes — 0.8 → 0.9: a finished sub-agent's lifecycle (#1026)

> Part of the [0.8 → 0.9 migration notes](../0.8-to-0.9.md) of the [embedding guide](../../../embedding.md).

## A finished sub-agent's lifecycle (#1026)

What it is now: [persistence §3](../../persistence.md),
[engine §sub-agents](../../../architecture/engine/subagents-and-plans.md).

Nothing changes unless you opt in: by default a sub-agent whose answer its
parent collected still stays live until its root's `idle_ttl` sweep, a
`CloseSession` or `Holly::shutdown`.

- **New knob `EngineBuilder::finished_subagents(FinishedSubagent)`** (also
  on `ToolExecutorBuilder`): `Keep` (default), `Hibernate` or `Close`. A
  finished child is then hibernated (`SessionHibernated`) or closed
  (`SessionEnded`) right after its answer is recorded, before the parent
  gets it — no new event. A child with a running sub-agent, background
  `script` or background job under it is kept. Prefer `Hibernate` when
  children should stay reachable: `agent_send` resumes a hibernated child
  through your `SessionLoader` (resume by id, #1025), and it survives a
  clean shutdown resumable by id, where a kept one is ended (#1093).
- **`Hibernate` needs `unknown_session(UnknownSession::Resume(..))`**:
  `build` fails with `ConfigError::Conflicting` otherwise. A bare
  `ToolExecutorBuilder` cannot know the engine's policy, so its `agent_send`
  still refuses a hibernated child.
- **`agent_send` to a hibernated child now resumes it** when the engine was
  built with `UnknownSession::Resume` (any hibernated child, whoever
  hibernated it); before, it was always refused. A load your loader refuses
  is the call's tool error. To a closed child it is still refused; the
  message now points at `poll` and a fresh `agent`.

Changed public API (`entanglement-runtime`):

| 0.8 | 0.9 |
| --- | --- |
| `subagent::launch_subagent(..)` / `run_agent(..)` / `agent_send::run_agent_send(..)` | each takes a trailing `finish: subagent::Finisher` (`Finisher::keep()` for the old behaviour) |
| `AgentRegistry::begin_send(poller, child)` | `begin_send(poller, child, resume: bool)`; new `SendOutcome::Resume(tx, started, target)` when `resume` and the child is hibernated — a `match` adds an arm |
| — | `AgentRegistry::retire(session, ChildLifecycle) -> bool`; `subagent::collect_child_turn` returning `ChildTurn { answer, settled }` beside `collect_child_answer` |
