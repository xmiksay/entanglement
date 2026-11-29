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
    pub(crate) fn limits_resolver(self: &Arc<Self>) -> crate::LimitsResolver {
        let entry = Arc::clone(self);
        Arc::new(move |model: &str| crate::RequestLimits {
            endpoint: entry.limits,
            model: entry.model(model).map(|m| m.limits).unwrap_or_default(),
        })
    }

    /// The embedded entry serving the same endpoint on the same wire, or
    /// `None` for an endpoint the crate doesn't know (a proxy).
    fn builtin_twin(&self) -> Option<&'static ProviderEntry> {
        let endpoint = crate::client::normalize_endpoint(self.endpoint());
        builtin().providers.iter().find(|p| {
            p.wire == self.wire && crate::client::normalize_endpoint(p.endpoint()) == endpoint
        })
    }

    /// This entry over its [twin](Self::builtin_twin)'s facts: every field
    /// the entry leaves unset (`None`) comes from the twin — limit axes, the
    /// thinking dialect, each optional model field — and so does every model
    /// it doesn't list. A flag (`prompt_cache_key`, a listed model's
    /// `supports_*`/`thinking_required`) has no unset state, so the entry's
    /// own value stands. An entry that went through the catalog merge
    /// already carries the twin's values, so a user override there keeps
    /// working.
    pub(crate) fn with_builtin_facts(&self) -> ProviderEntry {
        let mut entry = self.clone();
        let Some(twin) = self.builtin_twin() else {
            return entry;
        };
        entry.limits = entry.limits.or(twin.limits);
        entry.thinking_control = entry.thinking_control.or(twin.thinking_control);
        for known in &twin.models {
            match entry.models.iter_mut().find(|m| m.id == known.id) {
                Some(model) => model.fill_from(known),
                None => entry.models.push(known.clone()),
            }
        }
        entry
    }
}

impl ModelEntry {
    /// Take every field this entry leaves unset from `known`, the embedded
    /// catalog's entry for the same model on the same endpoint.
    fn fill_from(&mut self, known: &ModelEntry) {
        // Destructured so a new field can't be skipped silently. The flags
        // are the entry's own claim: a `bool` has no unset state to fill.
        let ModelEntry {
            id: _,
            display_name,
            context_window,
            max_output_tokens,
            supports_thinking: _,
            supports_vision: _,
            thinking_budget_tokens,
            thinking_style,
            thinking_format,
            replay_thinking,
            supports_temperature: _,
            default_temperature,
            default_reasoning_effort,
            effort_tiers,
            thinking_required: _,
            limits,
            pricing,
        } = known;
        if self.display_name.is_none() {
            self.display_name.clone_from(display_name);
        }
        self.context_window = self.context_window.or(*context_window);
        self.max_output_tokens = self.max_output_tokens.or(*max_output_tokens);
        self.thinking_budget_tokens = self.thinking_budget_tokens.or(*thinking_budget_tokens);
        self.thinking_style = self.thinking_style.or(*thinking_style);
        self.thinking_format = self.thinking_format.or(*thinking_format);
        self.replay_thinking = self.replay_thinking.or(*replay_thinking);
        self.default_temperature = self.default_temperature.or(*default_temperature);
        self.default_reasoning_effort = self.default_reasoning_effort.or(*default_reasoning_effort);
        self.effort_tiers = self.effort_tiers.or(*effort_tiers);
        self.limits = self.limits.or(*limits);
        self.pricing = self.pricing.or(*pricing);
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
    fn the_entrys_own_values_win_and_listed_models_take_the_unset_facts() {
        // nexial's shape: the row lists the model with its window only.
        let row = entry(
            "name: row-1\nwire: anthropic\ndefault_model: claude-sonnet-5\n\
             limits: { concurrency: 1 }\n\
             models:\n  - id: claude-sonnet-5\n    context_window: 1234\n",
        );
        let full = row.with_builtin_facts();
        assert_eq!(full.limits.concurrency, Some(1));
        let own = full.model("claude-sonnet-5").expect("listed");
        assert_eq!(own.context_window, Some(1234), "the row's value wins");
        let catalog = Catalog::builtin();
        let known = catalog
            .model("anthropic", "claude-sonnet-5")
            .expect("embedded");
        assert_eq!(own.thinking_style, known.thinking_style);
        assert_eq!(own.effort_tiers, known.effort_tiers);
        assert_eq!(own.max_output_tokens, known.max_output_tokens);
        assert!(own.supports_temperature, "a flag is the row's own claim");
        assert!(full.model("claude-fable-5-1").is_some());
    }

    #[test]
    fn an_entry_named_like_an_embedded_one_still_gets_the_facts() {
        // A DB row that happens to be called `zai`: not merged by name, so
        // the endpoint match must still supply z.ai's dialect.
        let row = entry(
            "name: zai\nbase_url: https://api.z.ai/api/coding/paas/v4\ndefault_model: glm-5.3\n",
        );
        let full = row.with_builtin_facts();
        assert_eq!(full.thinking_control, Some(ThinkingControl::Zai));
        assert!(full.model("glm-5.3").is_some());
    }

    #[test]
    fn a_user_override_of_a_flag_survives() {
        // skutter's merged `openai` entry with the hint switched off.
        let mut openai = Catalog::builtin()
            .provider("openai")
            .cloned()
            .expect("openai");
        openai.prompt_cache_key = false;
        assert!(!openai.with_builtin_facts().prompt_cache_key);
    }

    #[test]
    fn unknown_endpoints_get_nothing_added() {
        let proxy = entry("name: p\nbase_url: http://proxy.example/v1\ndefault_model: glm-5.3\n");
        assert!(proxy.with_builtin_facts().models.is_empty());
        // Same endpoint, other wire: no twin.
        let other =
            entry("name: r\nwire: gemini\nbase_url: https://api.openai.com/v1\ndefault_model: m\n");
        assert!(other.with_builtin_facts().models.is_empty());
    }

    #[test]
    fn the_merged_embedded_catalog_is_unchanged_by_its_own_facts() {
        for provider in Catalog::builtin().providers {
            let full = provider.with_builtin_facts();
            assert_eq!(
                full.models.len(),
                provider.models.len(),
                "{}",
                provider.name
            );
            assert_eq!(full.limits, provider.limits, "{}", provider.name);
            assert_eq!(full.prompt_cache_key, provider.prompt_cache_key);
            assert_eq!(full.thinking_control, provider.thinking_control);
            for (a, b) in full.models.iter().zip(&provider.models) {
                assert_eq!(a.anthropic_spec(), b.anthropic_spec(), "{}", a.id);
                assert_eq!(a.openai_thinking(), b.openai_thinking(), "{}", a.id);
            }
        }
    }

    #[test]
    fn limits_resolver_pairs_the_endpoint_with_the_requested_model() {
        let zai = Arc::new(Catalog::builtin().provider("zai").cloned().expect("zai"));
        let resolve = zai.limits_resolver();
        let flash = resolve("glm-4.7-flash");
        assert_eq!(flash.endpoint.concurrency, Some(5));
        assert_eq!(flash.model.concurrency, Some(1));
        let unknown = resolve("no-such-model");
        assert_eq!(unknown.endpoint.concurrency, Some(5));
        assert_eq!(unknown.model, crate::RateLimits::default());
    }
}
