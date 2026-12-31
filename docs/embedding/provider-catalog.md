# Embedding §4c — Provider catalog from data, swapped live; limiter status

> Part of the [embedding guide](../embedding.md), next to
> [§4 — Custom tool execution / policy](tool-execution.md). What the catalog
> is: [catalog](../architecture/provider/catalog.md); the limiter:
> [timeouts & shared state](../architecture/provider/timeouts-and-shared-state.md).

An embedder that keeps its providers in its own database needs three things
from `entanglement-provider`: build a catalog from data (no file), replace it
while the engine runs, and show each endpoint's rate-limit use. All three
are library API (#1030); the integration tests
[`entanglement-provider/tests/live_catalog.rs`](../../entanglement-provider/tests/live_catalog.rs)
and `entanglement-runtime/tests/it/discovery_tools.rs` exercise them.

## A catalog from data

`factory_for(&entry, key, &http)` and `resolve_model(&entry, model, key,
&http)` take one `ProviderEntry` and the key — never a path, a global
catalog or an env var. Build the entry however your data comes:

| source | build |
| --- | --- |
| a DB row | a literal: `ProviderEntry { name, wire, base_url, default_model, limits, models, ..Default::default() }` (`ModelEntry` is `Default` too) |
| a JSON/YAML column | `serde_json::from_value::<ProviderEntry>(..)` / `serde_yaml::from_str` — `deny_unknown_fields`, so a typo is an error |
| a `providers.yml` blob | `Catalog::with_overlay(&yaml)` — deep-merged over the embedded defaults exactly as `Catalog::load_from(path)` merges a file; an empty or `null` blob (an unset column) is the defaults alone |

The one static is the embedded default catalog, read-only: an entry on an
endpoint it knows takes the unset limits and model facts from it
([catalog §embedder entries](../architecture/provider/catalog.md#embedder-entries-endpoint-facts-from-the-crate)).

## Swapping the catalog live

The provider crate holds no catalog: a backend is built per resolution, so
the catalog is whatever your `ModelResolver` reads at that call. Keep it
behind a lock and replace the value:

```rust
let catalog = Arc::new(RwLock::new(load_catalog_from_db()?));
let http = HttpClient::new()?; // one client for every entry
let live = catalog.clone();
let resolver: ModelResolver = Arc::new(move |_user, provider, model| {
    let catalog = live.read().expect("catalog lock");
    let entry = catalog.provider(provider).ok_or("unknown provider")?;
    resolve_model(entry, model, key_for(entry).as_deref(), &http).map_err(|e| e.to_string())
});
// later, on an admin edit:
*catalog.write().expect("catalog lock") = load_catalog_from_db()?;
```

Multi-user: `build_user_model_resolver` asks your `UserProviderStore` on
every resolution, so a store that answers from current data swaps the same
way (`InMemoryUserProviderStore::set` replaces one user's catalog).

What reads the new catalog, and when:

- **Every resolution after the swap** — a `Spawn` carrying `model`, a
  `SetModel`, an agent's model pin at session start, a resumed session
  re-resolving its logged model, and the engine's **default model** for a
  session with no choice of its own.
- **The default model** (#1120) —
  `EngineBuilder::default_model(Some(ModelChoice::new(provider, model)))`
  next to `model_resolver`. A fresh session with no `Spawn.model` whose
  agent names no model — a sub-agent spawned without one, and the blank
  root an unknown-session `Prompt` spawns — resolves it through your
  resolver at its start, under its user: it lands on the catalog current
  then and is announced like any binding (`SessionStarted.model`, then a
  `ModelChanged` with the provider). A compaction successor or fork keeps
  its source's backend instead. If the default no longer resolves (the
  swap removed its provider, the user has no key for it), the spawn is
  refused with an `Error`, as a bad `Spawn.model` is, and the id stays
  free for a retry — it never falls back to the `llm` factory, which was
  built from the catalog you may have just replaced. So when a swap drops
  the default's provider, every model-less session is refused until it
  is back; there is no live setter for the default itself — put a model on
  the `Spawn` to pick another. Without `default_model` (or without a
  resolver) such a session runs on the `llm` factory, built once at
  `build`, unbound and never re-resolved.
  An agent profile naming a model without a provider keeps that model on
  the `llm` factory's backend: it does not take the default and does not
  follow a catalog swap — give the profile a provider too.
- **`list_models` and the `agent` tool's `model` check** — give the runtime
  the same lock: `EngineBuilder::live_catalog(Arc<RwLock<Catalog>>)` (or
  `ToolExecutorBuilder::live_catalog`); each call reads the value current
  then. `catalog(Arc<Catalog>)` is the fixed form.
- **Which providers count as usable.** `list_models` offers, and the
  `agent` tool's `model` accepts, only *usable* providers. By default that
  is `ProviderEntry::is_usable()`: keyless, or its `key_env` variable is
  set (non-empty) in the **process environment** — right for `skutter`,
  which loads its keys into the env, and wrong for an embedder whose keys
  live in a database: there every keyed entry reads unusable, so
  `list_models` reports "no provider is currently usable" and every
  `agent` `model` is refused. Set your own rule with
  `EngineBuilder::provider_usable(ProviderUsable)` (or
  `ToolExecutorBuilder::provider_usable`), an
  `Arc<dyn Fn(&ProviderEntry) -> bool + Send + Sync>` — e.g. "a key row
  exists for this provider". It replaces the env check outright, is one
  rule for the whole engine (not per user), and runs on the executor's
  loop: answer from memory, never block or do I/O.
- **Not a bound session.** A session keeps the backend it was resolved
  with — its entry, base URL, key and limits — until it resolves again.
  Send it a `SetModel` (its current provider and model) to move it onto the
  new catalog. A request in flight always finishes on the backend that
  started it.

## The limiter across a swap

Limits are kept per **endpoint and key** — the normalized base URL plus a
hash of the API key — on the `HttpClient`, not per provider name or per
catalog. So, sharing one `HttpClient` across every resolution:

- **Same base URL and key:** the same limiter. Its request window and
  in-flight count carry over the swap. Each request admits under the limits
  its backend's entry carries, applied in place: a raised `concurrency`
  frees slots at once, a lowered one takes effect as in-flight requests
  finish — nothing in flight is revoked. While backends from before and
  after the swap both send, the key runs under whichever sent last; rebind
  the old sessions to settle it.
- **A new base URL or key:** a new limiter, starting empty. The old one
  stays in the pool, idle, and `throttle_statuses()` keeps listing it.
- **Per-model caps:** a model gate is created the first time a model with
  its own `limits:` sends. When a swap removes those limits, the model's
  next request admits past the gate and hides it — `model_usage` stops
  listing it and it never binds `in_flight`/`cap` — but the gate stays: a
  session still on the old catalog keeps admitting under its cap, together
  with the requests already holding its slots, and its next request lists
  the gate again. A model the swap removed entirely and that never sends
  again keeps its last entry (pruning idle limiters and gates: #1119).

## Per-endpoint limiter status

`HttpClient::throttle_statuses() -> Vec<ThrottleStatus>` snapshots every
endpoint (and key) the client has resolved, throttled or not. It takes a few
short locks per endpoint and does no I/O unless cross-process sharing is on
(then one file read), so polling it for an admin page is fine. Per entry
(`throttle_status()`, the TUI's per-frame poll, skips the windows and leaves
`usage`/`model_usage` `Default`):

| field | meaning |
| --- | --- |
| `endpoint` | the base URL — a label: two keys on one URL are two entries with the same label |
| `key` | the unique, opaque identity: base URL plus the first 16 hex chars of the key's SHA-256 (never the key; a guessable placeholder key is recoverable by hashing guesses); key your own per-endpoint state by it |
| `usage: LimitUsage` | the endpoint's own limits and use, every axis |
| `model_usage: BTreeMap<String, LimitUsage>` | each model that carried its own `limits:`, by id |
| `in_flight` / `cap` / `model` | the binding concurrency cap — the endpoint's, or a tighter model's (named) |
| `backoff_remaining` | a 429 / `Retry-After` cool-down left, this process's or a peer's |
| `next_request_in` | until the `rpm`/`tpm` window admits the next request |
| `waiters` / `shared_leases` | callers queued on the endpoint permit / live cross-process leases |

`LimitUsage` puts each limit next to its use:

| used | limit |
| --- | --- |
| `requests_in_window` — requests admitted in the last 60 s | `limits.rpm` |
| `tokens_in_window` — estimated input tokens (body bytes / 4) in the last 60 s | `limits.tpm` |
| `in_flight` — requests holding a slot, streams included | `limits.concurrency` |

`limits` is what the key admits under now: an endpoint's unset axes are
filled from the client's defaults (`RateLimits::DEFAULT`, 50 rpm and 3 in
flight, or `HttpClient::with_default_limits`); `None` is unlimited. The
window records only a request under an `rpm` or a `tpm`; a key that
loses both keeps its window, since a caller still on the old limits shares
it, so for up to 60 s it can show entries against a `None` limit. Tokens are estimated only for a request whose
endpoint — client defaults included — or model has a `tpm`; else they read
`0`. Output tokens are not counted: they are unknown at
admission. `ThrottleStatus::is_throttled()` classifies an entry;
`throttle_status()` returns only the most throttled one. On the wire,
`OutEvent::Throttle` carries only the enter/leave transitions (ADR-0141),
not this usage, and only the `endpoint` label, not `key`: two keys on one
URL each emit their own transitions under the same label, interleaved, so a
head tracking throttle state by label can read "left" while the other key
is still parked.
