//! The one way to build an LLM backend (#940): a catalog entry plus its API
//! key. The entry names the wire, the endpoint and the models; this crate
//! supplies everything else — the wire's default base URL, the endpoint's and
//! each model's limits, the retry/pool behaviour of the shared [`HttpClient`],
//! and each model's thinking/effort/temperature facts, filled in from the
//! embedded catalog for an endpoint it knows. An embedder that stores
//! providers in its own database builds a [`ProviderEntry`] from a row and
//! never touches a wire client.

use std::sync::Arc;

use anyhow::{anyhow, Result};

use crate::anthropic::AnthropicLlm;
use crate::catalog::{ModelEntry, ProviderEntry, Wire};
use crate::client::HttpClient;
use crate::gemini::GeminiLlm;
use crate::openai::OpenAiLlm;
use crate::openai_responses::OpenAiResponsesLlm;
use crate::{Llm, LlmFactory, ResolvedModel};

/// Build the [`LlmFactory`] for `entry`, bound to its `default_model` (a
/// request naming another model still gets that model's limits and thinking
/// facts). `key` is the endpoint's API key; `None` or empty sends none, which
/// an Anthropic or Gemini entry refuses here. Share one `http` across every
/// entry: its pool is what keys rate limits per endpoint and key.
pub fn factory_for(
    entry: &ProviderEntry,
    key: Option<&str>,
    http: &HttpClient,
) -> Result<LlmFactory> {
    build(Arc::new(entry.with_builtin_facts()), key, http)
}

/// Resolve `model` on `entry` into everything a session switch needs: the
/// factory bound to `model`, plus its generation defaults and context window
/// (from the entry, else the embedded catalog). The body of a
/// [`ModelResolver`](crate::ModelResolver).
pub fn resolve_model(
    entry: &ProviderEntry,
    model: &str,
    key: Option<&str>,
    http: &HttpClient,
) -> Result<ResolvedModel> {
    let mut entry = entry.with_builtin_facts();
    entry.default_model = model.to_string();
    let entry = Arc::new(entry);
    let llm_factory = build(Arc::clone(&entry), key, http)?;
    let facts = entry.model(model);
    Ok(ResolvedModel {
        provider: entry.name.clone(),
        model: model.to_string(),
        llm_factory,
        generation: facts.map(ModelEntry::generation_params),
        context_window: facts.and_then(|m| m.context_window).map(|w| w as usize),
    })
}

fn build(entry: Arc<ProviderEntry>, key: Option<&str>, http: &HttpClient) -> Result<LlmFactory> {
    let key = key.filter(|k| !k.is_empty()).map(str::to_string);
    let required = || {
        key.clone()
            .ok_or_else(|| anyhow!("provider `{}` has no API key", entry.name))
    };
    let base = entry.endpoint().to_string();
    let model = entry.default_model.clone();
    let limits = entry.limits_resolver();
    let http = http.clone();
    Ok(match entry.wire {
        Wire::Openai => shared(OpenAiLlm::new(
            base,
            key,
            model,
            limits,
            entry.prompt_cache_key(),
            entry.thinking_spec_resolver(),
            http,
        )),
        Wire::OpenaiResponses => shared(OpenAiResponsesLlm::new(
            base,
            key,
            model,
            limits,
            entry.thinking_spec_resolver(),
            http,
        )),
        Wire::Anthropic => shared(AnthropicLlm::new(
            base,
            required()?,
            model,
            limits,
            entry.anthropic_model_spec(&entry.default_model),
            http,
        )),
        Wire::Gemini => shared(GeminiLlm::new(base, required()?, model, limits, http)),
    })
}

/// Each session gets its own clone; the clients are cheap to clone (the
/// HTTP pool inside is `Arc`-shared).
fn shared<L: Llm + Clone + Send + Sync + 'static>(llm: L) -> LlmFactory {
    Arc::new(move || Box::new(llm.clone()) as Box<dyn Llm>)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::test_http_client;

    fn entry(yaml: &str) -> ProviderEntry {
        serde_yaml::from_str(yaml).expect("provider entry parses")
    }

    #[test]
    fn keyed_wires_refuse_a_missing_or_empty_key() {
        let http = test_http_client();
        for wire in ["anthropic", "gemini"] {
            let e = entry(&format!("name: row\nwire: {wire}\ndefault_model: m\n"));
            for key in [None, Some("")] {
                let err = factory_for(&e, key, &http).err().expect("refused");
                assert!(err.to_string().contains("no API key"), "{wire}: {err}");
            }
            assert!(factory_for(&e, Some("k"), &http).is_ok());
        }
    }

    #[test]
    fn openai_wires_run_keyless() {
        let http = test_http_client();
        for wire in ["openai", "openai_responses"] {
            let e = entry(&format!(
                "name: row\nwire: {wire}\nbase_url: http://localhost:1/v1\ndefault_model: m\n"
            ));
            assert!(factory_for(&e, None, &http).is_ok(), "{wire}");
        }
    }

    #[test]
    fn resolve_model_takes_the_facts_of_a_known_endpoint() {
        // A DB row on Anthropic's endpoint listing no models: the crate knows
        // the model's window and generation defaults.
        let row = entry("name: row-3\nwire: anthropic\ndefault_model: claude-sonnet-5\n");
        let resolved = resolve_model(&row, "claude-sonnet-5", Some("k"), &test_http_client())
            .expect("resolves");
        assert_eq!(resolved.provider, "row-3");
        assert_eq!(resolved.model, "claude-sonnet-5");
        assert!(resolved.context_window.is_some());
        assert!(resolved.generation.is_some());
        // An unknown model resolves too, with no facts to offer.
        let unknown =
            resolve_model(&row, "claude-next", Some("k"), &test_http_client()).expect("resolves");
        assert_eq!(unknown.context_window, None);
        assert!(unknown.generation.is_none());
    }
}
