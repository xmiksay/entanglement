# Migration notes — 0.7 → 0.8: engine builder (#935)

> Part of the [0.7 → 0.8 migration notes](../0.7-to-0.8.md) of the [embedding guide](../../../embedding.md).

## One engine builder (#935)

An embedder no longer assembles an `EngineConfig`, spawns `Holly`, builds a
`ToolExecutor` over it and starts the persistence tap as four steps that
have to agree with each other. `entanglement_runtime::Engine::builder` takes
the four inputs every engine needs and does the rest; every other
`EngineConfig` field and executor seam is an optional setter with a
working default. See
[§4 building the engine](../../tool-execution.md#building-the-engine--enginebuilder).

```rust
let engine = Engine::builder(llm_factory, tools.shared(), resolver, sink)
    .agents(catalog)
    .idle_ttl(Some(IDLE_TTL))
    .mcp_scopes(scopes)
    .build()?;            // Result<Engine, ConfigError>
let holly = engine.holly().clone();
// …
engine.shutdown().await;  // stop the executor, close the engine, drain the tap
```

- **New:** `entanglement_runtime::{Engine, EngineBuilder}` (module
  `engine`): `Engine::builder(LlmFactory, SharedRegistry, Arc<dyn
  PermissionResolver>, Arc<dyn RecordSink>)`, `EngineBuilder::build() ->
  Result<Engine, ConfigError>`, `Engine::holly()`, `Engine::advertising()`,
  `Engine::shutdown()`. The builder's setters are named after the
  `EngineConfig` field or `ToolExecutorBuilder` setter they forward to; a
  data knob takes the field's type (`idle_ttl(Some(d))`,
  `modes_preamble(None)`), a seam the bare value
  (`model_resolver(r)`).
- **Defaults the builder supplies** (each replaced by its setter):
  `tool_specs` from the registry's advertised tools plus the executor's
  routes; the one-surface `tool_spec_resolver` and the env-date
  `system_prompt_resolver` over one advertising state that the discovery
  tools share; the built-in modes' `modes_preamble` and `mode_ladder`,
  matching the executor's built-in mode table; one agent catalog for the
  engine and the executor.
- **Removed items:** `tool_runner::spawn_tool_executor` and
  `tool_runner::spawn_tool_executor_with_policy` (deprecated since 0.7).
- **Kept:** `Holly::spawn(EngineConfig)`, `ToolExecutor::builder` and
  `persistence::spawn_persistence_subscriber_with_sink` stay public as the
  lower layer the builder composes — for a head that runs its own tool
  execution, and for tests that drive one part alone.
- **Behaviour:** an engine built without `.modes_preamble(..)` now appends
  the built-in modes' text to every system prompt and clamps spawn modes on
  the built-in ladder — what a bare `ToolExecutor` already graded by. An
  embedder with its own mode table sets both (`.mode_table(t)
  .mode_ladder(..).modes_preamble(..)`) — `build` logs a warning when the
  ladder names a mode the table lacks or the preamble is still the
  built-in text; one that wants no preamble passes `.modes_preamble(None)`. `build` validates the agent catalog, so a
  catalog without `general` is an `Err` instead of the supervisor's
  synthesized fallback.
- **`skutter` (not published):** the definition loaders lost their `_in`
  suffix — `agents::{load_registry, resolve_registry, prompt_report}` and
  `skills::{load_registry, resolve_registry}`, same arguments
  (root, `&UserLayer`, …); `slash_commands` keeps `resolve_registry_in` next
  to its env-reading `resolve_registry`. `skutter` builds its engine with
  `Engine::builder` in `boot`.

What site and nexial can delete (audited read-only: site at `master`
`e9a160e`, still on the 0.6 executor constructor; nexial at `48133d5c`):

- **site** — `src/ai/engine.rs` `SiteEngine::spawn`: the `EngineConfig {
  .. }` literal, `cfg.validate()`, `Holly::spawn`, the
  `spawn_tool_executor_with_policy` call and
  `spawn_persistence_subscriber_with_sink` become one
  `Engine::builder(factory, shared_registry, policy.clone(),
  Arc::new(DbSink::new(db)))` chain with `.agents(profiles)`,
  `.grants(policy.clone())`, the two resolvers, `.model_resolver(..)`,
  `.generation_resolver(..)`, `.context_window(..)` and
  `.idle_ttl(Some(IDLE_TTL))`, plus `.active(policy.active_profiles())` —
  the session→agent map `SitePolicy::profile_of` grades by; without it the
  executor folds agents into a private map and the policy never sees a
  profile. The `auto_compact: true` and
  `max_ambiguous_stop_retries: 2` lines it pins explicitly are the builder's
  defaults too. Its `tool_executor`/`persistence_task` fields collapse into
  one `Engine`.
- **nexial** — `src/ai/engine/mod.rs`: the `EngineConfig { .. }` literal,
  `cfg.validate()`, `Holly::spawn`, the
  `spawn_persistence_subscriber_with_sink` tap and the
  `ToolExecutor::builder(..).spawn()` chain become one `Engine::builder(llm
  .unwrap_or(echo), tools.clone(), Arc::new(RuleResolver { .. }),
  Arc::new(sink))` chain carrying the same knobs (`.agents`,
  `.tool_spec_resolver`, `.system_prompt_resolver`, `.modes_preamble`,
  `.pricing`, `.model_resolver`, `.mode_ladder`, `.max_turns`,
  `.idle_ttl`, `.unknown_session`, `.mode_table`, `.perm_modes`, `.grants`,
  `.mcp_scopes`, `.attendance`). The `executor` field and the tap's handle
  go into one `Engine`; the DB writer task stays its own.

