//! The capability flags resolved to the value a backend acts on. Stored as
//! `Option<bool>` so an entry that leaves one unset takes the known
//! endpoint's value (#940); an explicit `false` from a `providers.yml` or a
//! DB row still stands.

use super::{ModelEntry, ProviderEntry};

impl ProviderEntry {
    /// Whether requests carry OpenAI's `prompt_cache_key` hint; unset is off.
    pub fn prompt_cache_key(&self) -> bool {
        self.prompt_cache_key.unwrap_or(false)
    }
}

impl ModelEntry {
    /// Extended thinking is available; unset is off.
    pub fn supports_thinking(&self) -> bool {
        self.supports_thinking.unwrap_or(false)
    }

    /// Accepts image input; unset is off, so an unknown model is never sent
    /// an image it would 400 on.
    pub fn supports_vision(&self) -> bool {
        self.supports_vision.unwrap_or(false)
    }

    /// Accepts `temperature`; unset is on.
    pub fn supports_temperature(&self) -> bool {
        self.supports_temperature.unwrap_or(true)
    }

    /// Cannot run with thinking off; unset is off.
    pub fn thinking_required(&self) -> bool {
        self.thinking_required.unwrap_or(false)
    }
}
