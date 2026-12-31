# Embedding §5–§7 — Approvals across restart, MCP & multi-user

> Part of the [embedding guide](../embedding.md).

## 5. Approval-across-restart semantics

A turn that ends on tool calls **parks** as explicit session state
(`Session.turn: Option<TurnState>`,
[ADR-0061](../adr/archive/0061-parked-turn-state-batch-tool-resolution.md)) rather than
living only on an async stack — this is what makes it safe to persist a
mid-turn session and pick it up later, in a different process, after a crash
or a deploy. Three things follow that a custom executor/resolver must honor:

- **Re-offer on resume, at-least-once.** `Holly::resume` re-emits every
  pending call as a fresh `ToolExec` (same `request_id`, new `seq`). If your
  previous process instance already ran that call and the result never made it
  to your (possibly async/batched) sink, it runs again after resume — your tool
  implementations must tolerate a repeat, or dedupe themselves.
- **Idempotency is keyed on `request_id`, not the tool + args.** The reference
  executor tracks an in-flight `HashSet<String>` per session and skips a
  `ToolExec` whose `request_id` it's already running
  ([ADR-0071](../adr/archive/0071-parked-turn-reoffer-timer.md)) — this is what makes the
  *in-process* re-offer timer (60s of silence on a parked turn) safe without a
  restart. A custom executor needs the equivalent: track in-flight
  `request_id`s yourself if you don't reuse `Engine::builder`'s
  executor as-is.
- **Single-instance assumption.** Nothing in the protocol coordinates *two*
  processes racing to resolve the same parked turn — `Holly::resume` assumes
  the caller is the sole authority resuming that session id. If your deployment
  can run more than one instance against the same store, you need your own
  lock/lease per session id before calling `resume`; entanglement doesn't
  arbitrate that for you.

**`Holly::hibernate` is the embedder-driven counterpart to all of this**
([ADR-0077](../adr/archive/0077-session-hibernation-evictable-resumable.md)): it tears
down a session's in-memory state — same as a crash, but on purpose, to cap
memory across many idle tenants — without tombstoning the id, so a later
`resume` rebuilds it from your log exactly like the restart path above,
re-offering any pending call the same way. `EngineConfig.idle_ttl`
([ADR-0090](../adr/archive/0090-idle-ttl-auto-hibernation.md)) automates the sweep if you'd
rather not call `hibernate` yourself.
[`examples/embedded_lifecycle.rs`](../../entanglement-runtime/examples/embedded_lifecycle.rs)
drives the whole `hibernate` → `pair_records` → `resume` → continue round-trip
against its own `RecordSink`.

## 6. Attaching MCP servers

An embedder attaches MCP servers one way only (#941): an `mcp::McpScopes`
handed to `Engine::builder(..).mcp_scopes(scopes)`. Its resolver maps
each session to an `McpScope` — a cache key, a server set in the config
`mcp:` shape (`McpServerConfig`: `command` XOR `url` picks the transport,
[ADR-0080](../adr/archive/0080-mcp-streamable-http-transport.md); per-server
`headers`, an `oauth:` block, `capabilities:` hints) and an optional
credential slice. Nothing connects until a session's first `mcp_tools` read,
`mcp(...)` call or `script` run naming a server
([ADR-0067](../adr/archive/0067-mcp-client-as-runtime-tool-provider.md),
[ADR-0226](../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)),
which connects it for that scope over the shared endpoint pool. A session
the resolver leaves out sees no MCP server. There is no global roster to fill
and no client to build: the transports, `McpTool` and `McpClient` are
crate-private.

A single-user head returns the same scope for every session:

```rust,ignore
let servers: HashMap<String, McpServerConfig> = my_config.mcp.clone();
let scopes = McpScopes::new(Arc::new(move |_session| {
    Some(McpScope { key: "local".into(), servers: servers.clone(), token_store: None })
}), http_client.clone(), catalog.key_envs());
```

Per-tenant headers or tokens go in the scope's server entries (or its
`token_store`), looked up by the resolver from your own in-memory state —
§7 shows the per-user shape.
Header values are sent **verbatim**: the library never expands a `${VAR}`
from the process env (#1124,
[ADR-0276](../adr/0276-mcp-header-values-are-literal.md)), so a tenant's
stored token `${ANTHROPIC_API_KEY}` is just that string on the wire, never
your server's secret. A secret of your own goes into the header value
already resolved.
[`examples/mcp_scopes.rs`](../../entanglement-runtime/examples/mcp_scopes.rs)
compiles this path in both feature sets on every `make verify` run; set
`MCP_HTTP_URL` to actually connect it to a server.

