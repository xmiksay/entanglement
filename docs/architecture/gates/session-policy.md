# entanglement Architecture — Session policy snapshot

> Part of [§9 — gates & host tools](../gates-and-host-tools.md). The *why*: [ADR-0270](../../adr/0270-session-policy-snapshot.md) (#1045).

## Session policy — one snapshot per session — [ADR-0270](../../adr/0270-session-policy-snapshot.md) (#1045)

Everything a session may reach beyond its advertised surface comes from one
`SessionPolicy`, resolved by one embedder `SessionPolicyResolver`
(`entanglement-runtime::session_policy`) and kept by the executor as one
`PolicySnapshot` per session in `SessionPolicies`:

| field | read by | `None` / empty means |
| --- | --- | --- |
| `skills: Option<Arc<SkillRegistry>>` | `list_skills`, `load_skill` | the live (global) registry |
| `mcp: Option<Arc<McpScope>>` | `list_mcp`, `mcp_tools`, the `mcp` dispatch (one read per call), a script's `mcp::` namespaces and calls | no MCP server |
| `script_libraries: Vec<ScriptLibrary>` | a script launch's `<library>::` modules and the `list_skills` library listing, on top of the engine's prelude (a same-named one replaces the prelude's; a badly named one, or a name's repeat, is dropped at resolution, logged) — [script libraries](script-libraries.md), ADR-0271 | the prelude only |
| `binding_sets: Option<Vec<String>>` | a script launch's embedder binding modules and the `list_skills` binding listing (an unknown name is skipped, logged) — [script bindings](script-bindings.md), ADR-0272 | the engine's default selection |
| `script_limits: Option<ScriptLimits>` | a script launch (budget, memory, wall-clock ceiling) | the engine default (`script_limits` on the builder) |

The resolver gets a `PolicyContext`: the session id (its tenant is the id's
prefix up to the first `:`, inherited by every sub-agent, successor and
fork — ADR-0211), its parent, agent, provider and model. No Rune type is in
the policy: a library is source text. The resolver **must not block, must do
no I/O and must not call back into `SessionPolicies` for the same session**
— it runs on the executor's event loop and on call tasks, under that
session's resolution lock; answer from memory the embedder keeps current.

### Call order

1. **Start.** The executor folds each `SessionStarted` before anything else
   in its event loop and creates the session's entry there, unresolved — no
   resolver call. A re-emitted start keeps it.
2. **First use.** The session's first round (`Status::Thinking`) or read
   resolves the entry, once. By then the fold has recorded the
   `ModelChanged` core sends right after a pinned or spawned-with-a-model
   start, so the context's provider/model are the real binding: the last
   `ModelChanged` (a resume's replayed log included), else the agent's pin
   and the start's model, else the engine's `default_provider`/
   `default_model`.
3. **Before the start.** A read before that fold (an embedder's
   `McpScopes::prewarm` right after a `Spawn`) creates a provisional entry
   from the engine's directory; the start takes it over and marks it, so it
   re-resolves silently with the start's context. An id that is not live is
   answered once and never cached.
4. **Every call.** Each consumer reads the session's current snapshot: one
   round's `list_skills`, `load_skill`, script launch and `mcp` call all see
   the same policy.
5. **Context changes.** Later `AgentChanged`, `ModelChanged` and
   `ParentChanged` update the context the next re-resolve uses; they do not
   re-resolve.
6. **Refresh.** `SessionPolicies::refresh(session)`,
   `refresh_tenant(tenant)` and `refresh_all()` — from `Engine::policies()`
   or `ToolExecutorBuilder::policies()`, trusted only (no wire frame) —
   only mark snapshots stale and return how many live sessions they marked.
   `refresh_tenant("acme")` (or `"acme:"`) matches ids starting `acme:`,
   never `acme2:`. A tenant is the id's first segment only — sub-agents
   inherit `acme:`, not `acme:team:` — so `refresh_tenant("acme:team")` is
   an `Err` (it would silently miss them); refresh such a group per session.
7. **Re-resolve.** A stale session re-resolves exactly once, at its next
   round start (`Status::Thinking`) or snapshot read, whichever comes
   first; an idle one never asks. One session's resolutions run one at a
   time and land in mark order; one overtaken by a hibernate/resume or a
   start is discarded, and one during which a refresh landed leaves the
   entry stale for the next read.
8. **End.** `SessionEnded` and `SessionHibernated` drop the snapshot; an
   entry whose end the executor missed (broadcast lag) is dropped on its
   next access or the next refresh's sweep. A resume starts at step 1.

### Refresh points

| when | resolver called | `PolicyChanged` |
| --- | --- | --- |
| session start | no — creates the entry | no |
| first round or read | yes, once | only on a resume, when the fresh fingerprint differs from the last one in its replayed log |
| `refresh` / `refresh_tenant` / `refresh_all` | no — marks stale | no |
| next round or call of a stale session | yes, once per mark | when the fingerprint changed |
| an idle stale session | never | no |

### What re-resolves and what is fixed

| re-resolves (from the next round or call) | fixed for the session's lifetime |
| --- | --- |
| skills listed/loaded; script libraries listed and compiled into the next launch | the advertised tool surface (ADR-0202 snapshot) |
| MCP servers listed and callable — a running script's `mcp::` calls included; a removed server is refused as unknown (a tool error) | the system prompt and its `<env>` date |
| script limits of the next launch (a running script keeps its own) | every past call, result and log record |
| binding sets of the next launch, and their listing | the open MCP connections — evicting stays the embedder's `evict_scope`/`evict_server` |

A re-resolve stores its fresh snapshot even when unchanged, and emits a
persisted `OutEvent::PolicyChanged { session, seq, fingerprint }` on the
live session only when the fingerprint changed. The fingerprint is a hex
HMAC-SHA256 under the engine's key over a canonical encoding of the whole
policy (values length-prefixed, lists count-prefixed) — content (secrets
included) enters only the keyed digest, never the event. The key is random
per engine (fingerprints compare only within its lifetime) unless
`policy_fingerprint_key` sets a stable one; `skutter` persists one as
`<state dir>/policy-key` (`0600`, created once under the managed-file
lock). An MCP token store counts by its `TokenStore::identity()` when it
has one (skutter's file store, a `user_scoped` slice of a store that has
one), else by its address — then build a user's slice once and clone the
`Arc`, or every re-resolve looks changed. A `PolicyChanged` is emitted
under the store's lock after a liveness check; core can still retire the
session in between, so in a rare race it lands just after `SessionEnded`
(with a real seq, ignored by replay). Replay folds the record into
nothing, so resumed history is byte-identical with or without it.

### The pre-#1045 setters

With no `session_policy` set, the executor builds the policy from the
per-part setters: `skill_resolver` gives `skills`, the `McpScopes` resolver
gives `mcp`, and the builder's `script_limits` stays the engine default —
each now asked at a session's first round or read (and once per refresh
mark) instead of per call. With a `session_policy`, `McpScopes` is only the
connection cache: wire your own (built over `|_| None`, with your
`secret_env`) or the executor makes a private one that scrubs the built-in
catalog's provider key env vars from a stdio server (fail safe: a key var
only a custom catalog adds needs your own cache). `McpScopes` holds each engine's store
weakly; shared by several live engines it serves each session from the
engine it is live in, and no MCP server to an id no single engine owns.
`evict_scope` (a logout) drops connections only: a running session keeps
its snapshot's scope until a refresh, so log out with both. Either resolver makes the executor serve
`load_skill` (ADR-0266). `ScriptLimits::wall_clock` only lowers the
`script` tool's own `timeout` clamp, never under its 1 s floor. `skutter`
keeps the default policy over its one scope, sets `default_provider`, and
calls `refresh_all()` after a live `/mcp add`/`remove`.
