# entanglement Architecture — Session policy snapshot

> Part of [§9 — gates & host tools](../gates-and-host-tools.md). The *why*: [ADR-0270](../../adr/0270-session-policy-snapshot.md) (#1045).

## Session policy — one snapshot per session — [ADR-0270](../../adr/0270-session-policy-snapshot.md) (#1045)

Everything a session may reach beyond its advertised surface comes from one
`SessionPolicy`, resolved by one embedder `SessionPolicyResolver`
(`entanglement-runtime::session_policy`) and kept by the executor as one
`PolicySnapshot` per session in `SessionPolicies`:

| field | read by | `None` / empty means |
| --- | --- | --- |
| `skills: Option<Arc<SkillRegistry>>` | `list_skills`, `load_skill`, a script launch's `skill::` libraries | the live (global) registry |
| `mcp: Option<McpScope>` | `list_mcp`, `mcp_tools`, the `mcp` dispatch, a script launch's `mcp::` namespaces | no MCP server |
| `script_libraries: Vec<ScriptLibrary>` | nothing yet — #1020 plugs in here | none |
| `skill_sets: Vec<String>` | nothing yet — #1021 plugs in here | none |
| `script_limits: Option<ScriptLimits>` | a script launch (budget, memory, wall-clock ceiling) | the engine default (`script_limits` on the builder) |

The resolver gets a `PolicyContext`: the session id (its tenant is the id's
prefix up to the first `:`, inherited by every sub-agent, successor and
fork — ADR-0211), its parent, its agent and its model. No Rune type is in the
policy: a library is source text.

### Call order

1. **Start.** The executor folds each `SessionStarted` before anything else
   in its event loop and resolves the session's snapshot there — once. A
   re-emitted start keeps it. A read before that fold (an embedder's
   `McpScopes::prewarm` right after a `Spawn`) resolves provisionally,
   with the parent and agent from the engine's directory, and the start
   replaces it without an event.
2. **Every call.** Each consumer reads the session's current snapshot: one
   round's `list_skills`, `load_skill`, script launch and `mcp` call all see
   the same policy.
3. **Agent/model changes.** `AgentChanged` and `ModelChanged` update the
   context the next refresh resolves with; they do not re-resolve.
4. **Refresh.** `SessionPolicies::refresh(session)`,
   `refresh_tenant(prefix)` and `refresh_all()` — from `Engine::policies()`
   or `ToolExecutorBuilder::policies()` — re-resolve with the stored
   context. Trusted only: there is no wire frame.
5. **End.** `SessionEnded` and `SessionHibernated` drop the snapshot; a
   resume starts at step 1 again.

### What refreshes and what is fixed

| refreshes (from the next call) | fixed for the session's lifetime |
| --- | --- |
| skills listed/loaded, a script's `skill::` libraries | the advertised tool surface (ADR-0202 snapshot) |
| MCP servers listed and callable; a removed server is refused as unknown (a tool error) | the system prompt and its `<env>` date |
| script limits of the next launch (a running script keeps its own) | every past call, result and log record |
| libraries and skill sets (once #1020/#1021 read them) | the open MCP connections — evicting stays the embedder's `evict_scope`/`evict_server` |

A refresh whose fingerprint changed emits a persisted
`OutEvent::PolicyChanged { session, seq, fingerprint }` on that live
session; an unchanged refresh emits nothing. The fingerprint is a hex
SHA-256 over a canonical encoding of the whole policy — content (secrets
included) enters only the digest, never the event. Replay folds the record
into nothing, so resumed history is byte-identical with or without it.

### The pre-#1045 setters

With no `session_policy` set, the executor builds the policy from the
per-part setters: `skill_resolver` gives `skills`, the `McpScopes` resolver
gives `mcp`, and the builder's `script_limits` stays the engine default —
each now asked once per session start instead of per call. With a
`session_policy`, `McpScopes` is only the connection cache (build it over
`|_| None`); either resolver makes the executor serve `load_skill`
(ADR-0266). `ScriptLimits::wall_clock` only lowers the `script` tool's own
`timeout` clamp, so the advertised spec stays true for every session.
`skutter` keeps the default policy over its one scope and calls
`refresh_all()` after a live `/mcp add`/`remove`.
