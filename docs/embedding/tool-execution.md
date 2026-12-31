# Embedding §4 — Custom tool execution / policy

> Part of the [embedding guide](../embedding.md).

## 4. Custom tool execution / policy

### Building the engine — `Engine::builder`

The engine, the runtime tool executor (permission dispatch, approvals, tool
execution) and the persistence tap start from one builder (#935). The four
required inputs go into `Engine::builder(..)` itself; every other knob is an
optional setter with a default, so a knob added in a later release never
breaks your call site. The builder also wires the state the three parts
must share — one agent catalog, the advertising state behind the one
advertised surface, the discovery tools — which an embedder used to keep in
step by hand:

```rust,ignore
use entanglement_runtime::Engine;

let engine = Engine::builder(
    factory_for(&entry, key, &http)?,   // LlmFactory
    tools.shared(),                     // SharedRegistry
    Arc::new(TenantResolver { .. }),    // Arc<dyn PermissionResolver>
    Arc::new(DbSink::new(db)),          // Arc<dyn RecordSink>
)
.agents(catalog)
.grants(Arc::new(TenantGrants { .. }))
.mcp_scopes(scopes)
.idle_ttl(Some(Duration::from_secs(30 * 60)))
.build()?; // Err(ConfigError) for a catalog without `general`
let holly = engine.holly().clone(); // send / subscribe, as before
// …
engine.shutdown().await; // stop the executor, close the engine, drain the tap (≤ persistence_drain, 5 s)
```

The engine knobs forward to the `EngineConfig` field of the same name (a
data knob takes the field's type, `Option` included; a seam the bare value).
`tool_specs` is not a knob: `build` derives it from the registry.

| Engine knob | Default when not called |
| --- | --- |
| `agents(AgentCatalog)` / `live_agents(Arc<RwLock<AgentCatalog>>)` | `AgentCatalog::new()` (the built-in `general` agent only); the engine keeps the catalog it held at `build`, the executor reads every swap |
| `tool_spec_resolver(..)` | the one advertised surface (`tool_advertising::surface`), snapshotted at a session's first round |
| `system_prompt_resolver(..)` | the agent's prompt with its `<env>` date pinned per session (`system_prompt_mode::resolver`) |
| `modes_preamble(Option<String>)` / `mode_ladder(Vec<String>)` | the built-in modes' text and ladder — set both with a custom `mode_table`. The ladder is also what `request_mode` widens along; `build` forwards it to the executor. Only a mode literally named `auto` is never a `request_mode` target — name your allow-all mode `auto` or keep it off the ladder ([ADR-0267](../adr/0267-request-mode-knob-and-configured-ladder.md)) |
| `default_model` / `context_window` / `generation` / `pricing` | none — unpriced, core's flat window, the backend's own knobs |
| `model_resolver` / `generation_resolver` / `aux_llm_resolver` | none — `SetModel` refused, no persisted override, compaction on the session's own backend |
| `reoffer_interval` / `max_turns` / `max_ambiguous_stop_retries` | `Some(60 s)` / 200 / 2 |
| `idle_ttl(Option<Duration>)` / `auto_compact(bool)` | never / `true` |
| `unknown_session(UnknownSession)` | spawn a blank root |
| `file_reverter` / `workdir_resolver` | none — `RevertFiles` / `SetWorkdir` refused |
| `wire_policy(WirePolicy)` | the built-in allowlist |

The executor knobs forward to the `ToolExecutorBuilder` setter of the same
name:

| Executor knob | Default when not called |
| --- | --- |
| `session_policy(SessionPolicyResolver)` | the policy `skill_resolver` and the `mcp_scopes` resolver describe — see [session policy](#session-policy) |
| `live_skills(Arc<RwLock<Arc<SkillRegistry>>>)` / `skill_resolver(..)` / `list_skills_description(text)` / `load_skill_description(text)` | empty registry / none / the neutral default texts — an override is engine-wide, so every session advertises the same bytes; the `load_skill` text reaches only the one the executor serves (a registered `LoadSkillTool` takes `with_description`), and a custom surface gets both from `ToolExecutorBuilder::route_specs()` as its `agent_specs` ([guide skill](../architecture/gates/script-guide.md)). Serve the scripting guide as a skill: `script::guide_skill` ([script bindings](script-bindings.md#what-the-model-sees)). The resolver is asked lazily — at a session's first round or snapshot read, then once after each refresh mark (#1045). With a resolver set the executor serves `load_skill` per session itself, ahead of any registered one, and never writes the registry (#998); without one the registry's `load_skill` runs as before |
| `request_mode(bool)` | on. Off — or with a ladder that has nothing to widen into — `request_mode` is left off the default surface, a call gets a tool error, never an approval card, and the default modes preamble and `propose_plan` description stop naming it (`propose_plan` names it only while `plan` is a target); it stays non-maskable, so this is the one way to drop it (ADR-0267). `EngineBuilder::request_mode_spec()` is what the built engine serves (a snapshot — read it after the last `request_mode`/`mode_ladder` setter) — a custom `tool_spec_resolver` passes it to `build_surface`/`SurfaceSources` rather than a hard-coded `ServedRequestMode::builtin()`. A bare `ToolExecutor` also takes `mode_ladder(Vec<String>)` (never set = the built-in ladder, empty = nothing widens) and hands its own `request_mode_spec()` to `SurfaceSources` |
| `base(PermissionProfile)` | allow-all ceiling (no clamp — same as an absent `permissions:`) |
| `grants(Arc<dyn GrantStore>)` | `InMemoryGrantStore` — `Always` grants last for the executor's lifetime; the library never writes a grants file (#966) |
| `mode_table(Arc<ModeTable>)` | `ModeTable::builtin()`. With your own table set `mode_ladder` and `modes_preamble` too: `build` logs a warning when the ladder names a mode the table lacks, or the preamble is still the built-in modes' text |
| `perm_modes(..)` | a private map. **A resolver that grades by mode must get the same `Arc` via `.perm_modes(..)`** — otherwise the executor folds `ModeChanged` into its private map and your resolver silently grades from a map that never changes; `ModeResolver::new(modes.clone(), ..)` + `.perm_modes(modes)` is the pattern ([`embedded_lifecycle.rs`](../../entanglement-runtime/examples/embedded_lifecycle.rs)) |
| `active(Arc<Mutex<HashMap<SessionId, Agent>>>)` | a private map. The executor folds each session's agent into it from `SessionStarted`/`AgentChanged` (and every `ToolExec`); a resolver that grades by the session's agent must get the same `Arc` — `ResolveCtx` carries no agent |
| `root(PathBuf)` | none — path arguments grade verbatim and plans resolve against the cwd. The library keeps no containment: a tool that must stay inside a root checks it itself or through your resolver (`skutter`'s `host::EscapeResolver` returns `Grade::ask_keyed(..)` for an out-of-root path, #968) |
| `finished_subagents(FinishedSubagent)` | `Keep` — a sub-agent whose answer was collected stays live; `Hibernate` (needs `unknown_session(Resume(..))`, `agent_send` resumes it) or `Close` — see "A finished sub-agent" in [persistence §3](persistence.md) (#1026) |
| `jobs` / `retained` / `scripts` / `plan_files` | private registries (share them with your exec tool/plans watcher if you wire those) |
| `mcp_scopes(Arc<McpScopes>)` | none — no session sees an MCP server; this is the one MCP attach route (#941). Its resolver is asked lazily — at a session's first round or snapshot read, then once after each refresh mark (#1045). With a `session_policy` and no `mcp_scopes`, a private cache scrubs the built-in catalog's provider key env vars from stdio servers |
| `http_gate(Arc<HttpGate>)` | no `http` tool — set it to enable the script `http` module; the builder registers the tool over this gate (ADR-0227). `HttpGate::new(auth, secrets)` takes the lookup its `${VAR}` credentials resolve through (#976); `with_hop_check`/`with_max_bytes` tighten it ([below](#tightening-http--hop-check-and-body-cap)) |
| `workdirs(SessionWorkdirs)` | private — share it with your search tools so they list relative to a session's workdir (ADR-0224) |
| `catalog(Arc<Catalog>)` / `live_catalog(Arc<RwLock<Catalog>>)` | none — `list_models` and `agent`'s `model` validation report "no catalog configured"; a live one is read at each call, so a swap reaches both at once ([provider catalog](provider-catalog.md), #1030) |
| `provider_usable(ProviderUsable)` | `ProviderEntry::is_usable` — keyless or its `key_env` set in the process env; an embedder with keys elsewhere passes its own rule ([provider catalog](provider-catalog.md#swapping-the-catalog-live)) |
| `skill_dirs(Vec<PathBuf>)` / `script_trusted(..)` / `host_namespace(..)` / `binding_sets(BindingSets)` | none — binding sets are typed Rust script functions, graded at the seam ([script bindings](script-bindings.md), ADR-0272) |
| `script(bool)` | on. Off removes the `script` tool entirely (#1029): not advertised, a call gets the unknown-tool error, and no discovery or tool text names scripts — `list_skills` lists no script libraries or bindings (a session policy's own are ignored), `mcp_tools`/`list_mcp` no script names, `poll`/`load_skill` (the served one; pass `LoadSkillTool::script(false)` to a registered one) no script handle or `.rn` run, and you register no guide skill (`script::guide_skill`); the default modes preamble drops its script phrases; the `http` tool is not registered; a mode rule naming `script` stays inert, like one naming any absent tool. Off together with `binding_sets`/`script_libraries`/`host_namespace`/`http_gate`/an explicit `script_limits`, `build` fails with `ConfigError::Conflicting` (a bare `ToolExecutor` warns and ignores them); `script_trusted` still write-protects its folders and is no conflict. A skill preload renders with `SkillRegistry::preload_body_for(name, false)`. A custom `tool_spec_resolver` passes `EngineBuilder::script_enabled()` to `build_surface`/`SurfaceSources` |
| `script_limits(ScriptLimits)` | `ScriptLimits::default()` — the engine default, which a session policy's `script_limits` overrides per session: 10M instructions and 64 MiB of heap per `script` run, no wall-clock ceiling below the tool's own `timeout` clamp; a run that hits either ends with an error naming the bound (#1019, [ADR-0269](../adr/0269-rune-script-engine.md)) |
| `attendance(Attendance)` | private — nobody watches, so a mode's `question_timeout` alone decides. Share it with your heads: a head that answers cards registers a `Watcher` (`watch_all()`, or `watcher()` + `attend(&session)`) for as long as it is attached, and that session and its sub-agents then park every `Ask` with no deadline (ADR-0247); pass the same value to `serve::router` |

`engine.advertising()` is the shared advertising state, for a head that
shows which tools a session was advertised.

**The lower layer stays public.** `Holly::spawn(EngineConfig)`,
`tool_runner::ToolExecutor::builder(&holly, tools)` (the same executor
setters plus `discovery`/`resolver`, `.spawn()`) and
`persistence::spawn_persistence_subscriber_with_sink` are what the builder
composes. Reach for them only for a head that runs its own tool execution
or none; the integration suites drive them to test one part in isolation.

**Persisted grants are the head's.** The library keeps grants in memory; a
head that wants `Always` approvals to outlive the process implements
`GrantStore` over its own storage and passes it — `skutter` passes its
file-backed `state::FileGrantStore` (the managed `grants.yml`) from the
`state::Stores` it builds at boot. The same holds for MCP credentials: a
scope's `token_store` is whatever `TokenStore` the head hands it
(`mcp::InMemoryTokenStore` keeps them in memory). The server set answering
`McpList`/`McpAdd`/`McpRemove`/`McpAuth` — frames of `skutter`'s own
protocol, not the engine's (#939) — live add/remove and the OAuth
browser/device flows are `skutter`'s (`skutter::mcp`, #932); an embedder
attaches servers only through `McpScopes` (#941), and a head that manages
servers live changes what its resolver returns, then calls
`evict_server`/`evict_scope` (and `McpScopes::connect` to try a server at
once).

**Undo/rewind is the head's** ([ADR-0212](../adr/archive/0212-undo-rewind-via-per-write-file-backups.md)).
The library only scopes each dispatched call with its `ToolExec` seq
(`exec_scope::current_exec_scope`), so an embedder's file tools can tie a
change to its log record. `skutter`'s per-write backups (`skutter::file_backup`,
#932) are the worked example: its host tools record each write before it
lands, and it hands the engine builder the matching `file_reverter`, which
answers `InMsg::RevertFiles`; with no reverter every `RevertFiles` is a
recoverable `Error` (with a custom `RecordSink`, write your own `FileReverter`).

**Session working directories are opt-in too** ([ADR-0224](../adr/archive/0224-session-working-directory.md)).
Give the builder a `workdir_resolver` (the `/cd` validator — `skutter`'s is
`host::workdir::resolver`, which keeps a directory inside the root unless an
escape-root grant covers it) and share one `SessionWorkdirs` between your
search tools and the executor; with no resolver every `SetWorkdir`/
`Spawn.workdir` is refused:

```rust,ignore
let workdirs = SessionWorkdirs::default();
let tools = my_tools(root.clone(), workdirs.clone());
Engine::builder(llm, tools.shared(), resolver, sink)
    .workdir_resolver(my_cd_resolver(root.clone()))
    .root(root)
    .workdirs(workdirs) /* … */;
```

Wrap your own call dispatch in `exec_scope::with_exec_seq(tool_exec.seq, ..)`
if you don't use `ToolExecutor` — that is what places a change in its turn
when request ids repeat.

**Forking needs no wiring** ([ADR-0223](../adr/archive/0223-non-compacting-session-fork.md)).
Send `InMsg::ForkSession { session, at_turn }` over `Holly::send` (it is
wire-refused). The fork announces itself with `SessionStarted` and then
`SessionForked`, which carries its seed history, so whatever sink you use
already persists a fork log that replays exactly. A `{tenant}:` prefix carries
over: the fork's id is minted in its source's lineage.

**Migrating from a hand-wired engine** (0.7 → 0.8): the
`EngineConfig { .. }` + `Holly::spawn` + `ToolExecutor::builder(..).spawn()`
+ `spawn_persistence_subscriber_with_sink` quartet becomes one builder
chain; the positional `spawn_tool_executor{,_with_policy}` are gone — see
[engine builder](migrations/0.7-to-0.8/engine-builder.md).

### Session policy

One `SessionPolicyResolver` answers everything a session may reach — its
skills, MCP scope, script libraries (#1020), binding sets (#1021) and script
limits — in one call, made lazily at the session's first round or snapshot
read (never at its start); the executor keeps the answer
as one snapshot every consumer reads. The resolver must not block and must
do no I/O ([ADR-0270](../adr/0270-session-policy-snapshot.md),
call order and refresh points in
[session policy](../architecture/gates/session-policy.md)):

```rust,ignore
use entanglement_runtime::session_policy::{PolicyContext, SessionPolicy};

let engine = Engine::builder(llm, tools, resolver, sink)
    .mcp_scopes(McpScopes::new(Arc::new(|_| None), http, secret_env)) // connection cache only (optional)
    .script_limits(ScriptLimits::default())                           // the engine default
    .default_provider(Some("zai".into()))                             // ctx.provider when unpinned
    .policy_fingerprint_key(secret_bytes)                             // optional: stable across restarts
    .session_policy(Arc::new(move |ctx: &PolicyContext| {
        let tenant = tenants.of(&ctx.session);                        // the `{tenant}:` prefix
        SessionPolicy {
            skills: Some(tenant.skills.clone()),
            mcp: Some(tenant.mcp_scope.clone()),                     // an Arc<McpScope>, built once
            script_limits: tenant.limits_for(&ctx.agent, ctx.provider.as_deref()),
            ..SessionPolicy::default()
        }
    }))
    .build()?;

// After a tenant's policy changed (trusted only — there is no wire frame):
let marked = engine.policies().refresh_tenant("acme")?;  // or refresh(&session), refresh_all()
```

A refresh only marks the matching live sessions stale and returns how many
it marked — no resolver call. A logout needs one too: `evict_scope` drops
connections, but a running session keeps its snapshot's scope until it
re-resolves. The resolver must not call back into `engine.policies()` for
the session it answers (it runs under that session's resolution lock). Each stale session re-resolves once, at its
next round or tool call; an idle one never does. From then a new MCP server
is listed and callable (a running script's `mcp::` calls included), a
removed one is refused as unknown, the next script launch takes the new
skills and limits. The advertised surface and the system prompt never
change mid-session. A re-resolve whose fingerprint changed emits a persisted
`OutEvent::PolicyChanged { fingerprint }` (a keyed HMAC digest, no
content); an unchanged one emits nothing. The default key is random per
engine, so fingerprints compare only within one engine's lifetime; set
`policy_fingerprint_key` to compare them across restarts. Without a
`session_policy`, `skill_resolver` and the `McpScopes` resolver form the
default policy — each asked at a session's first round or read, so an
answer that changes later needs a refresh too. Without `mcp_scopes`, a
session policy gets a private connection cache that scrubs the built-in
catalog's provider key env vars (`ZAI_API_KEY`, `OPENAI_API_KEY`, …) from
stdio servers and shares no endpoint state across processes — an embedder
whose catalog adds key vars wires its own `McpScopes` with its full
`secret_env` (e.g. `catalog.key_envs()`).

### Tightening `http` — hop check and body cap

The script `http` module always runs the built-in checks on every hop
(the script's request and each of at most 5 redirects): the SSRF guard
(public addresses only, re-validated per hop, enforced again by the DNS
resolver at connect time) and the session's grading of the hop as a fresh
`http` call — on a redirect the guard first, on hop 0 the dispatcher's
grading first. Two `HttpGate` setters let an embedder with its own outbound
policy tighten that ([ADR-0268](../adr/0268-http-gate-hop-check-and-body-cap.md)):

```rust,ignore
let gate = HttpGate::new(auth, secrets)
    // Runs per hop, always last: after the SSRF guard and the grading.
    .with_hop_check(|hop: &HttpHop<'_>| {
        if hop.url.starts_with("https://api.example.com/") {
            Ok(())
        } else {
            Err(format!("hop {} leaves the allowlist", hop.index))
        }
    })
    .with_max_bytes(5 * 1024 * 1024); // default 256 KiB
```

- **`with_hop_check`** — a synchronous `Fn(&HttpHop<'_>) -> Result<(), String>`
  closure (to share one policy object across gates, move an `Arc` of it into
  the closure). `HttpHop` (`#[non_exhaustive]`) carries the
  hop's `method`, its normalized `url`, its `index` (0 = the script's own
  request, `n` = the n-th redirect) and the calling `session` when the call
  runs under an executor; `HttpHop::new(method, url, index, session)` builds
  one to unit-test your closure. It is consulted only for a hop the built-in checks
  let through, so it can refuse but never allow what they refuse.
  `Err(reason)` fails the call with a tool error naming the embedder's http
  policy and `reason` — the script gets it as an `Err`; it is never turned into
  an approval card. Hop 0 is checked when the tool runs, *after* the
  dispatcher graded the call: in a mode that asks, the user may approve a
  card for a request your check then refuses. Mirror the policy in the
  session's rules (an `http(...)` deny) if users should never see such a card.
- **`with_max_bytes`** — the response body cap; a longer textual body is cut
  with a `[response cut at N bytes]` note. Clamped to
  `1..=web_fetch::HARD_MAX_BYTES` (10 MiB): 0 becomes 1, anything above
  10 MiB becomes 10 MiB. `max_bytes()` reads the effective value. The cap is the `http` tool's
  alone: a script has no string cap to follow it (`HttpGate::longest_result`
  is removed, #1019, [ADR-0269](../adr/0269-rune-script-engine.md) §9), so
  the 5 MiB above reaches the script whole as long as the run stays within
  its memory limit (`script_limits`, default 64 MiB).

**Or replace the tool.** A policy that needs more than a sync yes/no per hop
(async lookups, DNS pinning of its own, response headers) registers its own
tool named `http` (`tool_names::HTTP_TOOL`, `Capability::Exec`) instead of
setting `http_gate`, built on `entanglement_core::web_fetch::WebFetcher::request`:
the same SSRF-guarded resolver, at most 5 redirects, a `max_bytes` clamped to
10 MiB, an async `check_hop(method, url)` per redirect (called once
the SSRF guard passed the target; `web_fetch::validate_target` runs the same
URL check for the first hop) and a per-hop `credentials(url)` seam. You then
own credential injection, scrubbing and the once-per-host approval the gate
gives `HttpTool`. See
[ADR-0268](../adr/0268-http-gate-hop-check-and-body-cap.md).

### The policy seams

The builder's required `resolver` and its `.grants(..)` (#311,
[ADR-0079](../adr/archive/0079-pluggable-permission-resolver-and-grant-store.md)) are the
seam: two trait objects instead of the CLI's file-backed defaults, so a
per-tenant DB-backed policy plugs in without forking the executor
(spawn bounds, `script`, the plan/tasks tools all stay shared). A
resolver can also wrap another to add a veto — `skutter`'s `pre_tool_use`
hooks are exactly that (`skutter::hooks::HookResolver`, #964):

```rust
/// The session being graded, the session that made the call, and the
/// call's capabilities and dispatching registry. `#[non_exhaustive]`: build
/// one with `ResolveCtx::new(session)` + `with_origin`/`with_capabilities`/
/// `with_tools`.
#[non_exhaustive]
pub struct ResolveCtx<'a> {
    pub session: &'a SessionId,
    pub origin: &'a SessionId,
    pub capabilities: Option<&'a [Capability]>,
    pub tools: Option<&'a ToolRegistry>,
}
#[async_trait]
pub trait PermissionResolver: Send + Sync {
    async fn resolve(&self, ctx: &ResolveCtx<'_>, tool: &str, input: &str) -> Grade;
}
/// `Allow | Ask | Deny(Option<String>)`; `From<Permission>`.
pub enum Grade { Allow, Ask, Deny(Option<String>) }
#[async_trait]
pub trait GrantStore: Send + Sync {
    fn is_granted(&self, session: &SessionId, tool: &str, arg: Option<&str>, mode: &str) -> bool;
    async fn record(
        &self,
        session: &SessionId,
        tool: &str,
        arg: Option<&str>,
        scope: ApprovalScope,
        mode: &str,
    );
    fn forget_session(&self, session: &SessionId);
}
```

`mode` is the permission mode the approval was earned in. The executor passes
the mode the call was graded under to both `is_granted` and `record`, so key your
grants by it: a grant matches only the mode it was recorded under, and one
earned in `build` never upgrades a call in `research`
([ADR-0207](../adr/archive/0207-permission-modes-replace-agent-borne-authority.md) §8).
A 0.6.0 store gains the parameter on both methods
([migration](migrations/agents-modes-and-permissions.md#mode-scoped-grants-adr-0207-8-634)).

A `Grade::Deny(Some(reason))` reaches the model verbatim as the call's error
result; a `Deny(None)` gets the `tool X denied by mode M — use /mode to
switch` text, which points at the wrong fix for a veto of your own, so give
one a reason (`Grade::deny(..)`, #964).

`resolve` is called once per session in a call's ancestor chain — `ctx.session`
is the one being graded, `ctx.origin` the one that made the call (#936; run a
per-call side effect such as an audit log only when `ctx.is_origin()`); the
executor takes the least-privileged grade across that chain itself, so your
resolver only ever decides a *single* session's own grade — the sub-agent
privilege ceiling ([ADR-0024](../adr/archive/0024-subagent-permission-gating.md)) stays in the
ladder on top of whatever you return. So does the agent narrowing: the
executor wraps your resolver so a session's agent `disallowed_tools` deny a
matching call whatever you grade (#936). Spawning is asked about too: `agent`/
`agent_send` are graded like any tool, so a resolver that denies names it
doesn't know also refuses every spawn
([ADR-0232](../adr/archive/0232-spawning-is-graded-bookkeeping-control-tools-non-maskable.md)).
`poll`/`ask_user`/`update_tasks`/`request_mode` and the discovery tools are
never asked about (turn `request_mode` off with `.request_mode(false)`,
not a deny); `propose_plan` is (by its `plan` class). A tenant-keyed
resolver grades each tenant's rules as a `Mode`, so they follow the one
precedence every rule set uses (deny > prompt > allow, first match, #936):

```rust
struct TenantResolver {
    // Each tenant's rules: `Mode::from_permission_profile(&profile)`.
    tenants: HashMap<&'static str, Mode>,
    // The live registry the executor dispatches against — the same
    // `shared()` handle passed to `Engine::builder`, never a clone.
    tools: SharedRegistry,
}

#[async_trait]
impl PermissionResolver for TenantResolver {
    async fn resolve(&self, ctx: &ResolveCtx<'_>, tool: &str, input: &str) -> Grade {
        // Fail closed on an unknown tenant, and say why.
        let Some(mode) = self.tenants.get(tenant_of(ctx.session)) else {
            return Grade::deny(format!("tool `{tool}` denied: unknown tenant"));
        };
        // The call's snapshot first: a binding or scoped MCP tool is only there.
        let guard;
        let tools: &ToolRegistry = match ctx.tools {
            Some(tools) => tools,
            None => { guard = self.tools.read().expect("lock poisoned"); &guard }
        };
        // Filled on every executor ask; a hand-built one has none.
        let caps = ctx.capabilities.or_else(|| capability_of(tool, tools)).unwrap_or(&[]);
        let arg = permission_arg(tools, tool, input);
        let kind = permission_scope(tools, tool).arg;
        mode.resolve(tool, caps, arg.as_deref(), kind, None).into()
    }
}
```

Read `ctx.tools` when set, else read-lock the shared registry inside
`resolve`, as `ModeResolver` does: a script binding or scoped MCP tool is only
in the call's snapshot (ADR-0272), and `http`/a lazy MCP connect register
later, so reading a clone or only the shared registry gets no argument and a
scoped rule (`http(POST *)`, `kb::page_edit(private/*)`) never matches (#962).

`resolve` is `async` (a real embedder hits its DB) but
`GrantStore::is_granted(session, tool, arg, mode)` is deliberately **sync** —
the executor consults it inline before prompting, so it must be a fast
in-memory/cached check. The write side (`record(.., scope, mode)`, called on
every non-`Once` approval and persisting only an `ApprovalScope::Always` one)
is async and is where a DB write belongs; the corresponding read then goes through your
`PermissionResolver` on the *next* call, not through `is_granted` — the trait
split exists so the store's `is_granted` only has to cover the fast default
grants the CLI needs, not your DB-backed ones.

**Snapshot-cache pattern for sync resolvers** ([ADR-0076](../adr/archive/0076-per-session-dynamic-tool-specs.md)/[ADR-0078](../adr/archive/0078-per-turn-dynamic-system-prompt.md),
the same shape #311 reuses): the sibling `tool_spec_resolver` and
`system_prompt_resolver` seams of the engine builder are plain sync `Fn`s consulted
on the turn's hot path, so they can't do I/O either. The documented pattern for
all three is an embedder-owned `Arc<RwLock<HashMap<SessionId, T>>>` hydrated
from your store on a slower cadence (a background refresh task, or on write),
with the hot-path closure only ever reading the cache. Apply the same shape to
a `PermissionResolver` if your DB round-trip is too slow to eat on every tool
call despite `resolve` being `async`.
[`examples/embedded_lifecycle.rs`](../../entanglement-runtime/examples/embedded_lifecycle.rs)
wires both `tool_spec_resolver` and `system_prompt_resolver` this way, over one
shared cache keyed by `SessionId`.

---

Previous: [§3 — Custom persistence](persistence.md) · Next: [§5–§7 — Approvals across restart, MCP & multi-user](approvals-mcp-multi-user.md)
