//! Provider selection at startup: env/config/auto-detect precedence over the
//! catalog, resolved to the backend and model facts the engine builder takes.

use std::collections::HashMap;
use std::sync::Arc;

use entanglement_core::{EchoLlm, Llm, ModelChoice};
use entanglement_provider::{
    Catalog, GenerationParams, HttpClient, LlmFactory, ModelInfo, ModelPricing, ModelResolver,
    ProviderEntry, ResolvedModel,
};

use crate::config;

/// The provider [`select_provider`] picked: its backend plus the model facts
/// `Engine::builder` prices and budgets with.
pub(crate) struct Selected {
    pub(crate) llm_factory: LlmFactory,
    /// The provider and model the backend runs; `None` for the echo stub.
    pub(crate) default_model: Option<ModelChoice>,
    pub(crate) generation: Option<GenerationParams>,
    pub(crate) pricing: HashMap<String, ModelPricing>,
    pub(crate) info: ModelInfo,
    /// The catalog provider name (`echo` for the stub).
    pub(crate) name: String,
}

/// Resolve the active provider from the catalog:
///
/// - `ENTANGLEMENT_PROVIDER=<name>`, else the user config's `provider`, looks
///   `<name>` up **in the catalog** (so user-defined providers work); `echo`
///   stays a built-in stub. A missing key for the named provider exits cleanly.
/// - neither set → auto-detect by iterating catalog order and picking the first
///   provider whose `key_env` is set and non-empty (keyless Ollama is skipped),
///   else print an actionable hint and exit 2 — `EchoLlm` is never a silent
///   fallback (#732, ADR-0222).
///
/// Precedence is env > config > auto-detect, mirroring every other setting.
pub(crate) fn select_provider(
    catalog: &Catalog,
    http_client: &HttpClient,
    user_config: &config::Config,
) -> Selected {
    let selected = std::env::var("ENTANGLEMENT_PROVIDER")
        .ok()
        .or_else(|| user_config.provider.clone());
    match selected.as_deref() {
        Some("echo") => echo_selected(),
        Some(name) => {
            let Some(entry) = catalog.provider(name) else {
                eprintln!(
                    "skutter: unknown provider='{name}' \
                     (not in catalog: {}, or echo)",
                    catalog_names(catalog)
                );
                std::process::exit(2);
            };
            wire_selected(entry, http_client, catalog, user_config).unwrap_or_else(|| {
                exit_missing_key(
                    &entry.name,
                    entry.key_env.as_deref().unwrap_or("its API key"),
                )
            })
        }
        None => {
            for entry in &catalog.providers {
                // Auto-detect only over keyed providers (keyless Ollama can't be
                // sniffed and stays opt-in), first one with a key present wins.
                if entry.key_env.as_deref().and_then(env_nonempty).is_some() {
                    if let Some(selected) = wire_selected(entry, http_client, catalog, user_config)
                    {
                        return selected;
                    }
                }
            }
            // No silent echo (#732, ADR-0222): echo is explicit-only. The TUI
            // never gets here unconfigured — it onboards (or the user picks
            // echo) before boot.
            crate::provider_setup::exit_no_provider(catalog)
        }
    }
}

/// Comma-joined provider names, for the unknown-provider diagnostic.
fn catalog_names(catalog: &Catalog) -> String {
    catalog
        .providers
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>()
        .join("|")
}

/// Explicit `ENTANGLEMENT_PROVIDER` set but its key env var is absent: exit
/// cleanly (like the unknown-provider branch) instead of panicking on `.expect`.
fn exit_missing_key(provider: &str, key_env: &str) -> ! {
    eprintln!("skutter: ENTANGLEMENT_PROVIDER={provider} requires {key_env} to be set");
    std::process::exit(2);
}

pub(crate) fn env_nonempty(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => Some(v),
        _ => None,
    }
}

