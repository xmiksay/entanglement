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
//!
//! An embedder may also tighten the `http` tool (#1000): a per-hop check
//! that can only refuse, and the response body cap.

use std::collections::HashSet;
use std::sync::Mutex;

use entanglement_core::SessionId;

use crate::http_auth::{HttpAuth, HttpAuthEntry, ProjectHttpRules, ResolvedAuth};
use crate::tool_names::HTTP_TOOL;

/// Resolves a `${VAR}` an `http_auth` credential names to its value.
type SecretLookup = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The `http` tool's response body cap unless [`HttpGate::with_max_bytes`]
/// sets another — equal to the script engine's default string cap; a body
/// plus its cut note fits because a run with an `http` tool raises the
/// engine's string cap to [`HttpGate::longest_result`].
pub const DEFAULT_HTTP_MAX_BYTES: usize = crate::script::MAX_STRING_SIZE;

/// One request target the `http` tool is about to send, as an embedder's
/// [`HttpGate::with_hop_check`] sees it.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct HttpHop<'a> {
    /// The method this hop goes out with (a 303 turns it into `GET`).
    pub method: &'a str,
    /// The hop's URL in its normalized (`web_fetch::normalize_url`) form.
    pub url: &'a str,
    /// 0 for the script's own request, `n` for the n-th redirect.
    pub index: usize,
    /// The calling session, when the call runs under an executor.
    pub session: Option<&'a SessionId>,
}

impl<'a> HttpHop<'a> {
    /// A hop as the `http` tool builds one — public so an embedder can
    /// unit-test its [`HttpGate::with_hop_check`] closure.
    pub fn new(
        method: &'a str,
        url: &'a str,
        index: usize,
        session: Option<&'a SessionId>,
    ) -> Self {
        Self {
            method,
            url,
            index,
            session,
        }
    }
}

/// An embedder's per-hop policy over the `http` tool: `Err(reason)` refuses
/// the hop. Private: the setter takes the closure itself, so there is no
/// second, non-closure way in to keep in sync.
type HopCheck = Box<dyn Fn(&HttpHop<'_>) -> Result<(), String> + Send + Sync>;

pub struct HttpGate {
    auth: HttpAuth,
    secrets: SecretLookup,
    hop_check: Option<HopCheck>,
    max_bytes: usize,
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
            hop_check: None,
            max_bytes: DEFAULT_HTTP_MAX_BYTES,
            approved: Mutex::default(),
            untrusted_rules: ProjectHttpRules::new(),
        }
    }

    /// Add an embedder policy every hop of an `http` call must pass — the
    /// script's own request (index 0) and each redirect — run after the
    /// built-in SSRF guard and the session's grading pass the hop, so it can
    /// only refuse. An `Err(reason)` fails the call with an error naming the
    /// embedder's policy and `reason`; it never turns into an approval card.
    /// Synchronous: it runs inline on the request path. To share one policy
    /// object across gates, move an `Arc` of it into the closure. A second
    /// call replaces the first check — compose policies inside one closure.
    ///
    /// Hop 0 is checked when the tool runs — after the dispatcher graded the
    /// call, so a user may approve a card for a request this check then
    /// refuses.
    pub fn with_hop_check(
        mut self,
        check: impl Fn(&HttpHop<'_>) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.hop_check = Some(Box::new(check));
        self
    }

    /// The response body cap (default [`DEFAULT_HTTP_MAX_BYTES`]; a longer
    /// textual body is cut with a note). Clamped to
    /// `1..=`[`entanglement_core::web_fetch::HARD_MAX_BYTES`] — 0 becomes 1,
    /// anything above the hard cap becomes the hard cap. A script engine
    /// run with this gate's `http` tool raises its string cap to fit
    /// [`Self::longest_result`], never below its own 256 KiB default.
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes.clamp(1, entanglement_core::web_fetch::HARD_MAX_BYTES);
        self
    }

    /// The effective response body cap.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// The longest string a script sees from the `http` tool over this
    /// gate: the body cap plus room for the cut note and for the dispatch
    /// path's wrapping of a failed call.
    pub fn longest_result(&self) -> usize {
        crate::http_tool::longest_result(self.max_bytes)
    }

    /// Run the embedder's hop check, if one is set.
    pub(crate) fn check_hop(&self, hop: &HttpHop<'_>) -> Result<(), String> {
        self.hop_check.as_ref().map_or(Ok(()), |check| check(hop))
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

    #[test]
    fn defaults_are_256_kib_and_no_hop_check() {
        let g = HttpGate::default();
        assert_eq!(g.max_bytes(), 256 * 1024);
        let hop = HttpHop::new("GET", "https://example.com/", 0, None);
        assert_eq!(g.check_hop(&hop), Ok(()));
    }

    /// `HttpHop::new` lets an embedder drive its closure directly.
    #[test]
    fn a_hop_check_closure_is_testable_through_http_hop_new() {
        let g = HttpGate::default().with_hop_check(|hop| {
            if hop.index == 0 && hop.url.starts_with("https://ok.example/") {
                Ok(())
            } else {
                Err(format!("{} {} #{}", hop.method, hop.url, hop.index))
            }
        });
        let session = SessionId::new("s1");
        let hop = HttpHop::new("POST", "https://ok.example/a", 0, Some(&session));
        assert_eq!(
            (hop.method, hop.url, hop.index, hop.session),
            ("POST", "https://ok.example/a", 0, Some(&session))
        );
        assert_eq!(g.check_hop(&hop), Ok(()));
        let redirect = HttpHop::new("GET", "https://evil.example/", 2, None);
        assert_eq!(
            g.check_hop(&redirect),
            Err("GET https://evil.example/ #2".to_string())
        );
    }

    #[test]
    fn max_bytes_clamps_into_one_to_the_hard_cap() {
        let hard = entanglement_core::web_fetch::HARD_MAX_BYTES;
        let cap = |n| HttpGate::default().with_max_bytes(n).max_bytes();
        assert_eq!(cap(0), 1);
        assert_eq!(cap(5 * 1024 * 1024), 5 * 1024 * 1024);
        assert_eq!(cap(hard), hard);
        assert_eq!(cap(hard + 1), hard);
        assert_eq!(cap(usize::MAX), hard);
    }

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
