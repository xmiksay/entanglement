//! What a session's script surface already claims before its embedder
//! bindings are laid over it (ADR-0272): the registered tools'
//! [`ScriptBinding`]s and the host namespaces' functions. Computed once
//! per launch — or per `list_skills` — so the run, the binding of the
//! embedder sets and their listing all agree on one answer.

use std::collections::BTreeSet;

use entanglement_core::SessionId;

use crate::host_ns::{HostFn, HostNamespace, ScriptBinding};
use crate::script_ident::script_ident;
use crate::tools::ToolRegistry;

pub(crate) struct Claims {
    /// The registered tools' valid bindings, as the run installs them.
    pub tool_bindings: Vec<(String, ScriptBinding)>,
    /// The host namespaces resolved for the session: `(namespace, backing
    /// tool, functions)`.
    pub host_namespaces: Vec<(String, String, Vec<HostFn>)>,
    /// Every function path the two above install.
    paths: BTreeSet<String>,
    /// Their module roots, plus every host namespace's (resolved or not).
    roots: BTreeSet<String>,
}

impl Claims {
    pub(crate) fn new(
        tools: &ToolRegistry,
        namespaces: &[HostNamespace],
        session: &SessionId,
    ) -> Self {
        let tool_bindings = super::spec::tool_bindings(tools);
        let host_namespaces: Vec<_> = namespaces
            .iter()
            .filter_map(|ns| {
                let fns = (ns.resolver)(session)?;
                Some((ns.name.clone(), ns.tool.clone(), fns))
            })
            .collect();
        let mut paths: BTreeSet<String> = tool_bindings
            .iter()
            .map(|(_, b)| b.path.to_string())
            .collect();
        for (ns, _, fns) in &host_namespaces {
            for f in fns {
                paths.insert(format!("{}::{}", script_ident(ns), script_ident(&f.name)));
            }
        }
        let roots = tool_bindings
            .iter()
            .filter_map(|(_, b)| b.path.split("::").next().map(str::to_string))
            .chain(namespaces.iter().map(|ns| script_ident(&ns.name)))
            .collect();
        Self {
            tool_bindings,
            host_namespaces,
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

    #[test]
    fn host_functions_are_claimed_at_their_script_paths() {
        use std::sync::Arc;
        let ns = HostNamespace {
            name: "infra".into(),
            tool: "invoke".into(),
            resolver: Arc::new(|_: &SessionId| {
                Some(vec![HostFn {
                    name: "deploy".into(),
                    description: String::new(),
                }])
            }),
        };
        let claims = Claims::new(&ToolRegistry::new(), &[ns], &SessionId::new("s"));
        assert_eq!(claims.clash("infra::deploy::now"), Some("infra::deploy"));
        assert_eq!(claims.clash("infra::status"), None);
        assert!(claims.roots().contains("infra"));
    }
}
