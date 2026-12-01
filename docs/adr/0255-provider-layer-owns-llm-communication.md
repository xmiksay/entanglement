# 0255. The provider layer owns all communication with LLM APIs
- Status: Proposed
- Date: 2026-12-01

## Context

Every embedder talks to the same few LLM APIs and hits the same problems:
rate limits per endpoint and per model, concurrency caps, 429 storms when
sub-agents fan out, retries and backoff, billing errors that look like rate
limits, model capabilities (thinking, effort tiers, context windows) that
differ per model. Before 0.8 an embedder could build a wire client itself,
the limits were split across several mechanisms (endpoint cap, per-model
cap, adaptive pacing, a per-user admission gate), and the provider crate also
carried features no core needs: OAuth for LLM endpoints, provider-side
`web_search`, provider-bundled MCP servers and config migration shims.

## Decision

1. **`entanglement-provider` owns the LLM ABI and all LLM I/O.** The `Llm`
   trait and its DTOs live there; core drives `dyn Llm` and re-exports the
   ABI. The wire clients (OpenAI-compatible, Anthropic, native Gemini,
   opt-in Responses) are crate-private. A backend is built **only** from a
   catalog entry plus its key (`factory_for`/`resolve_model`, #940);
   embedders never touch request plumbing.
2. **The catalog is data.** Embedded YAML defaults deep-merged with a user
   `providers.yml` describe endpoints, models, keys (`key_env`, static keys
   only), wire facts and capabilities: thinking format and replay, effort
   tiers, thinking-required models, context windows, pricing. A listed
   model's unset fields are filled from its endpoint's facts.
3. **One limiter per endpoint** (#918). Endpoints are keyed by normalized
   base URL plus a hash of the key. Each key has one `RateLimits { rpm, tpm,
   concurrency }`, on the endpoint and optionally per model where the API
   limits per model; admission takes the narrowest gate first, and the
   concurrency permit is held until the streamed body ends. A 429 parks the
   whole endpoint with bounded patient backoff (`Retry-After` wins); a
   billing/quota 429 fails fast (#982). Throttle transitions are
   wire-visible and engine-global (`OutEvent::Throttle`). Sharing endpoint
   state across processes (a file-backed lease) is opt-in per client: the
   default `HttpClient` writes nothing to disk, `skutter` opts in (#929).
   The MCP HTTP
   transport rides the same pool.
4. **Model and generation switch live per session** (`SetModel`,
   `SetGeneration`), resolved against the catalog; aux purposes are resolved
   by the embedder through a resolver.
5. **Reasoning has two rails**: `ReasoningDelta` for display,
   `ReasoningBlock` committed for replay, gated per model.
6. **Removed:** OAuth for LLM endpoints (#917), provider-side `web_search`
   (#919), provider-bundled MCP servers (#915), the per-user admission gate
   (#918) and config migration shims — an unknown key is a parse error
   (#920).

## Consequences

- An embedder picks a catalog entry and a key and gets pooling, limits,
  retries and capability facts for free; adding an OpenAI-compatible
  endpoint is catalog data.
- Two users sharing one literal key share that key's limiter: the provider
  enforces what the API enforces, not per-user quotas.
- Wire clients can change shape without breaking embedders, because only the
  factory is public.

## Alternatives considered

- **Public wire clients built by the embedder** (pre-#940). Rejected: each
  embedder re-derives limits, retries and capabilities.
- **Separate limiters for rpm, concurrency, per-model caps and adaptive
  pacing** (ADR-0111/0140 era). Collapsed into one limiter (#918): they
  interacted in ways no caller could predict.
- **Per-user admission in the provider.** Removed (#918): a quota per user is
  the embedder's business, not the API's.

## Archived ADRs covered

This topic ADR takes over these archived ADRs' subject; each one's
status (current, superseded, removed or changed by a cleanup PR) is in
[`archive/MAPPING.md`](archive/MAPPING.md). Read them for history, not
for current behaviour.

- [ADR-0007](archive/0007-streaming-llm-and-provider-crate.md) — `entanglement-provider`: streaming `Llm` trait, pooling, retry, rate-limit, reasoning
- [ADR-0032](archive/0032-yaml-provider-model-catalog.md) — YAML provider/model catalog: embedded defaults + user override
- [ADR-0050](archive/0050-per-endpoint-connection-pool-retry-rate-limit.md) — Per-endpoint connection pool, rate-limit, and retry
- [ADR-0063](archive/0063-realtime-model-provider-switch.md) — Realtime model/provider switch without engine restart
- [ADR-0075](archive/0075-provider-side-web-search-mvp.md) — Provider-side web search MVP — opt-in config, results on the reasoning channel
- [ADR-0085](archive/0085-gemini-native-wire-and-opaque-provider-meta.md) — Native Gemini wire + opaque `provider_meta` on `ToolCall`
- [ADR-0094](archive/0094-reasoning-effort-and-per-profile-generation-persistence.md) — `reasoning_effort` model + per-profile generation persistence
- [ADR-0111](archive/0111-adaptive-endpoint-pacing-and-429-retry-until-clear.md) — Per-endpoint concurrency cap, adaptive pacing, and bounded 429 retry
- [ADR-0122](archive/0122-per-provider-concurrency-and-rpm-as-catalog-data.md) — Per-provider concurrency and RPM as catalog data
- [ADR-0131](archive/0131-web-search-post-mvp-follow-ups.md) — Web search post-MVP follow-ups — persisted results, `pause_turn` continuation, version flag
- [ADR-0140](archive/0140-per-model-concurrency-cap-layered-on-endpoint-cap.md) — Per-model concurrency cap, layered on the endpoint cap
- [ADR-0141](archive/0141-wire-visible-throttle-transitions.md) — Wire-visible throttle transitions: `OutEvent::Throttle`, engine-global not per-session
- [ADR-0144](archive/0144-file-backed-shared-endpoint-state-across-instances.md) — File-backed shared endpoint state across instances
- [ADR-0156](archive/0156-normalize-and-stabilize-the-endpoint-pool-key.md) — Normalize and stabilize the endpoint pool key
- [ADR-0160](archive/0160-extended-thinking-round-trip.md) — Extended thinking round-trips as a persisted `ContentPart`, replay gated per model
- [ADR-0171](archive/0171-zai-streaming-web-search-placement-confirmed.md) — z.ai streaming `web_search` placement confirmed — top-level, final chunk
- [ADR-0175](archive/0175-per-user-admission-gate-on-a-shared-literal-key.md) — Per-user admission gate on a shared literal API key
- [ADR-0189](archive/0189-oauth-for-llm-provider-endpoints.md) — OAuth for LLM provider endpoints
- [ADR-0191](archive/0191-inline-think-tags-catalog-format.md) — Inline `<think>` tags: a catalog-declared thinking format for the OpenAI-compat wire
- [ADR-0200](archive/0200-fields-reasoning-capture-and-advertise-discovered.md) — Fields-format reasoning round-trip and transcript-only discovery
- [ADR-0203](archive/0203-catalog-precision-effort-tiers-zai-thinking-control-dual-endpoints.md) — Catalog precision: effort tiers, thinking-required models, z.ai thinking control, dual z.ai endpoints
- [ADR-0213](archive/0213-prune-env-vars-and-catalog-knobs.md) — Prune redundant env vars and catalog knobs
