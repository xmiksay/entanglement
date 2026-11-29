//! What one [`ProviderEntry`] knows about its endpoint (#940): where requests
//! go, the per-request limits, and the facts the embedded catalog already
//! holds for that endpoint. An embedder builds an entry from its own storage
//! (a DB row: wire, base URL, models it lists) and the provider crate supplies
//! the rest, so no embedder restates z.ai's thinking dialect, its per-model
//! caps or a Claude model's thinking shape.

use std::sync::{Arc, OnceLock};

use super::{Catalog, ModelEntry, ProviderEntry, Wire};

/// The embedded defaults, parsed once — consulted on every factory build.
fn builtin() -> &'static Catalog {
    static BUILTIN: OnceLock<Catalog> = OnceLock::new();
    BUILTIN.get_or_init(Catalog::builtin)
}

impl Wire {
    /// The base URL this wire's client talks to when an entry names none.
    pub(crate) fn default_base(self) -> &'static str {
        match self {
            Wire::Openai => crate::openai::OPENAI_BASE,
            Wire::Anthropic => crate::anthropic::ANTHROPIC_BASE,
            Wire::Gemini => crate::gemini::GEMINI_BASE,
            Wire::OpenaiResponses => crate::openai_responses::OPENAI_RESPONSES_BASE,
        }
    }
}

impl ProviderEntry {
    /// The base URL requests go to: `base_url`, else the wire's own default.
    pub fn endpoint(&self) -> &str {
        self.base_url
            .as_deref()
            .unwrap_or_else(|| self.wire.default_base())
    }

    /// The model `id` this entry lists.
    pub fn model(&self, id: &str) -> Option<&ModelEntry> {
        self.models.iter().find(|m| m.id == id)
    }

    /// Per request, this endpoint's `limits` plus the requested model's own
    /// (#550 — resolved against the request's model, not the client's
    /// construction-time one).
    pub(crate) fn limits_resolver(&self) -> crate::LimitsResolver {
        let entry = Arc::new(self.clone());
        Arc::new(move |model: &str| crate::RequestLimits {
            endpoint: entry.limits,
            model: entry.model(model).map(|m| m.limits).unwrap_or_default(),
        })
    }

    /// The embedded entry serving the same endpoint on the same wire. `None`
    /// for an entry named like an embedded one — the catalog merge already
    /// folded the defaults into it, and its own values must win (a user's
    /// `prompt_cache_key: false`) — and for an endpoint the crate doesn't know.
    fn builtin_twin(&self) -> Option<&'static ProviderEntry> {
        let builtin = builtin();
        if builtin.provider(&self.name).is_some() {
            return None;
        }
        let endpoint = crate::client::normalize_endpoint(self.endpoint());
        builtin.providers.iter().find(|p| {
            p.wire == self.wire && crate::client::normalize_endpoint(p.endpoint()) == endpoint
        })
    }

    /// This entry with what it leaves unset taken from its
    /// [twin](Self::builtin_twin): unset limit axes, the thinking dialect,
    /// the `prompt_cache_key` hint, and every model it doesn't list. A
    /// model the entry lists is taken as given, whole.
    pub(crate) fn with_builtin_facts(&self) -> ProviderEntry {
        let mut entry = self.clone();
        let Some(twin) = self.builtin_twin() else {
            return entry;
        };
        entry.limits = entry.limits.or(twin.limits);
        entry.thinking_control = entry.thinking_control.or(twin.thinking_control);
        entry.prompt_cache_key |= twin.prompt_cache_key;
        for model in &twin.models {
            if self.model(&model.id).is_none() {
                entry.models.push(model.clone());
            }
        }
        entry
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ThinkingControl;

    fn entry(yaml: &str) -> ProviderEntry {
        serde_yaml::from_str(yaml).expect("provider entry parses")
    }

    #[test]
    fn endpoint_defaults_to_the_wires_base() {
        let anthropic = entry("name: a\nwire: anthropic\ndefault_model: m\n");
        assert_eq!(anthropic.endpoint(), crate::anthropic::ANTHROPIC_BASE);
        let proxy = entry("name: p\nbase_url: http://proxy.example/v1\ndefault_model: m\n");
        assert_eq!(proxy.endpoint(), "http://proxy.example/v1");
    }

    #[test]
    fn an_entry_on_a_known_endpoint_gets_its_facts() {
        // A DB row: a z.ai Coding Plan base (trailing slash, odd case) and
        // one model the crate doesn't know.
        let row = entry(
            "name: row-17\nbase_url: https://API.z.ai/api/coding/paas/v4/\n\
             default_model: glm-5.3\nmodels:\n  - id: glm-local\n",
        );
        let full = row.with_builtin_facts();
        assert_eq!(full.thinking_control, Some(ThinkingControl::Zai));
        assert_eq!(full.limits.concurrency, Some(5));
        let flash = full.model("glm-4.7-flash").expect("known model inherited");
        assert_eq!(flash.limits.concurrency, Some(1));
        assert!(full.model("glm-5.3").expect("inherited").thinking_required);
        assert!(
            full.model("glm-local").is_some(),
            "the row's own model stays"
        );
    }

    #[test]
    fn the_entrys_own_values_win() {
        let row = entry(
            "name: row-1\nwire: anthropic\ndefault_model: claude-sonnet-5\n\
             limits: { concurrency: 1 }\n\
             models:\n  - id: claude-sonnet-5\n    context_window: 1234\n",
        );
        let full = row.with_builtin_facts();
        assert_eq!(full.limits.concurrency, Some(1));
        let own = full.model("claude-sonnet-5").expect("listed");
        assert_eq!(
            own.context_window,
            Some(1234),
            "a listed model is taken whole"
        );
        assert!(full.model("claude-fable-5-1").is_some());
    }

    #[test]
    fn unknown_endpoints_and_embedded_names_get_nothing_added() {
        let proxy = entry("name: p\nbase_url: http://proxy.example/v1\ndefault_model: glm-5.3\n");
        assert!(proxy.with_builtin_facts().models.is_empty());
        // Same endpoint, other wire: no twin.
        let responses =
            entry("name: r\nwire: gemini\nbase_url: https://api.openai.com/v1\ndefault_model: m\n");
        assert!(responses.with_builtin_facts().models.is_empty());
        // An embedded name already went through the catalog merge.
        let openai =
            entry("name: openai\nbase_url: https://api.openai.com/v1\ndefault_model: gpt-4o\n");
        let full = openai.with_builtin_facts();
        assert!(!full.prompt_cache_key);
        assert!(full.models.is_empty());
    }

    #[test]
    fn limits_resolver_pairs_the_endpoint_with_the_requested_model() {
        let zai = Catalog::builtin().provider("zai").cloned().expect("zai");
        let resolve = zai.limits_resolver();
        let flash = resolve("glm-4.7-flash");
        assert_eq!(flash.endpoint.concurrency, Some(5));
        assert_eq!(flash.model.concurrency, Some(1));
        let unknown = resolve("no-such-model");
        assert_eq!(unknown.endpoint.concurrency, Some(5));
        assert_eq!(unknown.model, crate::RateLimits::default());
    }
}
