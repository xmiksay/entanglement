# Gates & host tools §9 — Lifecycle hooks & pluggable policy seams

> Part of the [gates & host tools module](../gates-and-host-tools.md) of the [architecture overview](../../architecture.md).

## 9. Lifecycle hooks — [ADR-0066](../../adr/archive/0066-lifecycle-hooks-as-runtime-interceptors.md) (#199)

User-configured external commands run around tool execution and on prompt
ingress, for policy, telemetry and notifications. Hooks are
**`skutter`'s** (`skutter::hooks`, #964): neither core nor the library
executor runs or knows any hook. They hang off seams every embedder already
has — the pluggable `PermissionResolver` (below) and the `InMsg`/`OutEvent`
fan-out — so no hook seam exists in the library or the protocol; the one
library change is that a resolver's `Deny` carries its reason (`Grade`).

| point | fires | can block? | payload |
| --- | --- | --- | --- |
| `pre_tool_use` | while a call is graded: `HookResolver` wraps `skutter`'s `ModeResolver`, so it runs wherever the executor asks the resolver — every graded model call (the `agent`/`agent_send` gate and `propose_plan` included), a script's launch and each nested binding call, a redirect hop's in-call grade | **yes** — a non-zero exit grades the call `Deny` carrying the hook's reason: the tool neither prompts nor runs and the model gets `tool X blocked by pre_tool_use hook: <output>` (as in 0.7), not the mode-deny text; the reason is also logged (`warn`) | `{event, session, tool, input}` |
| `post_tool_use` | after a tool call ran. `skutter`'s own tools run it inside the call, before their result returns (#968, `hooks::wrap_host_tools`), a script's calls to them included; any other registered tool (an MCP server's) fires it on the `ToolOutput` of a call the runtime ran (`ToolExec`, matched by `(session, request_id)`, with a measured `duration_ms` — ADR-0176's "it ran" mark; `update_tasks`'s ack is the one unmeasured run). A refused call fires nothing, nor does a call declined at the door by argument validation. The executor's own routes fire nothing, as in 0.7: `agent`, `agent_send`, `poll`, `ask_user`, `propose_plan`, `request_mode`, the `script` launch and the discovery tools but `load_skill` | no — observe-only (exit code logged, never fed to the model); it cannot rewrite the result | `{event, session, tool, input, output, is_error, exit_code}` — `tool` the graded name (`read_raw` → `read` inside the root, as for `pre_tool_use`); `input` as the executor ran it: a `/cd` session's relative path arguments joined onto its workdir before the tool runs (`path_grading::rewrite`, as `pre_tool_use` grades it), since the hook runs from the project root; `is_error` (#636, ADR-0176) is the same structured classification that rides `OutEvent::ToolOutput`; `exit_code` (#681, ADR-0186) is the observed process exit status for `bash` (JSON `null` for every other tool and for a killed process) |
| `user_prompt_submit` | on an inbound `InMsg::Prompt` (run when the first event it causes arrives) | no — observational | `{event, session, prompt}` |
| `session_start` | on `OutEvent::SessionStarted` — every session, root or child, incl. a compaction successor and each session a resume re-announces | no | `{event, session, source, parent, predecessor, agent, model, root}` — `source` is `resume` when an `InMsg::Resume`'s records name the id, else `compact` when it has a `predecessor`, else `fresh` |
| `session_end` | on `OutEvent::SessionEnded` / `SessionHibernated` | no | `{event, session, reason, parent, agent}` — `reason`: `hibernated`, `compacted` (the source after its `Compacted`), else `closed` |
| `stop` | a **root** session's turn finished: its `Done`, classified by the `Status` core always emits right after it | no | `{event, session, reason, error, parent, agent}` — `reason`: `completed` \| `error` (`error` carries the turn's last `Error` message). A `Stop`-cancelled turn emits no `Done`, so it fires nothing; neither does a manual `/compact`'s closing `Done` |
| `subagent_stop` | the same, for a session spawned with a `parent` (instead of `stop`) | no | as `stop`; `parent` is the spawning session, `agent` the child's profile |
| `pre_compact` | on `OutEvent::Compacted` — the source's last content event, before the successor starts and the source retires | no | `{event, session, kind, kept, summary}` — `kind`: `manual` \| `auto` \| `prune` |
| `notification` | an approval parked (`OutEvent::ToolRequest`) or an `ask_user` question parked (`OutEvent::UserQuestion`) | no | approval: `{event, session, kind: "approval", request_id, tool, input, message}` (+ `ENTANGLEMENT_TOOL_NAME`); question: `{event, session, kind: "question", request_id, questions, message}` |

