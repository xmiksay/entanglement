//! Read-only snapshot of a per-endpoint's live throttle state, for heads that
//! want to surface rate-limiting to the user (the TUI shows it only while an
//! endpoint is actually backing off). A child module of `client` so it can read
//! the otherwise-private pool/endpoint state without widening its visibility.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::time::Duration;

use super::limiter::{Limiter, RateLimits};
use super::HttpClient;

/// One limiter key's limits next to its live use of each (#1030) — the
/// endpoint's own, or one model's on that endpoint. Used vs limit is
/// `requests_in_window` vs `limits.rpm`, `tokens_in_window` vs
/// `limits.tpm`, `in_flight` vs `limits.concurrency`; an unset (`None`)
/// axis is unlimited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LimitUsage {
    /// The limits the key admits under right now: the last ones a request
    /// brought, an endpoint's unset axes filled from the client's defaults.
    pub limits: RateLimits,
    /// Requests admitted in the last 60 s. Only a request under an `rpm` or
    /// a `tpm` is recorded: on a key that never had either this reads `0`.
    /// A key whose `rpm`/`tpm` were removed keeps its window — a caller
    /// still carrying them shares it — so for up to 60 s after the removal
    /// this (and `tokens_in_window`) can show entries against a `None`
    /// limit.
    pub requests_in_window: usize,
    /// Estimated input tokens (body bytes / 4) admitted in the last 60 s.
    /// A request's tokens are estimated only when its endpoint (client
    /// defaults included) or its model has a `tpm`; otherwise it counts as
    /// `0` here though it still counts in `requests_in_window`.
    pub tokens_in_window: u64,
    /// Requests holding one of the key's in-flight slots (streams included).
    pub in_flight: usize,
}

/// A snapshot of one endpoint's throttle posture at a moment in time. Purely
/// informational — nothing here feeds back into the request path.
#[derive(Debug, Clone)]
pub struct ThrottleStatus {
    /// The endpoint's base URL (the pool key with any API-key hash stripped),
    /// used as a compact human label — not unique: two keys on one URL share
    /// it.
    pub endpoint: String,
    /// This limiter's stable identity, unique per entry: the normalized base
    /// URL plus the first 16 hex chars of the API key's SHA-256
    /// (`{url}#{digest}`; the bare URL when keyless). An opaque identifier —
    /// key per-endpoint bookkeeping by this, not by `endpoint` — never the
    /// key itself: not reversible for a real (high-entropy) key, but a
    /// guessable placeholder key (`ollama`, `none`) is recoverable by
    /// hashing guesses, so it is no secret either.
    pub key: String,
    /// Requests currently in flight against the **binding** cap (see `model`)
    /// — either this endpoint's own, or a tighter per-model cap (#521).
    pub in_flight: usize,
    /// The configured cap for whichever is binding (endpoint or model).
    pub cap: usize,
    /// Remaining time on an active `Retry-After` / 429 cool-down window, or
    /// `None` when the endpoint is not parked.
    pub backoff_remaining: Option<Duration>,
    /// The model id whose own cap is the binding (most-constrained) one, when
    /// a model's occupancy ratio is tighter than the endpoint's own. `None`
    /// when the endpoint cap is binding — always, for a model with no cap.
    pub model: Option<String>,
    /// How long until the endpoint's `rpm`/`tpm` window admits another
    /// request — `None` while it has room.
    pub next_request_in: Option<Duration>,
    /// Count of callers currently queued behind this endpoint's own
    /// concurrency permit — waiting to be admitted, not yet holding a slot
    /// (#517, #552). `0` when nobody is queued; never
    /// `None` — the counter always exists, sharing or no.
    pub waiters: usize,
    /// Count of live cross-process leases (#523) against this endpoint+key
    /// across every `skutter` sharing it, read straight from the shared
    /// state file (`SharedGate::peek`, #552) — so a peer's held lease (or one
    /// this process leaked and hasn't yet reconciled) is visible even when
    /// this process's own `in_flight` reads low. `None` when cross-process
    /// sharing is disabled or its state file isn't readable.
    pub shared_leases: Option<usize>,
    /// The endpoint's own limits and use of each axis, binding or not (#1030).
    /// Filled by [`HttpClient::throttle_statuses`] only;
    /// [`HttpClient::throttle_status`] leaves it `Default`.
    pub usage: LimitUsage,
    /// Each model whose last request on this endpoint carried its own
    /// `limits:`, by id — empty when none did. A request without model
    /// limits (a catalog swap removed them) hides the model's entry, and
    /// one with limits shows it again; the gate itself stays, so callers
    /// still on the old limits keep sharing its cap. A model never requested
    /// again keeps its last entry (#1119). Filled by
    /// [`HttpClient::throttle_statuses`] only, like `usage`.
    pub model_usage: BTreeMap<String, LimitUsage>,
}