## 7. Multi-user: per-user providers, permissions, tokens

Multi-user mode is an **embedder API**, and by
[ADR-0181](../adr/archive/0181-userid-leaves-the-runtime-crate.md) the runtime crate
never names `UserId` (`make userid` enforces it): the type lives in
`entanglement-provider` (re-exported by core, riding `InMsg::Spawn { user }`),
and every per-user seam is something *you* implement and hand in. You already
know which user each session belongs to — you chose `user` when you sent the
session's `Spawn` — so keep your own `HashMap<SessionId, UserId>` (or derive
it from a session-id convention like §1's `{tenant}:{uuid}`) and close your
seam implementations over it. Per seam:

- **Providers, API keys, rate limits** —
  [`entanglement_provider::multi_user`](../adr/archive/0184-provider-hosted-multi-user-seams.md):
  implement `UserProviderStore` over your tenant storage and wire
  `build_user_model_resolver(store, http_client)` onto
  `EngineConfig::model_resolver`. Each user gets their own `Catalog` + keys
  (never `std::env`) and their catalog's `limits:`; two users sharing one
  literal key share that key's limiter, as the provider does (#918).
  Providers in your own tables need no catalog at all: build a
  `ProviderEntry` from the row and call `factory_for(&entry, key, &http)`
  (or `resolve_model(&entry, model, key, &http)` inside your own
  `ModelResolver`) — an entry on a known endpoint gets its limits, retries
  and model facts from the crate
  ([catalog §embedder entries](../architecture/provider/catalog.md#embedder-entries-endpoint-facts-from-the-crate), #940).
  To start a session on a user-chosen model, put it on the session's own
  `Spawn` — `model: Some(ModelChoice::new(provider, model))` (#725). It
  resolves through that same resolver under the session's user before the
  first round, wins over the agent's pin, and refuses the spawn with an
  `Error` if it can't resolve. Don't send a follow-up `SetModel` for this (it
  queues behind the initiating prompt, so turn one runs on the default) and
  don't pin a sentinel agent model plus a side map keyed by session — both
  race concurrent creates. An engine `default_model` (#1120) resolves under
  each session's user too, so it must resolve for every user — else leave
  it unset and spawn with a model. A lazy root (an unknown-session
  `Prompt`) resolves it with no user, so a per-user resolver refuses it:
  create each user's root with a `Spawn` carrying its `user` first.
- **Permission ceiling + grants** — implement the #311
  `PermissionResolver`/`GrantStore` traits directly over your session→user
  map ([`examples/embedded.rs`](../../entanglement-runtime/examples/embedded.rs)
  compiles the per-tenant shape). Compose least-privilege the way the
  in-tree resolver does: resolve the process-global profile first, then
  clamp by the user's own ceiling (`PermissionProfile::clamp_to_base`); key
  `Always`-scope grants by the user so one user's grant structurally cannot
  reach another's session (`Session` scope stays per-session — a session
  belongs to exactly one user).
- **Aux-model pins** — no module either
  ([ADR-0183](../adr/archive/0183-narrate-purpose-and-per-user-aux-pins.md)): the
  library has no aux-model registry (#932); resolve your own aux calls'
  per-user pins through your multi-user `ModelResolver` with the user.
  `EngineConfig::aux_llm_resolver` (compaction's `summarize`) is
  engine-wide.
- **MCP OAuth credentials** — implement
  `entanglement_provider::oauth::UserTokenStore` over your storage;
  `user_scoped(store, user)` presents one user's slice as the plain
  per-connection `TokenStore` every auth consumer takes
  ([ADR-0184](../adr/archive/0184-provider-hosted-multi-user-seams.md)). Minting the
  tokens from a web app is `WebFlow`
  ([ADR-0187](../adr/archive/0187-mcp-oauth-web-redirect-flow-for-embedders.md)) — two
  handlers on your own domain:

  ```rust,ignore
  // Handler 1 — "connect kb" button:
  let pending = WebFlow::begin("kb", mcp_url, &oauth_cfg, None,
                               "https://app.example/oauth/mcp/callback",
                               "my-app").await?;
  store_pending(pending.state(), serde_json::to_string(&pending)?); // TTL ~10 min
  Redirect::to(pending.authorize_url())
  // Handler 2 — the callback, possibly on another replica:
  let pending: PendingWebAuthorization = load_and_delete_pending(&params.state)?;
  let auth = pending.complete(&params.code, &params.state).await?;
  user_token_store.save(&user, "kb", &auth)?;
  ```

- **Per-user MCP connections** — `mcp::McpScopes`
  ([ADR-0188](../adr/archive/0188-session-keyed-per-user-mcp-scopes.md), §6)
  routes a session's `mcp__*` calls over that user's own servers and
  credentials (same-named servers across users stay distinct via the
  `(scope key, server)` connection cache). Close an `McpScopeResolver` over
  your session→user map, and hand the `McpScopes` to
  `Engine::builder(..).mcp_scopes(scopes)`. MCP schemas are never
  advertised ([ADR-0226](../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md)), so there is no spec overlay to wire: a
  session's `list_mcp`/`mcp_tools` resolve through its scope and its
  `mcp(...)` calls dispatch over it.

  ```rust,ignore
  let scopes = McpScopes::new(Arc::new(move |session| {
      let user = users.get(session)?;                    // your own map
      Some(McpScope {
          key: user.0.clone(),                           // opaque cache key
          servers: my_db.mcp_servers_of(user),           // the config `mcp:` shape
          token_store: Some(user_scoped(store.clone(), user.clone())),
      })
  }), http_client.clone(), secret_env);
  ```

  The resolver is asked lazily, at a session's first round or snapshot read
  (the MCP part of the default session policy, #1045), and the session
  keeps that scope until
  `engine.policies().refresh(&session)` / `refresh_tenant("acme")` marks it
  stale (it re-resolves at its next round or call) — call one after a
  user's server set changes; keep the resolver non-blocking and free of
  I/O. Build each user's `user_scoped(..)` slice once and clone the `Arc`:
  the store counts by identity in the policy fingerprint, so a fresh one
  per call makes every re-resolve report a change. A
  `session_policy(..)` returns the scope in its `mcp` field instead, and
  the `McpScopes` (built over `|_| None`) are then only the connection
  cache ([tool execution](tool-execution.md#session-policy)). Optionally await `scopes.prewarm(&session)`
  between `Spawn` and the first `Prompt` so `list_mcp` already shows the
  scope's tools (otherwise the first `mcp_tools`/`mcp(...)` connects); call
  `scopes.evict_scope(key)` **and** `engine.policies().refresh_tenant(..)`
  (or `refresh` per session) on logout or whenever a user's server set or
  credentials change (the cache keys on `key` alone) — on logout your
  resolver must also stop returning that user's scope, or the refreshed
  session re-resolves (and reconnects) the same one; or
  `scopes.evict_server(key, server)` when only one server changed —
  `scopes.retire_server(key, server)` when it was removed, so a call still
  holding the old snapshot cannot reconnect it (an explicit
  `scopes.connect` of a scope listing it again lifts that). An `oauth:` server
  whose slice holds no token fails the call with
  ``MCP server `name` requires authorization for this user; …`` — catch that
  string shape to prompt the user through the `WebFlow` handlers above.
  Capability hints (`capabilities:` on a scope's server entries) set each
  MCP tool's capability, and the dispatch hands it to your resolver in
  `ResolveCtx::capabilities` (#941; the call's registry snapshot rides in
  `ResolveCtx::tools`, ADR-0272), so a mode's `read`/`write` class rules
  grade a scope's tools like any other; fold
  `mcp::capability_index(&scope.servers)` into your own per-user
  `PermissionResolver` only if it expands capability-named rules itself.
- **Your own tools with per-call grading**
  ([ADR-0249](../adr/archive/0249-in-process-mcp-servers-and-per-session-skills.md)) —
  register one native `Tool` (e.g. `invoke`) that dispatches to your internal
  hub, and implement `Tool::call_grading(input)` to return the target name and
  capabilities per call: the dispatch ladder grades each call as its target
  (mode rules, grants, approval cards all see the
  target name, not the envelope tool's). To put the tool on the one
  advertised surface, override `fn advertised(&self) -> bool { true }`
  (#965); an unflagged tool stays registered and dispatchable but the
  model is never shown its schema
  ([one surface](../architecture/gates/one-surface.md)).
- **Your own script functions** — embedder binding sets
  ([script bindings](script-bindings.md), ADR-0272): typed Rust handlers
  at `<module>::<fn>`, selected per session by the policy, graded under
  their path. (0.8's host script namespaces are gone, #1132 —
  [migration](migrations/0.8-to-0.9/host-namespaces.md).)
- **Script functions at module paths** (#933, #1019) — the library's
  `script` tool binds no file or process function. Return
  `&'static [tool_binding::ScriptBinding]` from your tool's
  `Tool::script_bindings` and a script calls each as an async function at
  its module path with positional arguments
  (`docs::fetch(path).await?`), each marshalled under its input key (a
  trailing `ScriptArg::Map` carries the optional keys); its `doc` line joins
  the `script` spec. Return a `tool_binding::ScriptCommand` from
  `Tool::script_command` to back `process::Command` with your command tool
  (set `ToolRun::streams` from `run_with_meta` so its `Output` has
  `stdout`/`stderr` apart). A wrapping tool must forward both. Bound the sandbox with
  `EngineBuilder::script_limits(ScriptLimits { instructions, memory })`
  (default 10M / 64 MiB). Details:
  [script surface](../architecture/gates/script-surface.md).
- **Script libraries** (ADR-0271) — named Rune code as data:
  `ScriptLibrary::new("pages", source).with_description(..)`, `source`
  holding only `fn` items. Its `pub fn`s are called as
  `pages::page_length(path).await` and compose your bindings
  (`kb::page_read(path).await?.text.len()`); only those binding calls are
  graded. The prelude every session gets is
  `Engine::builder(..).script_libraries(ScriptLibraries::new(vec![..])?)` —
  `new`/`replace` refuse a name that is no lowercase identifier or is a
  built-in module (`http`, `mcp`, `json`, `fs`, `process`, `host`, `skill`,
  …), and a `replace` reaches the next launch. Per session, return them in
  `SessionPolicy::script_libraries` (they add to the prelude, a same-named
  one replacing it; a repeated name keeps its first entry). A source is
  checked once per hash (read back with `source()`); one that is refused
  or does not compile in a run drops only itself, logged with its name. A
  run compiles in only the libraries its script reaches by a path use of
  the name (`pages::…`), and a name the script defines itself wins over
  the library. `list_skills` lists them with their functions. Details:
  [script libraries](../architecture/gates/script-libraries.md).
- **Per-session skills** — build skills in code with
  `SkillMeta::new(name, description, body)` (a skill is a description
  only — its code is a script library), collect them in a `SkillRegistry`,
  and serve each session its own through one `SkillResolver`:
  `Engine::builder(..).skill_resolver(r)` (or a bare
  `ToolExecutor::builder(..).skill_resolver(r)`) serves `list_skills` and
  `load_skill`. The executor serves `load_skill`
  itself, ahead of any `load_skill` in the registry, so the two never
  disagree; the registry is never written, so engines sharing one
  `SharedRegistry` each keep their own resolver
  ([ADR-0266](../adr/0266-executor-served-load-skill.md), #998). `None`
  falls back to the executor's `.live_skills(live)` (default empty) — set
  it. `Engine::builder` with the default surface advertises `load_skill`;
  with your own `tool_spec_resolver` or a bare `ToolExecutor`, keep a
  `LoadSkillTool` (any variant) registered so it is advertised — the
  executor shadows it at dispatch. Keep the resolver an in-memory lookup.

---

Previous: [§4 — Custom tool execution / policy](tool-execution.md) · Next: [Migration notes](migrations.md)