**Why only `pre_tool_use` blocks.** Every other point is derived by a
subscriber from frames core or the executor already acted on, so there is
nothing left to veto — and core stays policy-free (ADR-0066). That holds
even for `pre_compact`, the one that sounds like a gate: since
[ADR-0205](../../adr/archive/0205-every-compaction-forks-a-successor-session.md) every
compaction forks and never rewrites the source log, so a hook has no history
to rescue first. `pre_tool_use` blocks only because the grade is already a
pluggable decision every call passes.

- **Config:** the `hooks:` section of the layered user config (§ADR-0047/#172),
  deep-merged like any key. The library carries it through unparsed
  (`Config::hooks`, a `serde_yaml::Value`); `skutter` parses it with
  `Hooks::parse` at startup (`main.rs`, before any subcommand) into nine
  `Vec<HookSpec>` (one per point), `deny_unknown_fields`-validated, so a typo
  is still a loud startup error. A `HookSpec` is `{command, tools?,
  timeout_secs?}`; `tools` is an optional name-filter for the tool hooks
  (empty ⇒ every tool), ignored by every other point. Empty section ⇒ no
  hooks (the norm).
- **Execution:** each hook is an `sh -c <command>` child fed the JSON payload on
  stdin and given `ENTANGLEMENT_HOOK_EVENT` / `ENTANGLEMENT_SESSION_ID` /
  `ENTANGLEMENT_TOOL_NAME` (tool hooks and an approval `notification`) env
  vars, with `secret_env`'s hidden vars scrubbed. It runs under
  `timeout_secs` (default 30) in its **own process group**, reusing the exec
  tools' containment (`entanglement_runtime::exec`, §8/#168) so a hook that
  spawns children can't orphan them. A timeout or a spawn failure counts as a
  **failure**, so a `pre_tool_use` hook that can't launch **fails closed**
  (denies the call) rather than letting it through.
- **`pre_tool_use` is a grade.** `HookResolver` returns
  `Grade::deny(reason)` on a veto, and the executor hands that reason to the
  model in place of the mode-deny text (below). The executor asks the
  resolver once per session in a call's ancestor chain, with a
  `ResolveCtx` naming the session being graded and the calling session
  (#936); the hooks run only on the caller's own ask, so a sub-agent's call
  runs them once, with `ENTANGLEMENT_SESSION_ID` naming the session that
  made the call. A
  `Control` tool that bypasses grading (the discovery tools, `ask_user`,
  `update_tasks`, …) never reaches it. The hook sees the
  call's **grade identity**, not the raw call: `read_raw`/`glob_json`/
  `grep_json` arrive as `read`/`glob`/`grep` (an out-of-root `read_raw`,
  which only fails, as itself), a `Tool::call_grading` override
  as its target, a `script` launch with its root-rewritten graded input — so a
  `tools:` filter (and `ENTANGLEMENT_TOOL_NAME`) must name the graded tool.
- **`post_tool_use` runs inside `skutter`'s own tools (#968).** Each host
  tool runs its hooks before its result returns, so a formatter
  (`prettier --write` on `write`/`edit`) finishes before the agent's next
  call — a script's writes included, since a binding calls the same tool.
  Calls in one batch run concurrently, so two calls of the same batch on
  one file can still interleave. An MCP tool's `post_tool_use` still runs
  on the watcher after the result folded back, racing the agent's next
  call: keep a workspace-changing hook to `skutter`'s tools.
- **Changed from 0.7 (signed off on #964).** Each follows from decision B
  (no hook seam in the executor): (b) the per-ancestor `pre_tool_use` runs,
  fixed by #936 (above); (c)/(d) — `post_tool_use` skipping a script's nested
  calls and running after the result folded back — held between #964 and
  #968 and now remain only for an MCP tool's call. `pre_tool_use` also runs
  on `propose_plan` and redirect-hop grades and matches the graded name
  (above), since the hook is the resolver. (a), the veto reason, is kept:
  a resolver's `Deny` carries it.
- **Wiring (`boot.rs`):** `skutter` builds the `ModeResolver` itself and
  hands `Engine::builder` `HookResolver::new(mode_resolver, hooks)` as its
  resolver when any `pre_tool_use` command exists (wrapped in turn
  by the escape-root check, [§8](host-tools.md)), and re-registers its host
  tools behind their `post_tool_use` hooks (`hooks::wrap_host_tools`) when
  any exists. `hooks::spawn`
  subscribes the outbound stream and the inbound fan-out synchronously
  (before any prompt can race them) when any other point has a command, and
  returns the watcher's handle, aborted with the other services. A pure
  `Tracker` folds frames into firings (draining buffered inbound frames
  before each event — the supervisor fans a `Prompt`/`Resume` out before
  handling it, so it is always seen ahead of the events it causes), and two
  sequential workers run them — one for `post_tool_use`, one for every other
  point — so hooks fire in event order within each while a slow hook never
  lags the subscription, and a batch of slow `post_tool_use` hooks never
  delays an approval `notification`. The order *between* a `post_tool_use`
  and another point's firing is not kept. Firings are best-effort under a
  broadcast lag: dropped events fire nothing, and a pending turn end is
  forgotten rather than misclassified. Engine-internal LLM calls (aux
  models: `summarize`/`session_title`/`narrate`) open no session and so
  fire nothing; a spawned child is an ordinary session and does. The
  skipped routes are a copy (`ROUTE_TOOLS`) of the runtime's private
  `Intercept::classify` plus `request_mode`; a note there keeps them in
  step.

### Pluggable policy seams — `PermissionResolver` + `GrantStore` — [ADR-0079](../../adr/archive/0079-pluggable-permission-resolver-and-grant-store.md) (#311)

The executor hard-codes *no* policy source. `Engine::builder(llm, tools,
resolver: Arc<dyn PermissionResolver>, sink).grants(Arc<dyn GrantStore>)`
(#935; traits in `entanglement-runtime::policy`) drives two trait objects, so a multi-tenant
embedder that stores rules per user in its own DB swaps both without forking the
~350-line executor — keeping the shared interception ladder, spawn bounds,
`script`, and plan/tasks tools.

- **`PermissionResolver::resolve(ctx, tool, input) → Grade`** decides one
  session's `Allow|Ask|Deny` grade (async — a real embedder hits a DB, and the
  ladder already runs in a detached task). `ResolveCtx` (#936) carries the
  `session` being graded, the `origin` session that made the call (a
  resolver with a per-call side effect runs it when `ctx.is_origin()`), and
  the call's `capabilities` (ADR-0249 `Tool::call_grading`'s per-call ones,
  else the declared ones of the tool in the registry the call dispatches
  against, else a runtime-owned tool's own — one fallback, in
  `resolve_effective`, so the dispatch gate, the `script` launch, a
  redirect hop's grade and `propose_plan`'s gate all fill it; `None`: an
  unknown tool, or a hand-built `ResolveCtx::new`) and that registry itself,
  `tools` — the call's snapshot, which alone holds a session scope's MCP
  tools and a script run's embedder bindings, so a resolver reads a tool's
  permission argument there (ADR-0272). A `Grade::Deny(Some(reason))`
  reaches the model verbatim as the call's result — from the dispatch gate,
  the `script` launch and `propose_plan`; a redirect hop's refusal quotes it —
  in place of the `denied by mode … use /mode to switch` text a `Deny(None)`
  gets (#964);
  across the ancestor chain the first deny, leaf first, gives the reason.
  It runs **where the mode/base resolution ran before**, but the sub-agent
  ancestor clamp (ADR-0024) and spawn bounds stay in the ladder **on top
  of** it: the executor snapshots the call's ancestor chain
  (`permission::ancestor_chain`) in the loop and takes the least-privileged
  resolver grade across it (`resolve_effective`), so a tenant rule can
  never widen a child beyond its parent. A `GrantStore` grant then
  upgrades a resolved `Ask` to `Allow`. A `Grade::Ask(Some(AskReason { text,
  card }))` — a resolver that asks for its own reason, as `skutter`'s
  escape-root check does for a path outside the root (#968) — puts `text`
  and the `CardReason` on the approval card (a plain `Ask(None)` card says
  the mode graded it `Ask`); a reasoned `script` launch is refused when its
  card times out, where a plain one runs Ask per command. Across the chain
  a reasoned `Ask` replaces a plain one, so the card says why. The executor
  wraps every resolver, default or custom, in the agent narrowing (#936,
  `policy::AgentNarrowing`): the graded session's agent `disallowed_tools`
  deny a matching call on top of the resolver's grade, with a reason naming
  the agent.
- **`GrantStore`** persists + reads "always allow" grants (§ agents-and-permissions
  #174). `record(session, tool, arg, scope, mode)` is async so an `ApprovalScope::Always`
  can hit a DB; `is_granted(session, tool, arg, mode)` is a sync fast check. Both
  take the mode the grant was earned in, and a grant matches only that mode
  (ADR-0207 §8). A multi-tenant store writes its
  "always" rule to the DB and resolves later reads through its own resolver, so its
  `is_granted` can return `false`.
- **Defaults (byte-identical CLI):** `ModeResolver` grades from the session's
  permission **mode** (ADR-0207 stage 4), not its `Agent` — it reads the
  `Arc<Mutex<session→mode map>>` the executor folds `OutEvent::ModeChanged`
  into, resolves the tool's declared `Capability` against the mode's rules, and
  clamps the result to the config ceiling internally, so `resolve_effective`'s
  outer chain-fold needs no separate `clamp_to_base` call. The grant default
  is `InMemoryGrantStore`; `skutter` passes its file-backed
  `state::FileGrantStore` (#966). Every `script`
  binding call grades through this *same* resolver + ancestor chain — it runs
  the executor's own dispatch seam (ADR-0227).

### Dynamic `ToolRegistry` — `SharedRegistry` — [ADR-0096](../../adr/archive/0096-dynamic-toolregistry-sharedregistry.md) (#372)

`Engine::builder`'s (and `ToolExecutor::builder`'s) required `tools` argument is a `SharedRegistry`
(`Arc<std::sync::RwLock<ToolRegistry>>`, `ToolRegistry::shared()`), not an owned
`ToolRegistry` — the seam a head's live tool change needs to mutate the
dispatch table without restarting the engine (MCP tools never enter it: a
session's scope overlays them per call, #941). An owned registry converts with
`.shared()` (mirroring `.agents(catalog)` vs `.live_agents(shared)` for the
agent catalog). The builder's grant store defaults to **in-memory**
(`InMemoryGrantStore`, #747/#966 — the library never reads or writes a grants
file); `skutter` passes the file-backed `state::FileGrantStore` from its
`state::Stores` (built once at boot, with the MCP token store)
to persist `Always` grants.
`ToolRegistry` itself gains `unregister`/`unregister_prefix`/`contains`/
`names` alongside `register`.

Each `ToolExec` dispatch takes a brief **synchronous** read lock and clones an
owned snapshot before spawning its detached task — `std::sync::RwLock`, not
`tokio::sync`, because `EngineConfig.tool_spec_resolver`
([ADR-0076](../../adr/archive/0076-per-session-dynamic-tool-specs.md)) is a plain sync
`Fn` consulted on the turn's hot path and must never block on I/O; a
`tokio::sync::RwLock` would force that closure into `blocking_read` or break
0076's no-async contract. `Engine::builder`'s default resolver (#935) reads through the
same `SharedRegistry` handle it hands the executor, reproducing
`cfg.tool_specs`' composition: registry tools plus the executor's own route
specs that aren't `ToolRegistry` entries (`discover::runtime_owned_specs(&registry)` —
`update_tasks`/`ask_user`/`poll`/`script` (listing the registry's script
bindings, #933)/discovery/`mcp`/… — and
`subagent::agent_specs`), sorted by name and deduped.
The resolver keeps the registry tools that set **`Tool::advertised`** (plus
every route spec) and snapshots that one surface per session ([ADR-0226](../../adr/archive/0226-one-advertised-surface-mcp-envelope-registered-is-available.md), §One advertised surface in [one surface](one-surface.md)) — script-only
built-ins stay registered and dispatchable, just absent from the advertised
array, and MCP tools are dispatchable through the session's scope.
Because core advertises the resolver's output verbatim now — there is no
more per-agent mask, and the session's permission mode enforces
only at dispatch — **this resolver is the only thing
that shapes a session's surface**: a spec missing here is a spec no model ever
sees. That is exactly the shape of ADR-0190's Bug 1, where `poll_spec()` was
absent from the roster and vanished from every real head while tests, which run
off the static `tool_specs` fallback, stayed green.

---

Previous: [§8 — Script launch, trust & background runs](script-launch.md) · Next: [§10 — MCP client: transports, OAuth, scopes & proxy](mcp.md)