impl ThrottleStatus {
    /// Whether this endpoint is currently throttled: parked in a cool-down
    /// window (in-process or, since #552, a peer's cross-process one), its
    /// request window full, already at its in-flight cap, or a sibling
    /// process is holding enough shared leases to saturate the same cap.
    /// Public so a caller outside this crate (the runtime's wire-facing
    /// throttle responder, #517) can classify a [`throttle_statuses`][HttpClient::throttle_statuses]
    /// snapshot the same way [`throttle_status`][HttpClient::throttle_status] does internally.
    pub fn is_throttled(&self) -> bool {
        self.backoff_remaining.is_some()
            || self.next_request_in.is_some()
            || self.in_flight >= self.cap
            || self.shared_leases.is_some_and(|leases| leases >= self.cap)
    }
}

impl Limiter {
    /// Snapshot this endpoint's throttle posture. `key` is the pool key; the
    /// human label strips its hash suffix. When a model's gate is currently
    /// *more* saturated (by occupancy ratio) than the endpoint's, its
    /// in-flight/cap and id are reported instead — the binding constraint is
    /// whichever is closest to blocking the next request. `with_usage` also
    /// fills `usage`/`model_usage`, which walks every window.
    fn status(&self, key: &str, with_usage: bool) -> ThrottleStatus {
        let gate = self.current_endpoint_gate();
        let waiters = self.waiters.load(AtomicOrdering::Relaxed);
        // A peer's 429 parked only in the shared file (#552) is otherwise
        // invisible until *this* process's own request happens to touch it —
        // fold it in so the longer of the two always wins.
        let shared_snapshot = self.shared.peek();
        let backoff_remaining = match (
            self.retry_after_remaining(),
            shared_snapshot.and_then(|s| s.cool_down_remaining),
        ) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let shared_leases = shared_snapshot.map(|s| s.leases);
        let next_request_in = gate.window_full_for();
        let models = self.configured_model_gates();

        // An unset cap never binds: `usize::MAX` reads as never full.
        let ep_cap = gate.cap().unwrap_or(usize::MAX);
        let ep_in_flight = gate.in_flight();
        let ep_ratio = occupancy_ratio(ep_in_flight, ep_cap);
        let tightest_model = models
            .iter()
            .filter_map(|(model, gate)| gate.cap().map(|cap| (model, gate.in_flight(), cap)))
            .max_by(|a, b| {
                occupancy_ratio(a.1, a.2)
                    .partial_cmp(&occupancy_ratio(b.1, b.2))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        let (in_flight, cap, model) = match tightest_model {
            Some((model, in_flight, cap)) if occupancy_ratio(in_flight, cap) > ep_ratio => {
                (in_flight, cap, Some(model.clone()))
            }
            _ => (ep_in_flight, ep_cap, None),
        };
        let (usage, model_usage) = if with_usage {
            let model_usage = models
                .iter()
                .map(|(model, gate)| (model.clone(), gate.usage()))
                .collect();
            (gate.usage(), model_usage)
        } else {
            Default::default()
        };

        ThrottleStatus {
            endpoint: host_label(key),
            key: status_key(key),
            in_flight,
            cap,
            backoff_remaining,
            model,
            next_request_in,
            waiters,
            shared_leases,
            usage,
            model_usage,
        }
    }
}

impl HttpClient {
    /// The most-throttled endpoint currently backing off — one with an active
    /// cool-down window, a full request window, or a saturated in-flight cap —
    /// or `None` when every endpoint is at rest. Read-only over the live pool
    /// state; the TUI polls this each frame and renders an indicator only when
    /// it is `Some`.
    ///
    /// When several endpoints are throttled, the one with the longest remaining
    /// cool-down wins (else any full/saturated one), since that is the most
    /// user-relevant.
    /// It leaves [`ThrottleStatus::usage`] and [`ThrottleStatus::model_usage`]
    /// `Default`, so a per-frame poll never walks the request windows.
    pub fn throttle_status(&self) -> Option<ThrottleStatus> {
        let map = self.pool.endpoints.lock().expect("endpoint pool poisoned");
        map.iter()
            .map(|(key, state)| state.status(key, false))
            .filter(ThrottleStatus::is_throttled)
            .max_by_key(|s| s.backoff_remaining.unwrap_or_default())
    }

    /// A snapshot of **every** endpoint this pool has ever resolved, throttled
    /// or not (#517), each with its own and its capped models' limits and use
    /// ([`ThrottleStatus::usage`], [`ThrottleStatus::model_usage`], #1030).
    /// One entry per endpoint **and API key**: two keys on one base URL are
    /// two entries with the same `endpoint` label and distinct
    /// [`ThrottleStatus::key`]s. Unlike [`throttle_status`][Self::throttle_status] — which
    /// narrows to the single most-throttled endpoint for a compact one-line
    /// indicator — this is for a caller (the runtime's wire-facing throttle
    /// responder) that needs to track each endpoint's *own* posture over time,
    /// so one busy endpoint never masks a transition on another.
    pub fn throttle_statuses(&self) -> Vec<ThrottleStatus> {
        let map = self.pool.endpoints.lock().expect("endpoint pool poisoned");
        map.iter()
            .map(|(key, state)| state.status(key, true))
            .collect()
    }
}

/// Fraction of `cap` currently occupied, for comparing an endpoint's own
/// saturation against a model's on a common scale. `cap == 0` (never built —
/// [`RateLimits::cap`] floors at 1) reads as fully saturated rather than
/// dividing by zero.
fn occupancy_ratio(in_flight: usize, cap: usize) -> f64 {
    if cap == 0 {
        return 1.0;
    }
    in_flight as f64 / cap as f64
}

/// The pool key as [`ThrottleStatus::key`] shows it: the hash suffix cut to
/// 16 hex chars. The pool keeps the full key internally; 64 bits stay
/// unique across the handful of keys one process uses.
fn status_key(key: &str) -> String {
    match key.rsplit_once('#') {
        Some((endpoint, hash)) => format!("{endpoint}#{}", hash.get(..16).unwrap_or(hash)),
        None => key.to_string(),
    }
}

/// Strip the API-key hash suffix (`"{endpoint}#{hash}"`, see `pool_key`) from a
/// pool key, leaving the base URL as a human label.
fn host_label(key: &str) -> String {
    match key.rsplit_once('#') {
        Some((endpoint, _hash)) => endpoint.to_string(),
        None => key.to_string(),
    }
}

#[cfg(test)]
#[path = "usage_tests.rs"]
mod usage_tests;

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::client::{test_http_client, RateLimits, RequestLimits, SharedStateLocation};
    use crate::RetryConfig;

    fn cap(concurrency: usize) -> RateLimits {
        RateLimits {
            concurrency: Some(concurrency),
            ..RateLimits::default()
        }
    }

    fn far_deadline() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[test]
    fn host_label_strips_key_hash() {
        assert_eq!(
            host_label("https://api.z.ai/v4#deadbeef"),
            "https://api.z.ai/v4"
        );
        // Keyless endpoints have no suffix and pass through unchanged.
        assert_eq!(host_label("https://api.z.ai/v4"), "https://api.z.ai/v4");
    }

    #[test]
    fn status_key_truncates_the_hash_and_keeps_the_url() {
        let full = format!("https://api.z.ai/v4#{}", "ab".repeat(32));
        assert_eq!(
            status_key(&full),
            format!("https://api.z.ai/v4#{}", "ab".repeat(8))
        );
        assert_eq!(status_key("https://api.z.ai/v4"), "https://api.z.ai/v4");
    }

    #[test]
    fn statuses_show_a_truncated_key_per_api_key() {
        let http = test_http_client();
        for key in ["k1", "k2"] {
            let pool_key = crate::client::endpoint::pool_key("https://api.two/v1", Some(key));
            let _ = http.endpoint(&pool_key, RateLimits::default());
        }
        let statuses = http.throttle_statuses();
        assert_eq!(statuses.len(), 2);
        assert_ne!(statuses[0].key, statuses[1].key);
        for status in &statuses {
            let (url, digest) = status.key.rsplit_once('#').expect("keyed");
            assert_eq!(url, "https://api.two/v1");
            assert_eq!(digest.len(), 16);
        }
    }

    #[test]
    fn at_rest_no_endpoint_is_throttled() {
        let http = test_http_client();
        // Resolving an endpoint alone (no 429, no in-flight requests) is at rest.
        let _ = http.endpoint("https://api.rest/v1", RateLimits::default());
        assert!(http.throttle_status().is_none());
    }

    #[test]
    fn retry_after_window_surfaces_as_backoff() {
        let http = test_http_client();
        let ep = http.endpoint("https://api.parked/v1", RateLimits::default());
        ep.set_retry_after(Duration::from_secs(30));
        let status = http
            .throttle_status()
            .expect("parked endpoint is throttled");
        assert_eq!(status.endpoint, "https://api.parked/v1");
        let remaining = status.backoff_remaining.expect("cool-down window present");
        assert!(
            remaining > Duration::from_secs(25) && remaining <= Duration::from_secs(30),
            "got {remaining:?}"
        );
    }

    #[tokio::test]
    async fn a_full_request_window_surfaces_next_request_in() {
        let http = test_http_client();
        let one_rpm = RateLimits {
            rpm: Some(1),
            ..RateLimits::default()
        };
        let ep = http.endpoint("https://api.windowed/v1", one_rpm);
        let req = RequestLimits {
            endpoint: one_rpm,
            model: RateLimits::default(),
        };
        let _sent = ep.admit("m", req, 0, far_deadline()).await.unwrap();
        let status = http.throttle_status().expect("a full window is throttled");
        let next = status.next_request_in.expect("window countdown present");
        assert!(next > Duration::from_secs(55), "got {next:?}");
        assert!(status.backoff_remaining.is_none());
    }

    #[test]
    fn a_window_with_room_has_no_next_request_in() {
        let http = test_http_client();
        let _ = http.endpoint("https://api.rest2/v1", RateLimits::default());
        let status = http.throttle_statuses();
        assert_eq!(status.len(), 1);
        assert!(status[0].next_request_in.is_none());
    }

    #[tokio::test]
    async fn saturated_in_flight_cap_surfaces_as_throttled() {
        let http = test_http_client();
        let ep = http.endpoint("https://api.busy/v1", cap(1));
        let req = RequestLimits {
            endpoint: cap(1),
            model: RateLimits::default(),
        };
        // Hold the only permit → in_flight == cap, so the endpoint is throttled
        // even without a 429.
        let _held = ep.admit("m", req, 0, far_deadline()).await.unwrap();
        let status = http
            .throttle_status()
            .expect("saturated endpoint is throttled");
        assert_eq!(status.in_flight, 1);
        assert_eq!(status.cap, 1);
    }

    #[test]
    fn longest_cool_down_wins_across_endpoints() {
        let http = test_http_client();
        http.endpoint("https://api.a/v1", RateLimits::default())
            .set_retry_after(Duration::from_secs(5));
        http.endpoint("https://api.b/v1", RateLimits::default())
            .set_retry_after(Duration::from_secs(120));
        let status = http.throttle_status().expect("some endpoint is throttled");
        assert_eq!(status.endpoint, "https://api.b/v1");
    }

    #[tokio::test]
    async fn saturated_model_gate_surfaces_as_the_binding_cap() {
        // The endpoint is nowhere near its (default 3) cap, but a model gate
        // at 1/1 is more constrained — it must be the one reported.
        let http = test_http_client();
        let ep = http.endpoint("https://api.zai/v1", RateLimits::default());
        let req = RequestLimits {
            endpoint: RateLimits::default(),
            model: cap(1),
        };
        let _held = ep
            .admit("glm-4.7-flash", req, 0, far_deadline())
            .await
            .unwrap();
        let status = http
            .throttle_status()
            .expect("a saturated model gate is throttled");
        assert_eq!(status.in_flight, 1);
        assert_eq!(status.cap, 1);
        assert_eq!(status.model.as_deref(), Some("glm-4.7-flash"));
    }

    #[test]
    fn an_idle_model_gate_never_shadows_a_throttled_endpoint() {
        // A registered-but-empty model gate (0/5) must not hide the
        // endpoint's own genuine cool-down — the endpoint stays binding.
        let http = test_http_client();
        let ep = http.endpoint("https://api.zai/v1", RateLimits::default());
        let _glm52 = ep.model_gate("glm-5.2", cap(5));
        ep.set_retry_after(Duration::from_secs(10));
        let status = http.throttle_status().expect("endpoint is parked");
        assert_eq!(status.model, None);
        assert!(status.backoff_remaining.is_some());
    }

    #[test]
    fn throttle_statuses_reports_every_endpoint_independent_of_others() {
        let http = test_http_client();
        http.endpoint("https://api.busy.example/v1", RateLimits::default())
            .set_retry_after(Duration::from_secs(10));
        http.endpoint("https://api.calm.example/v1", RateLimits::default());
        let statuses = http.throttle_statuses();
        assert_eq!(statuses.len(), 2);
        let busy = statuses
            .iter()
            .find(|s| s.endpoint == "https://api.busy.example/v1")
            .expect("busy endpoint present");
        let calm = statuses
            .iter()
            .find(|s| s.endpoint == "https://api.calm.example/v1")
            .expect("calm endpoint present");
        assert!(busy.is_throttled());
        assert!(!calm.is_throttled());
    }

    #[test]
    fn waiters_counter_reflects_queued_callers() {
        let http = test_http_client();
        let ep = http.endpoint("https://api.queued/v1", RateLimits::default());
        ep.waiters.fetch_add(2, AtomicOrdering::Relaxed);
        let statuses = http.throttle_statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].waiters, 2);
    }

    fn shared_client(dir: &tempfile::TempDir) -> HttpClient {
        HttpClient::with_shared_state(
            SharedStateLocation::Dir(dir.path().to_path_buf()),
            RetryConfig::default(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_peers_shared_cool_down_surfaces_even_without_a_local_one() {
        // #552: instance A's 429 only ever touched the shared file — this
        // process's own cool-down was never set. `throttle_status` must still
        // report it instead of reading "at rest".
        let dir = tempfile::tempdir().expect("tempdir");
        let http = shared_client(&dir);
        let ep = http.endpoint("https://api.peer-parked/v1", RateLimits::default());

        ep.shared.mark_retry_after(Duration::from_secs(20)).await;

        let status = http
            .throttle_status()
            .expect("a peer's shared cool-down is still throttled");
        let remaining = status
            .backoff_remaining
            .expect("cool-down surfaced from the shared file alone");
        assert!(
            remaining > Duration::from_secs(15) && remaining <= Duration::from_secs(20),
            "got {remaining:?}"
        );
    }

    #[tokio::test]
    async fn shared_leases_are_surfaced_and_saturate_is_throttled() {
        // A lease held only in the shared file (a peer process) must still
        // show up: the in-process semaphore alone under-reports (#552).
        let dir = tempfile::tempdir().expect("tempdir");
        let http = shared_client(&dir);
        let ep = http.endpoint("https://api.leased/v1", cap(1));

        let deadline = Instant::now() + Duration::from_secs(5);
        let _peer_lease = ep
            .shared
            .acquire(100, 1, deadline)
            .await
            .expect("deadline generous enough not to be hit")
            .expect("shared state dir is writable in this test");

        let status = http
            .throttle_status()
            .expect("a saturated shared lease is throttled");
        assert_eq!(status.in_flight, 0, "the local semaphore holds nothing");
        assert_eq!(status.shared_leases, Some(1));
        assert!(status.is_throttled());
    }

    #[test]
    fn shared_leases_is_none_when_the_state_file_does_not_exist_yet() {
        let dir = tempfile::tempdir().expect("tempdir");
        let http = shared_client(&dir);
        let ep = http.endpoint("https://api.unwritten/v1", RateLimits::default());
        ep.set_retry_after(Duration::from_secs(5));

        let status = http.throttle_status().expect("local cool-down present");
        assert_eq!(status.shared_leases, None);
    }
}
