//! The engine's binding sets and the per-session selection.

use std::collections::BTreeSet;
use std::sync::Arc;

use super::{BindingSet, BindingSetDoc};

/// The engine's binding sets and its default selection. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct BindingSets {
    sets: Arc<[Arc<BindingSet>]>,
    defaults: Arc<[String]>,
}

impl BindingSets {
    /// Every set is in the default selection. `Err` on a bad name or
    /// signature, a set given twice, or a set path at or under one set's
    /// function (`kb` with `admin` beside a `kb::admin` or `kb::admin::x`
    /// set).
    pub fn new(sets: Vec<BindingSet>) -> anyhow::Result<Self> {
        let mut names = BTreeSet::new();
        for set in &sets {
            set.check()?;
            if !names.insert(set.name.as_str()) {
                anyhow::bail!("binding set `{}` is given twice", set.name);
            }
        }
        // A set's module may not sit at or under another set's function
        // (`kb::admin` or `kb::admin::x` beside `kb` with `admin`): Rune
        // cannot hold a function and a module at one path.
        let paths: Vec<String> = sets
            .iter()
            .flat_map(|s| s.functions.iter().map(|f| s.path_of(f)))
            .collect();
        for set in &sets {
            let at_or_under =
                |p: &&String| set.name == **p || set.name.starts_with(&format!("{p}::"));
            if let Some(path) = paths.iter().find(at_or_under) {
                anyhow::bail!(
                    "binding set `{}` sits at or under the function `{path}`",
                    set.name
                );
            }
        }
        let defaults = sets.iter().map(|s| s.name.clone()).collect();
        Ok(Self {
            sets: sets.into_iter().map(Arc::new).collect(),
            defaults,
        })
    }

    /// Narrow the default selection — what a session whose policy names no
    /// sets gets — to `names`. `Err` on a name no set has.
    pub fn with_defaults(mut self, names: &[&str]) -> anyhow::Result<Self> {
        if let Some(unknown) = names.iter().find(|n| self.get(n).is_none()) {
            anyhow::bail!("default binding set `{unknown}` is not registered");
        }
        self.defaults = names.iter().map(|n| n.to_string()).collect();
        Ok(self)
    }

    pub fn get(&self, name: &str) -> Option<&BindingSet> {
        self.sets.iter().find(|s| s.name == name).map(AsRef::as_ref)
    }

    /// Every set as plain data, name-sorted.
    pub fn describe(&self) -> Vec<BindingSetDoc> {
        let mut docs: Vec<_> = self.sets.iter().map(|s| s.describe()).collect();
        docs.sort_by(|a, b| a.name.cmp(&b.name));
        docs
    }

    /// The sets a session gets, name-sorted: `chosen` (its policy's), else
    /// the defaults. A chosen name no set has is skipped, logged once.
    pub(crate) fn select(&self, chosen: Option<&[String]>) -> Vec<Arc<BindingSet>> {
        let names = chosen.unwrap_or(&self.defaults);
        let mut out: Vec<Arc<BindingSet>> = Vec::new();
        for name in names {
            match self.sets.iter().find(|s| &s.name == name) {
                Some(set) if !out.iter().any(|s| s.name == set.name) => out.push(set.clone()),
                Some(_) => {}
                None => {
                    if crate::log_once::first(&format!("binding-set\0{name}")) {
                        tracing::warn!(set = %name, "session policy names an unknown binding set");
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Every set's root module: a script library of one of these names is
    /// left out, in every session alike.
    pub(crate) fn roots(&self) -> impl Iterator<Item = String> + '_ {
        self.sets
            .iter()
            .filter_map(|s| s.name.split("::").next().map(str::to_string))
    }
}
