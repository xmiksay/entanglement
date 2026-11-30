# Embedding §4 — Custom tool execution / policy

> Part of the [embedding guide](../embedding.md).

## 4. Custom tool execution / policy

### Constructing the executor — `ToolExecutor::builder`

The runtime tool executor (permission dispatch, approvals, host-tool
execution) is built with one builder (#724). The two required inputs go into
`builder(..)` itself, so a half-configured executor can't be spawned; every
other seam is an optional setter with a default, so a seam added in a later
release never breaks your call site:

```rust,ignore
use entanglement_runtime::tool_runner::ToolExecutor;

let executor = ToolExecutor::builder(&holly, tools.shared()) // Holly + SharedRegistry
    .agents(catalog)
    .resolver(Arc::new(TenantResolver { .. }))
    .grants(Arc::new(TenantGrants { .. }))
    .mcp_scopes(scopes)
    .spawn(); // tokio::task::JoinHandle<()>, abort it to shut down
```

| Setter | Default when not called |
| --- | --- |
| `agents(AgentCatalog)` / `live_agents(Arc<RwLock<AgentCatalog>>)` | `AgentCatalog::new()` (the built-in `general` agent only) |
| `live_skills(Arc<RwLock<Arc<SkillRegistry>>>)` | empty registry |
| `base(PermissionProfile)` | allow-all ceiling (no clamp — same as an absent `permissions:`) |
| `resolver(Arc<dyn PermissionResolver>)` | `ModeResolver` over the builder's final `perm_modes`/`mode_table`/`tools`/`base`, root-relative when `root` is set |
| `grants(Arc<dyn GrantStore>)` | `InMemoryGrantStore` — `Always` grants last for the executor's lifetime; the library never writes a grants file (#966) |
| `mode_table(Arc<ModeTable>)` | `ModeTable::builtin()` |
| `perm_modes(..)` / `active(..)` | private maps. **A custom `.resolver(..)` (or sandbox resolver) that reads a mode map must get the same `Arc` via `.perm_modes(..)`** — otherwise the executor folds `ModeChanged` into its private map and your resolver silently grades from a map that never changes |
| `root(PathBuf)` | none — path arguments grade verbatim and plans resolve against the cwd. The library keeps no containment: a tool that must stay inside a root checks it itself or through your resolver (`skutter`'s `host::EscapeResolver` returns `Grade::ask_keyed(..)` for an out-of-root path, #968) |
| `jobs` / `retained` / `scripts` / `plan_files` | private registries (share them with your exec tool/plans watcher if you wire those) |
| `mcp_scopes(Arc<McpScopes>)` | none — no session sees an MCP server; this is the one MCP attach route (#941) |
| `http_gate(Arc<HttpGate>)` | no `http` tool — set it to enable the script `http()` binding; the builder registers the tool over this gate (ADR-0227) |
| `workdirs(SessionWorkdirs)` | private — share it with your search tools so they list relative to a session's workdir (ADR-0224) |
| `catalog(Arc<Catalog>)` | none — `list_models` and `agent`'s `model` validation report "no catalog configured" |
| `discovery(DiscoverySurface)` | `DiscoverySurface::default()` (private advertising state and loop-breaker) |
| `attendance(Attendance)` | private — nobody watches, so a mode's `question_timeout` alone decides. Share it with your heads: a head that answers cards registers a `Watcher` (`watch_all()`, or `watcher()` + `attend(&session)`) for as long as it is attached, and that session and its sub-agents then park every `Ask` with no deadline (ADR-0247); pass the same value to `serve::router` |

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
lands, and it hands core the matching `EngineConfig::file_reverter`, which
answers `InMsg::RevertFiles`; with no reverter every `RevertFiles` is a
recoverable `Error`.

**Session working directories are opt-in too** ([ADR-0224](../adr/archive/0224-session-working-directory.md)).
Give core a `workdir_resolver` (the `/cd` validator — `skutter`'s is
`host::workdir::resolver`, which keeps a directory inside the root unless an
escape-root grant covers it) and share one `SessionWorkdirs` between your
search tools and the executor; with no resolver every `SetWorkdir`/
`Spawn.workdir` is refused:

```rust,ignore
cfg.workdir_resolver = Some(my_cd_resolver(root.clone()));
let workdirs = SessionWorkdirs::default();
let tools = my_tools(root.clone(), workdirs.clone());
ToolExecutor::builder(&holly, tools.shared())
    .root(root)
    .workdirs(workdirs) /* … */;
```

Wrap your own call dispatch in `exec_scope::with_exec_seq(tool_exec.seq, ..)`
if you don't use `ToolExecutor` — that is what places a change in its turn
when request ids repeat.

Without it `InMsg::RevertFiles` answers with a recoverable `Error`. With a
custom `RecordSink` (no file log), write your own `FileReverter`.

**Forking needs no wiring** ([ADR-0223](../adr/archive/0223-non-compacting-session-fork.md)).
Send `InMsg::ForkSession { session, at_turn }` over `Holly::send` (it is
wire-refused). The fork announces itself with `SessionStarted` and then
`SessionForked`, which carries its seed history, so whatever sink you use
already persists a fork log that replays exactly. A `{tenant}:` prefix carries
over: the fork's id is minted in its source's lineage.

**Migrating from the positional constructors** (deprecated in 0.7, removed
after): `spawn_tool_executor(h, t, a, b)` →
`ToolExecutor::builder(h, t.shared()).agents(a).base(b).spawn()`;
`spawn_tool_executor_with_policy(h, t, …)` maps each positional argument onto
the setter of the same name (`agents` → `live_agents`, `skills` →
`live_skills`, an `Option` argument → its setter only when `Some`; its former
`advertising_inputs` argument is now `catalog: Option<Arc<Catalog>>`). Drop
any setter whose argument was just the default above.

### The policy seams

`.resolver(..)` and `.grants(..)` (#311,
[ADR-0079](../adr/archive/0079-pluggable-permission-resolver-and-grant-store.md)) are the
seam: two trait objects instead of the CLI's file-backed defaults, so a
per-tenant DB-backed policy plugs in without forking the executor
(spawn bounds, `rhai`, the plan/tasks tools all stay shared). A
resolver can also wrap another to add a veto — `skutter`'s `pre_tool_use`
hooks are exactly that (`skutter::hooks::HookResolver`, #964):

```rust
/// The session being graded, the session that made the call, and the
/// call's per-call capabilities (`None`: the registered tool's own).
pub struct ResolveCtx<'a> {
    pub session: &'a SessionId,
    pub origin: &'a SessionId,
    pub capabilities: Option<&'a [Capability]>,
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
never asked about; `propose_plan` is (by its `plan` class). A tenant-keyed
resolver grades each tenant's rules as a `Mode`, so they follow the one
precedence every rule set uses (deny > prompt > allow, first match, #936):

```rust
struct TenantResolver {
    // Each tenant's rules: `Mode::from_permission_profile(&profile)`.
    tenants: HashMap<&'static str, Mode>,
    // The live registry the executor dispatches against — the same
    // `shared()` handle passed to `ToolExecutor::builder`, never a clone.
    tools: SharedRegistry,
}

#[async_trait]
impl PermissionResolver for TenantResolver {
    async fn resolve(&self, ctx: &ResolveCtx<'_>, tool: &str, input: &str) -> Grade {
        // Fail closed on an unknown tenant, and say why.
        let Some(mode) = self.tenants.get(tenant_of(ctx.session)) else {
            return Grade::deny(format!("tool `{tool}` denied: unknown tenant"));
        };
        // Each tool declares its own argument and capabilities (#962).
        let tools = self.tools.read().expect("tool registry lock poisoned");
        // A per-call capability override (ADR-0249) wins.
        let caps = match ctx.capabilities {
            Some(caps) => caps,
            None => capability_of(tool, &tools).unwrap_or(&[]),
        };
        let arg = permission_arg(&tools, tool, input);
        let kind = permission_scope(&tools, tool).arg;
        mode.resolve(tool, caps, arg.as_deref(), kind, None).into()
    }
}
```

Read-lock the registry inside `resolve`, as the library's `ModeResolver`
does: the executor builder registers `http` at `spawn` and a lazy MCP connect
registers its tools later, so a resolver holding a `ToolRegistry` clone gets no
argument for them and a scoped rule such as `http(POST *)` never matches — the
call falls through to the tool's bare rules (#962).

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
`system_prompt_resolver` seams on `EngineConfig` are plain sync `Fn`s consulted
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