/// Resolve a catalog provider. Returns `None` when a keyed provider's key
/// env is absent.
fn wire_selected(
    entry: &ProviderEntry,
    http_client: &HttpClient,
    catalog: &Catalog,
    user_config: &config::Config,
) -> Option<Selected> {
    let model = model_for(entry, user_config);
    // The same resolution as a live switch (#218), so startup and `SetModel`
    // bind wire/base/key identically.
    let resolved = resolve_entry(entry, &model, http_client).ok()?;
    eprintln!("skutter: provider={} model={model}", entry.name);
    let info = model_info_for(entry, &model);
    Some(Selected {
        llm_factory: resolved.llm_factory,
        default_model: Some(ModelChoice::new(&entry.name, model)),
        generation: resolved.generation,
        pricing: pricing_map(catalog),
        info,
        name: entry.name.clone(),
    })
}

/// Model id from `{NAME}_MODEL` env, else the user config's `model`, else the
/// entry's `default_model` (env > config > catalog default).
fn model_for(entry: &ProviderEntry, user_config: &config::Config) -> String {
    let name = entry.name.to_uppercase();
    env_nonempty(&format!("{name}_MODEL"))
        .or_else(|| user_config.model.clone())
        .unwrap_or_else(|| entry.default_model.clone())
}

/// Resolve `(entry, model)` through the provider crate with skutter's env
/// layer on top: the key from `entry.key_env` in the process env (keyless
/// when the entry names none), the base from `{NAME}_API_BASE`. `Err` when a
/// keyed provider's key is unset — startup maps it to a skip, a live switch
/// surfaces it to the head.
fn resolve_entry(
    entry: &ProviderEntry,
    model: &str,
    http_client: &HttpClient,
) -> Result<ResolvedModel, String> {
    let key = match &entry.key_env {
        Some(var) => Some(
            env_nonempty(var)
                .ok_or_else(|| format!("{var} is not set for provider `{}`", entry.name))?,
        ),
        None => None,
    };
    entanglement_provider::resolve_model(&with_env_base(entry), model, key.as_deref(), http_client)
        .map_err(|e| e.to_string())
}

/// `entry` with its base URL as [`base_from`] resolves it.
fn with_env_base(entry: &ProviderEntry) -> ProviderEntry {
    let mut entry = entry.clone();
    entry.base_url = base_from(env_nonempty, &entry);
    entry
}

/// Endpoint base URL: `{NAME}_API_BASE` env > the entry's `base_url` (the
/// embedded catalog deep-merged under the user `providers.yml`); `None` leaves
/// the wire's own default. The legacy `{NAME}_BASE` spelling is retired
/// (ADR-0213). Takes the env lookup so the precedence is unit-testable
/// without mutating process env (#747).
fn base_from(env: impl Fn(&str) -> Option<String>, entry: &ProviderEntry) -> Option<String> {
    env(&format!("{}_API_BASE", entry.name.to_uppercase())).or_else(|| entry.base_url.clone())
}

/// Build the live model/provider resolver the engine calls on `SetModel`
/// (#218): the same resolution as startup for an explicit `(provider,
/// model)`, minus the model-default fallback (the head chose the model). The
/// captured `HttpClient` keeps endpoint pools warm across switches (#217).
/// Single-user: the resolving session's user is ignored — a multi-user
/// embedder wires `entanglement_provider::build_user_model_resolver` here
/// instead (ADR-0184).
pub(crate) fn build_model_resolver(catalog: Catalog, http_client: HttpClient) -> ModelResolver {
    Arc::new(move |_user, provider: &str, model: &str| {
        let entry = catalog
            .provider(provider)
            .ok_or_else(|| format!("unknown provider `{provider}`"))?;
        resolve_entry(entry, model, &http_client)
    })
}

/// Summarize the chosen model from the entry the resolution sees — its
/// endpoint's embedded facts filled in — so a model known only through the
/// endpoint gets both its display name and its window.
fn model_info_for(entry: &ProviderEntry, model: &str) -> ModelInfo {
    let full = with_env_base(entry).with_builtin_facts();
    ModelInfo::from_catalog(full.model(model), model)
}

