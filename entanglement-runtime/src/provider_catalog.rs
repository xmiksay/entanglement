//! The provider catalog the executor reads for `list_models` and the `agent`
//! tool's `model` check (#1030), and which of its providers count as usable.
//!
//! Both offer only *usable* providers: a model nothing can reach is worse to
//! offer than not listing it. The default reading of usable is
//! [`ProviderEntry::is_usable`] — keyless, or its `key_env` var is set in
//! the process environment — right for a head that loads keys into the env
//! (`skutter`), wrong for an embedder that keeps keys in a database. Such an
//! embedder sets its own [`ProviderUsable`].

use std::sync::{Arc, PoisonError, RwLock};

use entanglement_core::{Catalog, ProviderEntry};

/// Whether a catalog entry can serve a request right now — the filter
/// `list_models` and the `agent` tool's `model` check apply. Called on the
/// executor's loop: must not block or do I/O (answer from a cache). It runs
/// on a copy of the entries, never under the catalog lock, so it may read
/// the live catalog itself.
pub type ProviderUsable = Arc<dyn Fn(&ProviderEntry) -> bool + Send + Sync>;

/// The executor's catalog seam: the live catalog and the usability rule.
#[derive(Clone, Default)]
pub(crate) struct CatalogSeam {
    pub(crate) catalog: Option<Arc<RwLock<Catalog>>>,
    pub(crate) usable: Option<ProviderUsable>,
}

impl CatalogSeam {
    /// The catalog as it is at this call, cut to its usable providers.
    /// The entries are cloned under the read lock and the lock dropped
    /// before the usability rule runs: an embedder's [`ProviderUsable`]
    /// never runs under the catalog lock, so it can neither stall a writer
    /// swapping the catalog nor deadlock by reading it. A poisoned lock
    /// still holds a whole catalog: the writer swaps it in one assignment.
    pub(crate) fn usable_snapshot(&self) -> Option<Catalog> {
        let mut catalog = self
            .catalog
            .as_ref()?
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        catalog.providers.retain(|entry| self.is_usable(entry));
        Some(catalog)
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
    fn the_usable_snapshot_runs_the_rule_without_the_catalog_lock() {
        let catalog = Arc::new(RwLock::new(Catalog {
            providers: vec![
                ProviderEntry {
                    name: "db".into(),
                    ..keyed("")
                },
                ProviderEntry {
                    name: "other".into(),
                    ..keyed("")
                },
            ],
        }));
        let live = catalog.clone();
        let seam = CatalogSeam {
            catalog: Some(catalog.clone()),
            // A rule that takes the write lock would deadlock under a read
            // guard; `try_write` proves no guard is held while it runs.
            usable: Some(Arc::new(move |entry: &ProviderEntry| {
                assert!(live.try_write().is_ok(), "the catalog lock is free");
                entry.name == "db"
            })),
        };
        let snapshot = seam.usable_snapshot().expect("a catalog is set");
        let names: Vec<_> = snapshot.providers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["db"]);
        assert!(CatalogSeam::default().usable_snapshot().is_none());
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
