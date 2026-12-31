# Migration notes — 0.8 → 0.9: provider catalog from data, limiter usage (#1030)

> Part of the [0.8 → 0.9 migration notes](../0.8-to-0.9.md) of the [embedding guide](../../../embedding.md).

## A catalog from data, swapped live; per-endpoint limiter usage (#1030)

What it is now: [embedding §4c](../../provider-catalog.md),
[timeouts & shared state](../../../architecture/provider/timeouts-and-shared-state.md).

All additive except a `ThrottleStatus` struct literal.

| 0.8 | 0.9 |
| --- | --- |
| `Catalog::load_from(path)` only, or a hand-built `Catalog` | also `Catalog::with_overlay(&yaml)`: an in-memory `providers.yml` document merged over the defaults |
| `ProviderEntry` / `ModelEntry` literals name every field | both `Default`: `ProviderEntry { name, default_model, ..Default::default() }` |
| `EngineBuilder::catalog(Arc<Catalog>)` / `ToolExecutorBuilder::catalog` — fixed at build | also `live_catalog(Arc<RwLock<Catalog>>)`: `list_models` and the `agent` tool's `model` check read each swap |
| `ThrottleStatus { endpoint, in_flight, cap, backoff_remaining, model, next_request_in, waiters, shared_leases }` | adds `usage: LimitUsage` and `model_usage: BTreeMap<String, LimitUsage>`; `LimitUsage { limits, requests_in_window, tokens_in_window, in_flight }` is `Default` and re-exported at the crate root |

What an embedder does:

- A `ThrottleStatus` literal (a test fixture) adds
  `usage: Default::default(), model_usage: Default::default()`.
- An admin page that showed only the binding `in_flight`/`cap` reads
  `usage` and `model_usage` for `rpm`, `tpm` and concurrency, used vs limit.
- An embedder that rebuilt its engine to apply a catalog edit swaps the
  value behind its `ModelResolver`'s lock instead, and hands the runtime
  the same lock through `live_catalog`. Sessions keep their bound backend
  until they resolve again; put the model on each `Spawn`.
