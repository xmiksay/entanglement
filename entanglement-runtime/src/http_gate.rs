//! The credentialed-`http()` gate (ADR-0227): which calls carry hidden
//! `http_auth` credentials, and which `(session, host)` pairs the user has
//! already approved. Shared by the `http` tool (which injects) and the
//! dispatcher (which forces the once-per-host approval), so both read one
//! definition of "credentialed".
//!
//! A credentialed call forces one approval per host per session whatever
//! the mode grades — the escape-root pattern: a class-wide `exec` allow
//! must not let a repo's script spend the user's token unseen.
//!
//! The `${VAR}` secrets resolve through the embedder's lookup, never the
//! process env (#976): an embedder may resolve them from its own store.

use std::collections::HashSet;
use std::sync::Mutex;

use entanglement_core::SessionId;

use crate::http_auth::{HttpAuth, HttpAuthEntry, ProjectHttpRules, ResolvedAuth};
use crate::tool_names::HTTP_TOOL;

/// Resolves a `${VAR}` an `http_auth` credential names to its value.
type SecretLookup = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct HttpGate {
    auth: HttpAuth,
    secrets: SecretLookup,
    approved: Mutex<HashSet<(SessionId, String)>>,
    /// Per mode, project-layer-only `http(...)` rules: never the explicit
    /// unlock (ADR-0227).
    untrusted_rules: ProjectHttpRules,
}

/// No credentials: every `http` call goes out bare.
impl Default for HttpGate {
    fn default() -> Self {
        Self::new(HttpAuth::default(), |_| None)
    }
}

impl HttpGate {
    /// `secrets` resolves the `${VAR}`s in `auth` at send time (`skutter`
    /// passes the process env). Building a gate hides every `${VAR}` its
    /// credentials reference from all child processes
    /// (`crate::secret_env`) — whoever can resolve the secret is the only
    /// place it may live.
    pub fn new(
        auth: HttpAuth,
        secrets: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        crate::secret_env::hide(auth.referenced_vars());
        Self {
            auth,
            secrets: Box::new(secrets),
            approved: Mutex::default(),
            untrusted_rules: ProjectHttpRules::new(),
        }
    }

    /// Rules that grade but never count as an explicit `http(...)` allow —
    /// per mode, the ones only `config.yml`'s project layer declares.
    pub fn with_untrusted_rules(mut self, rules: ProjectHttpRules) -> Self {
        self.untrusted_rules = rules;
        self
    }

    pub fn is_untrusted_rule(&self, mode: &str, key: &str) -> bool {
        self.untrusted_rules
            .get(mode)
            .is_some_and(|rules| rules.iter().any(|(k, _)| k == key))
    }

    /// The credentials to inject for `url`, `${VAR}`s resolved through the
    /// embedder's lookup; empty when no entry matches (the request goes out
    /// bare). An unresolvable var is an error naming the var.
    pub fn credentials_for(&self, url: &str) -> Result<ResolvedAuth, String> {
        match self.entry_for_url(url) {
            Some(entry) => entry.resolve(&self.secrets),
            None => Ok(ResolvedAuth::default()),
        }
    }

    /// The entry credentials for `url` come from: https only, host matched
    /// exactly or at a dot boundary.
    fn entry_for_url(&self, url: &str) -> Option<&HttpAuthEntry> {
        let (scheme, host) = entanglement_core::web_fetch::scheme_and_host(url)?;
        (scheme == "https")
            .then(|| self.auth.entry_for(&host).map(|(_, entry)| entry))
            .flatten()
    }

    /// The host an `http` call would authenticate for, or `None` when it
    /// carries no credentials (another tool, plain http, no matching entry).
    pub fn credentialed_host(&self, tool: &str, input: &str) -> Option<String> {
        if tool != HTTP_TOOL || self.auth.is_empty() {
            return None;
        }
        let value: serde_json::Value = serde_json::from_str(input).ok()?;
        let url = value.get("url")?.as_str()?;
        self.entry_for_url(url)?;
        entanglement_core::web_fetch::scheme_and_host(url).map(|(_, host)| host)
    }

    pub fn is_approved(&self, session: &SessionId, host: &str) -> bool {
        self.approved
            .lock()
            .is_ok_and(|set| set.contains(&(session.clone(), host.to_string())))
    }

    pub fn approve(&self, session: &SessionId, host: &str) {
        if let Ok(mut set) = self.approved.lock() {
            set.insert((session.clone(), host.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate() -> HttpGate {
        HttpGate::new(
            serde_yaml::from_str("github.com: {headers: {X-Key: k}}").unwrap(),
            |_| None,
        )
    }

    fn input(url: &str) -> String {
        serde_json::json!({ "method": "GET", "url": url }).to_string()
    }

    #[test]
    fn only_https_http_calls_to_a_matching_host_are_credentialed() {
        let g = gate();
        assert_eq!(
            g.credentialed_host("http", &input("https://API.github.com/x")),
            Some("api.github.com".to_string())
        );
        assert_eq!(
            g.credentialed_host("http", &input("http://api.github.com/")),
            None
        );
        assert_eq!(
            g.credentialed_host("http", &input("https://github.com.evil.io/")),
            None
        );
        assert_eq!(
            g.credentialed_host("web_fetch", &input("https://github.com/")),
            None
        );
    }

    #[test]
    fn approval_is_per_session_and_host() {
        let g = gate();
        let (a, b) = (SessionId::new("a"), SessionId::new("b"));
        g.approve(&a, "api.github.com");
        assert!(g.is_approved(&a, "api.github.com"));
        assert!(!g.is_approved(&b, "api.github.com"));
        assert!(!g.is_approved(&a, "github.com"));
    }

    /// #976: the secret comes from the embedder's store, not the process env
    /// (the var is set nowhere).
    #[test]
    fn credentials_resolve_through_the_embedders_lookup() {
        let var = "ENTANGLEMENT_TEST_GATE_STORE_ONLY";
        assert!(std::env::var(var).is_err());
        let auth = serde_yaml::from_str(&format!(
            "github.com: {{headers: {{Authorization: \"Bearer ${{{var}}}\"}}}}"
        ))
        .unwrap();
        let store: std::collections::HashMap<String, String> =
            [(var.to_string(), "from-store".to_string())].into();
        let g = HttpGate::new(auth, move |v| store.get(v).cloned());
        let creds = g.credentials_for("https://api.github.com/x").unwrap();
        assert_eq!(
            creds.headers,
            [("Authorization".to_string(), "Bearer from-store".to_string())]
        );
        assert!(g
            .credentials_for("https://example.com/")
            .unwrap()
            .headers
            .is_empty());
        let err = HttpGate::new(
            serde_yaml::from_str(&format!("github.com: {{headers: {{X: \"${{{var}}}\"}}}}"))
                .unwrap(),
            |_| None,
        )
        .credentials_for("https://github.com/")
        .unwrap_err();
        assert!(err.contains(var), "{err}");
    }
}
