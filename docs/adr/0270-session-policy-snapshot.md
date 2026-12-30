# 0270. One `SessionPolicy` snapshot per session, refreshed only on request
- Status: Proposed
- Date: 2026-12-30

Amends [ADR-0262](0262-mcp-through-session-scopes.md) (the MCP scope
resolver was asked per discovery read and per dispatch),
[ADR-0261](0261-skills-agents-and-prompts-are-data.md) and
[ADR-0266](0266-executor-served-load-skill.md) (the skill resolver was
asked per `list_skills`/`load_skill`/script launch) and the wire contract
(a new persisted `OutEvent::PolicyChanged`). Absorbs #1043 (per-session
script limits) (#1045, epic #1018).

## Context

An embedder handed the runtime one resolver per concern — skills, MCP
scopes, soon script libraries (#1020), embedder skill sets (#1021) and
script limits (#1043) — each asked at a different time and as often as its
consumer liked. Keeping them consistent was the embedder's job: a tenant
whose MCP servers changed between a `list_mcp` and the next `mcp` call saw
two different worlds in one turn, and nothing in the log said a session's
reach had changed. A multi-tenant host also needs to push a policy change
into running sessions (a revoked server, a new skill) without restarting
them, and to see afterwards when that happened.

## Decision

1. **One resolver, one snapshot.** `entanglement-runtime::session_policy`
   defines `SessionPolicyResolver = Fn(&PolicyContext) -> SessionPolicy`.
   `PolicyContext` carries the session id (its tenant prefix, ADR-0211),
   parent, agent and model; `SessionPolicy` carries skills, the MCP scope,
   script libraries (`ScriptLibrary { name, source }`, source text only),
   skill-set names and `Option<ScriptLimits>`. No Rune type is in it. The
   executor keeps the answer as one `PolicySnapshot` per session in
   `SessionPolicies`, and every consumer — `list_skills`, `load_skill`, a
   script launch's skills and limits, `list_mcp`, `mcp_tools`, the `mcp`
   dispatch — reads that snapshot.
2. **Resolved once, at the session's start.** The executor's fold of
   `SessionStarted` is the one call point; a re-emitted start keeps the
   snapshot, a resume (which re-emits it after a hibernate dropped the
   snapshot) resolves afresh. A read that beats the fold (an embedder's
   `prewarm` right after a `Spawn`) resolves provisionally from the
   engine's directory and is replaced, silently, by the start's.
   `AgentChanged`/`ModelChanged` update the context a later refresh uses;
   they never re-resolve. The snapshot is dropped on `SessionEnded` and
   `SessionHibernated`.
3. **The old setters describe the default policy.** `skill_resolver` and
   the `McpScopes` resolver become the skills and MCP parts of the policy
   used when no `session_policy` is set — asked once per start, not per
   call. `script_limits` is the engine default a policy's `script_limits`
   overrides per session. With a `session_policy`, the `McpScopes` are
   only the connection cache; their resolver is not consulted. Either
   resolver set makes the executor serve `load_skill` (ADR-0266).
4. **Refresh is trusted, explicit and forward-only.**
   `SessionPolicies::refresh(session)`, `refresh_tenant(prefix)` (every
   snapshot whose id starts with `prefix`) and `refresh_all()` re-resolve
   with the stored context; the handle comes from `Engine::policies()` (or
   `ToolExecutorBuilder::policies()`). There is no wire frame for it: a
   policy change is the embedder's decision, never a head's. A refresh
   changes only what is read per call: the next `list_mcp` lists an added
   server and the next `mcp` call reaches it; a removed one is refused
   like any unknown server (a tool error); the next launch uses the new
   skills and limits. A running script keeps what it launched with, and
   history is never rewritten.
5. **What a refresh never changes.** The advertised tool surface and the
   system prompt are not part of the snapshot: both stay fixed for the
   session's lifetime (ADR-0202, the prompt cache), whatever the policy
   says. Connections are not evicted by a refresh — `evict_scope`/
   `evict_server` stay the embedder's call for a changed endpoint or
   credential under an unchanged scope key.
6. **`PolicyChanged` records when, never what.** A refresh whose new
   snapshot has a different fingerprint emits
   `OutEvent::PolicyChanged { session, seq, fingerprint }` on that live
   session — a persisted content event, so replay, resume and audits see
   when the policy changed. The fingerprint is a hex SHA-256 over a
   canonical encoding of the whole policy (secrets included only in the
   digest); the event never carries content. An unchanged refresh emits
   nothing. Replay folds it into nothing: the context it rebuilds is the
   same with or without it.
7. **Wall-clock limits only tighten.** `ScriptLimits` gains
   `wall_clock: Option<Duration>`, a ceiling under the tool's own
   `timeout` clamp, so the advertised `script` spec (default 5 s, max 30 s;
   background 120/600 s) stays true for every session.

## Consequences

- An embedder answers one question per session and gets one consistent
  view; adding #1020's libraries and #1021's skill sets is a field read
  from the snapshot, not another resolver with its own timing.
- **Migration:** a `skill_resolver` or MCP scope resolver whose answer
  changes over time no longer reaches a running session by itself — call
  `refresh`/`refresh_tenant` after the change. `skutter` refreshes every
  session after a live `/mcp add`/`remove`.
- The starting snapshot is not logged, and a resume resolves afresh without
  a `PolicyChanged` even when its fingerprint differs from before the
  hibernate: the log records refreshes of live sessions only.
- Prompt inputs are not in the policy: the system prompt is resolved by
  core's `SystemPromptResolver` per turn and pinned for the prompt cache,
  and a refreshable snapshot feeding it would invite exactly the
  mid-session change decision 5 forbids. The existing seam stays.

## Alternatives considered

- **Re-resolve every round or on every call.** Rejected: it is today's
  inconsistency at a finer grain, and a resolver that does I/O would run on
  every dispatch.
- **Invalidate and re-resolve lazily at the next call.** Rejected for an
  explicit refresh: the `PolicyChanged` record would land at an arbitrary
  later point instead of when the embedder changed the policy.
- **A wire `InMsg::RefreshPolicy`.** Rejected: an untrusted head must not be
  able to widen a session's reach; the embedder already holds the handle.
- **Carry the policy content in the event.** Rejected: scopes hold
  credentials and URLs; a digest answers "did it change" without leaking.
- **Emit on every refresh, changed or not.** Rejected: periodic refreshes
  would fill the log with records that say nothing.
