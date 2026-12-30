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
them — cheaply, with dozens of sessions per tenant — and to see afterwards
when that happened.

## Decision

1. **One resolver, one snapshot.** `entanglement-runtime::session_policy`
   defines `SessionPolicyResolver = Fn(&PolicyContext) -> SessionPolicy`.
   `PolicyContext` carries the session id (its tenant prefix, ADR-0211),
   parent, agent, provider and model; `SessionPolicy` carries skills, the
   MCP scope, script libraries (`ScriptLibrary { name, source }`, source
   text only), skill-set names and `Option<ScriptLimits>`. No Rune type is
   in it. The executor keeps the answer as one `PolicySnapshot` per session
   in `SessionPolicies`, and every consumer — `list_skills`, `load_skill`,
   a script launch's skills and limits, `list_mcp`, `mcp_tools`, the `mcp`
   dispatch (one read per call, for both the overlay and the decline) —
   reads that snapshot; the MCP scope is an `Arc<McpScope>` handed out, never
   copied. The resolver must not block, must do no I/O and must not call back
   into `SessionPolicies` for the same session (it runs under that session's
   resolution lock, on the executor's event loop and on call tasks).
2. **Resolved once, at the session's first use.** The executor's fold of
   `SessionStarted` creates the session's entry, unresolved, with no
   resolver call; its first round (`Status::Thinking`) or read resolves it.
   Core sends a pin's or a spawn's binding as a `ModelChanged` right after
   `SessionStarted` (the start carries the model, never the provider), and
   the fold records it before that first resolution — so the context's
   provider and model are the real binding: the last `ModelChanged` (a
   resume's replayed log included), else the agent's pin and the start's
   model, else the engine's `default_provider`/`default_model`. A
   re-emitted start keeps the entry; a resume (which re-emits it after a
   hibernate dropped the entry) starts afresh. A read that beats the fold
   (an embedder's `prewarm` right after a `Spawn`) creates a provisional
   entry; the start takes it over and marks it again, so the provisional
   answer is replaced silently. An id that is not live is answered once
   and never cached, and an entry whose session is no longer live (an end
   the executor missed to broadcast lag) is dropped on its next access or
   sweep. Later `AgentChanged`/`ModelChanged`/`ParentChanged` only update
   the context a re-resolve uses. The entry is dropped on `SessionEnded`
   and `SessionHibernated`.
3. **The old setters describe the default policy.** `skill_resolver` and
   the `McpScopes` resolver become the skills and MCP parts of the policy
   used when no `session_policy` is set — asked like any policy resolver
   (lazily, at the session's first round or read, then once per refresh
   mark), not per call.
   `script_limits` is the engine default a policy's `script_limits`
   overrides per session. With a `session_policy`, the `McpScopes` are
   only the connection cache (a private default one when none is wired,
   which scrubs the built-in catalog's provider key env vars from stdio
   servers, as a head's own cache does); their resolver is not consulted. Either resolver set makes the executor
   serve `load_skill` (ADR-0266). An `McpScopes` holds each engine's store
   weakly — a dropped engine's store and its `Holly` go away — and, shared
   by several live engines, reads each session from the one engine whose
   session it is (live there); an id no single engine owns sees no MCP
   server (fail closed). Eviction (`evict_scope`, a logout) no longer cuts a
   running session off by itself: it keeps its snapshot's scope until a
   refresh, so a logout also refreshes the user's sessions.
4. **Refresh marks; the next use re-resolves.** `SessionPolicies::refresh(session)`,
   `refresh_tenant(tenant)` (ids starting `"<tenant>:"`, a whole segment;
   the tenant is the id's first segment, so a `tenant` with an inner `:` is
   an error — it would miss the tenant's sub-agents)
   and `refresh_all()` only mark snapshots stale — a flag flip each, no
   resolver call, no I/O — and return how many live sessions they marked.
   A refresh racing the first resolution (or a start) is never lost: a
   resolution stores its answer but stays stale when the mark moved while
   it ran.
   A stale session re-resolves exactly once, lazily, when its next round
   starts (`Status::Thinking`) or its next call reads the snapshot; an idle
   session never asks. Re-resolves of one session are serialized and
   stored in mark order, and one whose entry was replaced meanwhile (a
   hibernate and resume) is discarded, so an older answer never overwrites
   a newer one. The handle comes from `Engine::policies()` (or
   `ToolExecutorBuilder::policies()`); there is no wire frame — a policy
   change is the embedder's decision, never a head's. A re-resolve changes
   only what is read per call: the next `list_mcp` lists an added server
   and the next `mcp` call reaches it; a removed one is refused like any
   unknown server (a tool error); the next launch uses the new skills and
   limits. A running script keeps the skills and limits it launched with;
   its `mcp::` calls are dispatched like a model's and read the current
   scope, so a revoked server is refused at once. History is never
   rewritten.
5. **What a refresh never changes.** The advertised tool surface and the
   system prompt are not part of the snapshot: both stay fixed for the
   session's lifetime (ADR-0202, the prompt cache), whatever the policy
   says. Connections are not evicted by a refresh — `evict_scope`/
   `evict_server` stay the embedder's call for a changed endpoint or
   credential under an unchanged scope key.
6. **`PolicyChanged` records when, never what.** A re-resolve whose
   fingerprint differs emits `OutEvent::PolicyChanged { session, seq,
   fingerprint }` on that live session — a persisted content event, so
   replay, resume and audits see when the policy changed. It is emitted
   under the store's lock after a liveness check, so it never follows the
   executor's fold of the session's end; core may still retire the session
   in the instant between that check and the emit, in which case the
   record keeps a real seq on the retired cell (ADR-0239) and lands after
   `SessionEnded` — replay ignores it either way. An unchanged re-resolve
   emits nothing (its fresh snapshot is still stored). A resume whose
   fresh fingerprint differs from the last `PolicyChanged` its replayed
   log holds emits one too. Replay folds the record into nothing: the
   context it rebuilds is the same with or without it.
7. **The fingerprint is a keyed digest.** HMAC-SHA256 (written over
   `sha2`, no new crate) under a per-engine key over a canonical encoding
   of the whole policy — every value length-prefixed, every list
   count-prefixed — MCP headers and tokens included. The key is random per
   engine by default — fingerprints then compare only within that engine's
   lifetime, and a cold resume compares a logged fingerprint made under
   another key (it reports a change) — or set with
   `policy_fingerprint_key` to compare across restarts; `skutter` persists
   one in its managed-state dir (`policy-key`, `0600`). An MCP token store
   counts by its `TokenStore::identity()` (a new defaulted provider method;
   `skutter`'s file store names its path, a `user_scoped` slice appends its
   user), else by its address, which holds only within a process.
8. **Wall-clock limits only tighten.** `ScriptLimits` gains
   `wall_clock: Option<Duration>`, a ceiling under the tool's own
   `timeout` clamp and never under its 1 s floor, so the advertised
   `script` spec (default 5 s, max 30 s; background 120/600 s) stays true
   for every session.

## Consequences

- An embedder answers one question per session and gets one consistent
  view; adding #1020's libraries and #1021's skill sets is a field read
  from the snapshot, not another resolver with its own timing.
- A tenant-wide refresh costs a flag per session; only sessions that run
  again pay a resolver call.
- **Migration:** a `skill_resolver` or MCP scope resolver whose answer
  changes over time no longer reaches a running session by itself — call
  `refresh`/`refresh_tenant` after the change. `skutter` refreshes every
  session after a live `/mcp add`/`remove`.
- A resolver that builds a new token-store `Arc` per call makes every
  re-resolve look changed; build the slice once per user and clone it.
- The starting snapshot is not logged; a resume reports a change only
  against a `PolicyChanged` already in its log. A resume hint lives until
  its session starts or ends, at most 60 s.
- An id that is not live is resolved afresh on every read (never cached).
- A policy without `mcp_scopes` gets a private cache that scrubs no env var
  from stdio servers.
- Prompt inputs are not in the policy: the system prompt is resolved by
  core's `SystemPromptResolver` per turn and pinned for the prompt cache,
  and a refreshable snapshot feeding it would invite exactly the
  mid-session change decision 5 forbids. The existing seam stays.

## Alternatives considered

- **Re-resolve every round or on every call.** Rejected: it is today's
  inconsistency at a finer grain, and a resolver would run on every
  dispatch.
- **Re-resolve eagerly inside `refresh`.** Rejected: a tenant-wide refresh
  would call the resolver for every idle session of the tenant.
- **A wire `InMsg::RefreshPolicy`.** Rejected: an untrusted head must not be
  able to widen a session's reach; the embedder already holds the handle.
- **Carry the policy content in the event, or an unkeyed digest.**
  Rejected: scopes hold credentials and URLs; an unkeyed hash of a weak
  secret can be guessed offline against the persisted log.
- **Emit on every re-resolve, changed or not.** Rejected: it fills the log
  with records that say nothing.
- **Capture a script's MCP scope at launch.** Rejected: a revoked server
  must stop answering a running script too.
