//! The provider catalog the executor reads for `list_models` and the `agent`
//! tool's `model` check (#1030), and which of its providers count as usable.
//!
//! Both offer only *usable* providers: a model nothing can reach is worse to
//! offer than not listing it. The default reading of usable is
//! [`ProviderEntry::is_usable`] — keyless, or its `key_env` var is set in
//! the process environment — right for a head that loads keys into the env
//! (`skutter`), wrong for an embedder that keeps keys in a database. Such an
//! embedder sets its own [`ProviderUsable`].

use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};

use entanglement_core::{Catalog, ProviderEntry};

/// Whether a catalog entry can serve a request right now — the filter
/// `list_models` and the `agent` tool's `model` check apply. Called on the
/// executor's loop: must not block or do I/O (answer from a cache).
pub type ProviderUsable = Arc<dyn Fn(&ProviderEntry) -> bool + Send + Sync>;

/// The executor's catalog seam: the live catalog and the usability rule.
#[derive(Clone, Default)]
pub(crate) struct CatalogSeam {
    pub(crate) catalog: Option<Arc<RwLock<Catalog>>>,
    pub(crate) usable: Option<ProviderUsable>,
}

impl CatalogSeam {
    /// The catalog as it is at this call. A poisoned lock still holds a
    /// whole catalog: the writer swaps it in one assignment.
    pub(crate) fn snapshot(&self) -> Option<RwLockReadGuard<'_, Catalog>> {
        let catalog = self.catalog.as_ref()?;
        Some(catalog.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Whether `entry` is usable: the embedder's rule, else
    /// [`ProviderEntry::is_usable`].
    pub(crate) fn is_usable(&self, entry: &ProviderEntry) -> bool {
        match &self.usable {
            Some(usable) => usable(entry),
            None => entry.is_usable(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyed(var: &str) -> ProviderEntry {
        ProviderEntry {
            name: "db".into(),
            default_model: "m".into(),
            key_env: Some(var.into()),
            ..Default::default()
        }
    }

    #[test]
    fn the_default_rule_reads_the_process_env() {
        let seam = CatalogSeam::default();
        assert!(!seam.is_usable(&keyed("ENTANGLEMENT_TEST_SURELY_UNSET_KEY")));
        let keyless = ProviderEntry {
            key_env: None,
            ..keyed("")
        };
        assert!(seam.is_usable(&keyless));
    }

    #[test]
    fn an_embedder_rule_replaces_the_env_check() {
        let seam = CatalogSeam {
            usable: Some(Arc::new(|entry: &ProviderEntry| entry.name == "db")),
            ..Default::default()
        };
        assert!(seam.is_usable(&keyed("ENTANGLEMENT_TEST_SURELY_UNSET_KEY")));
        let other = ProviderEntry {
            name: "other".into(),
            key_env: None,
            ..keyed("")
        };
        assert!(!seam.is_usable(&other), "the embedder's rule alone decides");
    }
}
