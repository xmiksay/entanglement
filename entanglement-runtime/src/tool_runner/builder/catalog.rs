//! The executor's provider catalog knobs (#1030): the catalog `list_models`
//! lists and the `agent` tool's `model` is checked against, and which of its
//! providers count as usable.

use std::sync::{Arc, RwLock};

use entanglement_core::Catalog;

use super::ToolExecutorBuilder;
use crate::provider_catalog::ProviderUsable;

impl ToolExecutorBuilder {
    /// The provider/model catalog `list_models` lists and `agent`'s `model`
    /// parameter is validated against. Default: none — both report "no
    /// catalog configured".
    pub fn catalog(self, catalog: Arc<Catalog>) -> Self {
        self.live_catalog(Arc::new(RwLock::new(Arc::unwrap_or_clone(catalog))))
    }

    /// A live-swappable provider catalog (#1030): replace the inner value
    /// and the next `list_models` or `agent` `model` check reads it.
    pub fn live_catalog(mut self, catalog: Arc<RwLock<Catalog>>) -> Self {
        self.catalog.catalog = Some(catalog);
        self
    }

    /// Which catalog providers `list_models` offers and the `agent` tool's
    /// `model` accepts (#1030). Default:
    /// [`ProviderEntry::is_usable`][entanglement_core::ProviderEntry::is_usable]
    /// — keyless, or its `key_env` var set in the process environment. An
    /// embedder whose keys live elsewhere (a database) passes its own rule;
    /// it runs on the executor's loop, so it must not block or do I/O.
    pub fn provider_usable(mut self, usable: ProviderUsable) -> Self {
        self.catalog.usable = Some(usable);
        self
    }
}
