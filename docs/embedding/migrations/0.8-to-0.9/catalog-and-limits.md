# Migration notes — 0.8 → 0.9: provider catalog from data, limiter usage (#1030)

> Part of the [0.8 → 0.9 migration notes](../0.8-to-0.9.md) of the [embedding guide](../../../embedding.md).

## A catalog from data, swapped live; per-endpoint limiter usage (#1030)

What it is now: [embedding §4c](../../provider-catalog.md),
[timeouts & shared state](../../../architecture/provider/timeouts-and-shared-state.md).

Additive except three breaking signatures: the public
`entanglement_runtime::permission::resolve_model(requested, catalog)` and
`entanglement_runtime::discover::models_list(catalog)` take a new third
argument `is_usable: impl Fn(&ProviderEntry) -> bool`, and `ThrottleStatus`
gains the public fields `key`, `usage` and `model_usage`, so a struct
literal no longer compiles.

| 0.8 | 0.9 |
| --- | --- |
| `Catalog::load_from(path)` only, or a hand-built `Catalog` | also `Catalog::with_overlay(&yaml)`: an in-memory `providers.yml` document merged over the defaults |
| `ProviderEntry` / `ModelEntry` literals name every field | both `Default`: `ProviderEntry { name, default_model, ..Default::default() }` |
| `EngineBuilder::catalog(Arc<Catalog>)` / `ToolExecutorBuilder::catalog` — fixed at build | also `live_catalog(Arc<RwLock<Catalog>>)`: `list_models` and the `agent` tool's `model` check read each swap |
| usable provider = `key_env` set in the process env, always | also `provider_usable(ProviderUsable)` on both builders: the embedder's own rule (`entanglement_runtime::provider_catalog::ProviderUsable`; `entanglement_core::ProviderEntry` re-exported) |
| `resolve_model(requested, catalog)` / `models_list(catalog)` | `resolve_model(requested, catalog, is_usable)` / `models_list(catalog, is_usable)` — `is_usable: impl Fn(&ProviderEntry) -> bool` filters the providers considered |
| `ThrottleStatus { endpoint, in_flight, cap, backoff_remaining, model, next_request_in, waiters, shared_leases }` | adds `key: String` (unique, opaque per entry: base URL + the key hash's first 16 hex chars), `usage: LimitUsage` and `model_usage: BTreeMap<String, LimitUsage>` — both filled by `throttle_statuses()` only; `LimitUsage { limits, requests_in_window, tokens_in_window, in_flight }` is `Default` and re-exported at the crate root; `RateLimits::cap()` is the floored in-flight cap |
| a client-default `tpm` (`with_default_limits`) counted no tokens | it counts them like a catalog `tpm` |

What an embedder does:

- A direct call to `resolve_model` or `models_list` adds the usability
  rule: `ProviderEntry::is_usable` keeps the 0.8 behavior (key in the
  process env), or pass the embedder's own.
- A `ThrottleStatus` literal (a test fixture) adds `key`,
  `usage: Default::default(), model_usage: Default::default()`.
- Per-endpoint bookkeeping keyed by `ThrottleStatus::endpoint` keys by
  `key` instead: two keys on one URL share the label.
- An embedder whose keys are not in the process env sets
  `provider_usable`, or `list_models` offers none of its keyed providers.
- An admin page that showed only the binding `in_flight`/`cap` reads
  `usage` and `model_usage` for `rpm`, `tpm` and concurrency, used vs limit.
- An embedder that rebuilt its engine to apply a catalog edit swaps the
  value behind its `ModelResolver`'s lock instead, and hands the runtime
  the same lock through `live_catalog`. Sessions keep their bound backend
  until they resolve again; a session with no model of its own follows
  the swap through the default model (#1120, below).

## The default model resolves at session start (#1120)

What it is now: [embedding §4c — the default model](../../provider-catalog.md),
[turn loop](../../../architecture/engine/turn-loop.md).

Breaking: `EngineConfig::default_model` and `EngineBuilder::default_model`
take an `Option<ModelChoice>` (provider and model) instead of an
`Option<String>` — the choice carries the provider.

| 0.8 | 0.9 |
| --- | --- |
| `.default_model(Some(model))` (a `String`) | `.default_model(Some(ModelChoice::new(provider, model)))` |
| `EngineConfig { default_model: Some(model), .. }` | `EngineConfig { default_model: Some(ModelChoice::new(provider, model)), .. }` |
| a session with no `Spawn.model` and no agent model runs on `llm_factory`, built at `build`, with `SessionStarted.model: None` | with a `model_resolver`, it resolves the default at its start: follows a live catalog swap, `SessionStarted.model` names it and a `ModelChanged` follows; a default that does not resolve refuses the spawn (an unknown-session `Prompt`'s lazy root too) with an `Error` |
| the workaround: a `model` on every `Spawn` | not needed for the default; still the way to pick another model |
| an `agent {model}` call on an engine with a catalog but no `model_resolver` starts the child on the default, then its `SetModel` logs an `Error` on the child | the `model` rides the child's `Spawn`, so the spawn is refused and the call fails with "sub-agent spawn failed: model switching is not supported by this engine" |

What an embedder does:

- Pass a `ModelChoice` naming the default's provider too. An embedder with a
  resolver gets the start-time resolution with it; one without a resolver
  keeps `llm_factory` and the default only prices turns, as before.
- Make sure the resolver resolves the default — for every user, with
  `build_user_model_resolver` — or leave `default_model` unset: a pricing-only
  default it cannot resolve now refuses every model-less spawn.
- An engine that hands the runtime a catalog (so `agent` accepts a
  `model`) needs a `model_resolver` too, or a sub-agent model pin now fails
  the call instead of running the child on the default.
- Expect one more `ModelChanged` right after `SessionStarted` for such a
  session, and drop a `model` put on each `Spawn` only to follow a catalog
  swap. A session logged before this change has no logged model and stays
  on `llm_factory` when resumed.
