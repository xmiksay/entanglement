# Migration notes — 0.7 → 0.8: provider factory (#940)

> Part of the [0.7 → 0.8 migration notes](../0.7-to-0.8.md) of the [embedding guide](../../../embedding.md).

## One provider factory from a catalog entry (#940)

An embedder no longer touches LLM API plumbing. A backend is built from a
catalog entry plus its API key — `factory_for(&entry, key, &http)` for an
`LlmFactory`, `resolve_model(&entry, model, key, &http)` for a
`ResolvedModel` (the factory plus the model's generation defaults and
context window). The entry names the wire, the base URL and whatever models
and limits you have; the provider crate supplies the rest, and for an entry
on an endpoint its embedded catalog knows (same `wire`, same normalized base
URL, whatever the entry's `name`) it fills in everything the entry leaves
unset: `limits` axes, z.ai's `thinking_control`, each optional field of a
model the entry lists (its capability flags included), and every model it
does not list. A value the entry sets, `false` included, stands. See
[catalog §embedder entries](../../../architecture/provider/catalog.md#embedder-entries-endpoint-facts-from-the-crate).

- **Removed items:**
  - the per-wire factories `openai_factory`, `anthropic_factory`,
    `gemini_factory`, `openai_responses_factory`;
  - the wire clients `OpenAiLlm`, `AnthropicLlm`, `GeminiLlm`,
    `OpenAiResponsesLlm` and their `new` (the `openai`, `anthropic`,
    `gemini` and `openai_responses` modules are private now);
  - the base-URL constants `ZAI_CODING_PLAN_BASE`, `ZAI_GENERAL_BASE`,
    `OPENAI_BASE`, `OLLAMA_BASE`, `ANTHROPIC_BASE`, `GEMINI_BASE`,
    `OPENAI_RESPONSES_BASE` — an entry without `base_url` talks to its
    wire's default, and `ProviderEntry::endpoint()` says which;
  - `LimitsResolver`, `ThinkingSpecResolver`, `fixed_limits`,
    `fixed_thinking_spec`;
  - `Catalog::limits_resolver`, `Catalog::thinking_spec_resolver`,
    `Catalog::anthropic_model_spec`.
- **New:** `factory_for`, `resolve_model`, `ProviderEntry::endpoint()`,
  `ProviderEntry::model(id)`, `ProviderEntry::with_builtin_facts()` (the
  filled entry the factory sees).
- **Changed:** `ProviderEntry::prompt_cache_key` and `ModelEntry`'s
  `supports_thinking`/`supports_vision`/`supports_temperature`/
  `thinking_required` are `Option<bool>` (`None` = take the endpoint's
  value); read them through the same-named accessor methods, and write
  `Some(..)` in a struct literal.
- **Replacing a per-wire call:** build a `ProviderEntry` (a struct literal,
  or deserialize one from YAML/JSON — the `providers.yml` entry shape) and
  pass the key:

  ```rust
  let entry: ProviderEntry = serde_json::from_value(json!({
      "name": row.label, "wire": "anthropic", "default_model": row.model,
      "limits": { "rpm": row.rpm, "concurrency": row.concurrency },
  }))?;
  let llm_factory = factory_for(&entry, row.api_key.as_deref(), &http)?;
  ```

  `key` `None` or empty sends no key; an `anthropic` or `gemini` entry
  refuses that (`provider `<name>` has no API key`).
- **Behavior:** `build_user_model_resolver` now resolves through
  `resolve_model`, so a per-user catalog entry on a known endpoint gets the
  crate's facts too. An unset field can't opt out of the endpoint's
  embedded value: `thinking_control: null` on a `zai`/`zai_paas` endpoint,
  or a `limits` axis set to `null` there, now gets z.ai's value back.
  `skutter`'s Anthropic and Gemini entries now report a missing key as
  `<KEY_ENV> is not set for provider `<name>``, like the OpenAI-compat ones.

What site and nexial can delete (audited read-only: site at `master`
`e9a160e`, still on the 0.6 factories; nexial at `48133d5c`):

- **site** —
  - `src/ai/catalog/factory.rs`: `build_factory`'s per-`kind` dispatch and
    `ollama_base_url`. Map the row to an entry (`ollama` → `wire: openai`
    with `base_url` defaulting to `http://localhost:11434/v1`) and call
    `factory_for`; keep `positive_u32`/`positive_usize` only to clamp the
    row into `limits`.
  - `src/ai/catalog.rs` `model_resolver`: the hand-built `ResolvedModel`
    with `generation: None` — `resolve_model` returns the model's generation
    defaults and context window for every model the crate knows.
  - `src/ai/catalog/throttle.rs`: `provider_endpoint_label` →
    `entry.endpoint()`; `DEFAULT_CONCURRENCY_FALLBACK` →
    `entry.limits.or(RateLimits::DEFAULT).concurrency`.
  - `llm_models.context_window` and the `supports_temperature` /
    `supports_reasoning_effort` / `supports_thinking` columns duplicate what
    the crate knows for its models; keep them only for models it doesn't.
- **nexial** —
  - `src/ai/engine/providers/catalog.rs` keeps building a `Catalog` for
    `build_user_model_resolver`; `model_entry` can stop emitting a row for
    a model the crate knows (or keep only what it wants to override). Its
    rows no longer strip a Claude model of its adaptive-thinking shape or a
    GLM model of its effort tiers or its capability flags — the unset
    fields now come from the crate, so a listed Claude model keeps
    `supports_temperature: false` and its thinking replay, and a listed
    GLM-5.3 stays `thinking_required`.
  - Nothing to add for z.ai: an entry on the Coding Plan or pay-as-you-go
    base now gets the `thinking` control object, the endpoint's concurrency
    cap and the per-model caps it was missing.