## `request_mode` knob and the configured ladder (#999)

- **New:** `EngineBuilder::request_mode(bool)` /
  `ToolExecutorBuilder::request_mode(bool)`, default on. Off, the executor
  answers a `request_mode` call with a tool error (no approval card) and
  `Engine::build` leaves its spec off the default surface. A deny rule or
  `disallowed_tools` entry naming it still has no effect (non-maskable) —
  drop the custom resolver you kept only to hide it.
- **New:** `ToolExecutorBuilder::mode_ladder(Vec<String>)` (never set = the
  built-in ladder; an explicitly empty one widens nothing, as in core);
  `Engine::build` forwards `EngineConfig::mode_ladder`.
- **New:** `request_mode::ServedRequestMode` — the tool as served along a
  ladder: its spec (`spec()`/`into_spec()`) plus the targets it offers,
  typed (`offers(mode)`); `ServedRequestMode::for_ladder(ladder)` (`None`
  when nothing widens) and `ServedRequestMode::builtin()`.
- **New:** `EngineBuilder::request_mode_spec()` and
  `ToolExecutorBuilder::request_mode_spec()`, both `->
  Option<ServedRequestMode>` — what the engine/executor serves: its
  ladder's, or `None` when off or the ladder has nothing to widen into
  (`["build", "auto"]`, one mode, empty), which the executor then refuses
  exactly as off. `Engine::build` uses the `EngineBuilder` one itself.
- **New field:** `SurfaceSources::request_mode: Option<ServedRequestMode>`
  — every `SurfaceSources { .. }` literal must add it.
- **Changed API:** each of these gains a trailing `request_mode:
  Option<ServedRequestMode>` argument: `build_surface(registry, agent_specs)` →
  `build_surface(registry, agent_specs, request_mode)`,
  `discover::runtime_owned_specs(tools)` →
  `discover::runtime_owned_specs(tools, request_mode)`, and
  `discover::index_rows(registry, mcp, skills)` →
  `discover::index_rows(registry, mcp, skills, request_mode)`. With
  `Engine::builder` and your own `tool_spec_resolver`, pass
  `builder.request_mode_spec()` (read after the last `request_mode`/`mode_ladder` setter, before `build` — it is a snapshot) — never a hard-coded
  `Some(ServedRequestMode::builtin())`, which advertises a tool the engine
  may not serve (knob off) or the wrong targets (custom ladder). A bare
  executor passes its own `request_mode_spec()` (before `spawn`); `None`
  leaves the tool off:

  ```rust
  let request_mode = builder.request_mode_spec(); // after the last request_mode/mode_ladder setter
  let sources = SurfaceSources { tools, advertising, agent_specs, request_mode };
  ```
- **Behaviour:** `request_mode` widens along the engine's `mode_ladder`, not
  the built-in one, and its description and `mode` enum are rendered from
  that ladder's widening pairs (byte-identical on the built-in ladder). An
  engine whose ladder reorders the built-in modes now widens by its own
  order; a bare executor with a custom ladder sets `.mode_ladder(..)` on the
  executor too. Unserved, the default `modes_preamble` and `propose_plan`'s
  description no longer name `request_mode`; served, their bytes are
  unchanged
  ([ADR-0267](../../../adr/0267-request-mode-knob-and-configured-ladder.md)).

## `skill_resolver` serves `load_skill` (#998)

`EngineBuilder::skill_resolver(r)` used to reach only the executor
(`list_skills`, the `skill::` namespaces); `load_skill` read whatever tool
the registry held — usually `LoadSkillTool::new(live)`, the global registry —
so a session could list a skill it could not load.

- **Behaviour:** with a resolver set, the executor serves `load_skill`
  itself through the same resolver, **ahead of** any `load_skill` in the
  registry — `Engine::builder` and a bare `ToolExecutor::builder` alike. The
  registry is never written: engines sharing one `SharedRegistry` with
  different resolvers each serve their own. Grading is unchanged (the
  `Control` bypass). Without a resolver the registry's `load_skill` runs as
  before — `skutter`, which sets none, keeps its own `LoadSkillTool::new`.
- **Fallback:** the served `load_skill` (and `list_skills`) fall back to the
  executor's `.live_skills(live)` when the resolver returns `None` — not to
  the `live` an embedder passed to its own `LoadSkillTool::with_resolver`.
  Set `.live_skills(live)` on the builder (or the bare executor); its
  default is an empty registry.
- **Surface:** with `Engine::builder`'s default surface (no own
  `tool_spec_resolver`), `Engine::build` now advertises the served
  `load_skill` whenever a resolver is set, even with none in the registry,
  and its schema wins over a registered `load_skill`'s — an engine that had
  no `load_skill` before gains one on upgrade, so its tools array (and the
  prompt cache keyed on it) changes once.
- **Delete (default surface only):** an `Engine::builder` embedder with the
  default surface that registered `LoadSkillTool::with_resolver(live, r)`
  next to `.skill_resolver(r)` can drop that registration. With its own
  `tool_spec_resolver` or a bare `ToolExecutor`, keep a `LoadSkillTool` (any
  variant) registered so `load_skill` is advertised — the executor shadows
  it at dispatch anyway. A custom tool named `load_skill` is bypassed while
  a resolver is set; serve its skills through the resolver instead
  ([ADR-0266](../../../adr/0266-executor-served-load-skill.md)).
