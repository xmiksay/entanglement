//! What a session's script surface already claims before its embedder
//! bindings are laid over it (ADR-0272): the registered tools'
//! [`ScriptBinding`]s. Computed once
//! per launch — or per `list_skills` — so the run, the binding of the
//! embedder sets and their listing all agree on one answer.

use std::collections::BTreeSet;

use crate::tool_binding::ScriptBinding;
use crate::tools::ToolRegistry;

pub(crate) struct Claims {
    /// The registered tools' valid bindings, as the run installs them.
    pub tool_bindings: Vec<(String, ScriptBinding)>,
    /// Every function path they install.
    paths: BTreeSet<String>,
    /// Their module roots.
    roots: BTreeSet<String>,
}

impl Claims {
    pub(crate) fn new(tools: &ToolRegistry) -> Self {
        let tool_bindings = super::spec::tool_bindings(tools);
        let paths = tool_bindings
            .iter()
            .map(|(_, b)| b.path.to_string())
            .collect();
        let roots = tool_bindings
            .iter()
            .filter_map(|(_, b)| b.path.split("::").next().map(str::to_string))
            .collect();
        Self {
            tool_bindings,
            paths,
            roots,
        }
    }

    /// The module roots the claimed bindings own: a script library of one
    /// of these names is left out (ADR-0271).
    pub(crate) fn roots(&self) -> &BTreeSet<String> {
        &self.roots
    }

    /// The claimed path `path` collides with: the same path, or one is a
    /// module the other's function sits in (`kb::admin` beside
    /// `kb::admin::x`) — Rune cannot hold both.
    pub(crate) fn clash(&self, path: &str) -> Option<&str> {
        self.paths
            .iter()
            .find(|p| paths_clash(p, path))
            .map(String::as_str)
    }
}

/// Whether two function paths cannot both be installed: equal, or one a
/// module prefix of the other.
fn paths_clash(a: &str, b: &str) -> bool {
    let under = |inner: &str, outer: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with("::"))
    };
    a == b || under(a, b) || under(b, a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_clashes_with_itself_and_its_module_prefixes_only() {
        assert!(paths_clash("kb::admin", "kb::admin"));
        assert!(paths_clash("kb::admin", "kb::admin::x"));
        assert!(paths_clash("kb::admin::x", "kb::admin"));
        assert!(!paths_clash("kb::admin", "kb::administer"));
        assert!(!paths_clash("kb::a", "kb::b"));
    }
}