/// Per-model USD pricing keyed by model id, flattened across every provider in
/// the catalog (#192). The engine looks a turn's effective model up here to price
/// its reported usage; a model with no `pricing` block is simply absent (unknown
/// cost). Later providers win on a duplicate id, matching the catalog's own
/// `model_by_id` precedence.
fn pricing_map(catalog: &Catalog) -> HashMap<String, ModelPricing> {
    let mut map = HashMap::new();
    for provider in &catalog.providers {
        for model in &provider.models {
            if let Some(pricing) = model.pricing {
                map.insert(model.id.clone(), pricing);
            }
        }
    }
    map
}

fn echo_model_info() -> ModelInfo {
    ModelInfo {
        id: "echo".to_string(),
        display_name: "echo mode (no provider)".to_string(),
        context_window: None,
    }
}

fn echo_selected() -> Selected {
    eprintln!("skutter: provider=echo (history-debugging stub)");
    Selected {
        llm_factory: Arc::new(|| Box::new(EchoLlm) as Box<dyn Llm>),
        default_model: None,
        generation: None,
        pricing: HashMap::new(),
        info: echo_model_info(),
        name: "echo".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A catalog of the embedded defaults deep-merged under a user
    /// `providers.yml` — the real two-file layering.
    fn catalog_with_user(yaml: &str) -> Catalog {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("providers.yml");
        std::fs::write(&path, yaml).unwrap();
        Catalog::load_from(&path).unwrap()
    }

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn base_precedence_is_env_then_user_yaml_then_embedded() {
        let embedded = Catalog::builtin();
        let ollama = embedded.provider("ollama").unwrap();
        // Embedded alone.
        let builtin = base_from(env_of(&[]), ollama);
        assert_ne!(builtin.as_deref(), Some("http://user.example/v1"));

        // The user file wins over the embedded entry...
        let user = catalog_with_user(
            "providers:\n  - name: ollama\n    base_url: http://user.example/v1\n",
        );
        let ollama = user.provider("ollama").unwrap();
        assert_eq!(
            base_from(env_of(&[]), ollama).as_deref(),
            Some("http://user.example/v1")
        );
        // ...and the env var wins over both.
        assert_eq!(
            base_from(
                env_of(&[("OLLAMA_API_BASE", "http://env.example/v1")]),
                ollama
            )
            .as_deref(),
            Some("http://env.example/v1")
        );
    }

    #[test]
    fn the_retired_base_alias_is_not_read() {
        let user = catalog_with_user(
            "providers:\n  - name: ollama\n    base_url: http://user.example/v1\n",
        );
        let ollama = user.provider("ollama").unwrap();
        assert_eq!(
            base_from(
                env_of(&[("OLLAMA_BASE", "http://legacy.example/v1")]),
                ollama
            )
            .as_deref(),
            Some("http://user.example/v1")
        );
    }

    #[test]
    fn rate_limits_are_catalog_data_from_the_user_yaml() {
        // No env tier any more (ADR-0213): the merged entry is the answer.
        let user = catalog_with_user(
            "providers:\n  - name: zai\n    limits: { rpm: 7, concurrency: 2 }\n",
        );
        let zai = user.provider("zai").unwrap();
        assert_eq!((zai.limits.rpm, zai.limits.concurrency), (Some(7), Some(2)));
    }

    #[test]
    fn model_info_takes_name_and_window_from_the_endpoints_facts() {
        // A user entry under its own name on Anthropic's endpoint, listing
        // nothing: both fields come from the same filled entry.
        let user = catalog_with_user(
            "providers:\n  - name: my_claude\n    wire: anthropic\n    \
             key_env: MY_CLAUDE_KEY\n    default_model: claude-sonnet-5\n",
        );
        let entry = user.provider("my_claude").unwrap();
        let info = model_info_for(entry, "claude-sonnet-5");
        assert_eq!(info.display_name, "Claude Sonnet 5");
        assert_eq!(info.context_window, Some(1_000_000));
        let unknown = model_info_for(entry, "claude-next");
        assert_eq!(unknown.display_name, "claude-next");
        assert_eq!(unknown.context_window, None);
    }
}
