//! `ThrottleStatus::usage` / `model_usage` (#1030): every axis of an
//! endpoint's and its capped models' limits next to its live use.

use std::time::{Duration, Instant};

use crate::client::{test_http_client, RateLimits, RequestLimits};

fn far_deadline() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

const ENDPOINT: RateLimits = RateLimits {
    rpm: Some(10),
    tpm: Some(1_000),
    concurrency: Some(2),
};

fn only_endpoint(limits: RateLimits) -> RequestLimits {
    RequestLimits {
        endpoint: limits,
        model: RateLimits::default(),
    }
}

#[tokio::test]
async fn usage_reports_rpm_tpm_and_concurrency_against_their_limits() {
    let http = test_http_client();
    let ep = http.endpoint("https://api.usage/v1", ENDPOINT);
    let held = ep
        .admit("m", only_endpoint(ENDPOINT), 100, far_deadline())
        .await
        .unwrap();
    drop(
        ep.admit("m", only_endpoint(ENDPOINT), 250, far_deadline())
            .await
            .unwrap(),
    );

    let status = &http.throttle_statuses()[0];
    assert_eq!(status.usage.limits, ENDPOINT);
    assert_eq!(status.usage.requests_in_window, 2);
    assert_eq!(status.usage.tokens_in_window, 350);
    assert_eq!(status.usage.in_flight, 1);
    assert!(status.model_usage.is_empty(), "no model carried limits");
    drop(held);
    assert_eq!(http.throttle_statuses()[0].usage.in_flight, 0);
}

#[test]
fn unset_endpoint_axes_report_the_client_defaults() {
    let http = test_http_client();
    let _ = http.endpoint("https://api.defaults/v1", RateLimits::default());
    let usage = http.throttle_statuses()[0].usage;
    assert_eq!(usage.limits, RateLimits::DEFAULT);
    assert_eq!(
        (
            usage.requests_in_window,
            usage.tokens_in_window,
            usage.in_flight
        ),
        (0, 0, 0)
    );
}

#[tokio::test]
async fn each_capped_model_reports_its_own_usage() {
    let http = test_http_client();
    let ep = http.endpoint("https://api.models/v1", ENDPOINT);
    let model = RateLimits {
        rpm: Some(5),
        tpm: None,
        concurrency: Some(1),
    };
    let capped = RequestLimits {
        endpoint: ENDPOINT,
        model,
    };
    let _held = ep.admit("small", capped, 40, far_deadline()).await.unwrap();
    drop(
        ep.admit("big", only_endpoint(ENDPOINT), 60, far_deadline())
            .await
            .unwrap(),
    );

    let status = &http.throttle_statuses()[0];
    assert_eq!(status.usage.requests_in_window, 2);
    assert_eq!(status.usage.tokens_in_window, 100);
    assert_eq!(
        status.model_usage.keys().collect::<Vec<_>>(),
        ["small"],
        "a model with no limits of its own has no gate"
    );
    let small = status.model_usage["small"];
    assert_eq!(small.limits, model);
    assert_eq!(small.requests_in_window, 1);
    assert_eq!(small.tokens_in_window, 40);
    assert_eq!(small.in_flight, 1);
}

#[tokio::test]
async fn new_limits_apply_in_place_and_keep_the_window() {
    // A catalog swap reaches the limiter as the next request's limits: the
    // key reports them at once and keeps counting the requests sent before.
    let http = test_http_client();
    let ep = http.endpoint("https://api.swap/v1", ENDPOINT);
    drop(
        ep.admit("m", only_endpoint(ENDPOINT), 10, far_deadline())
            .await
            .unwrap(),
    );
    let swapped = RateLimits {
        rpm: Some(20),
        tpm: None,
        concurrency: Some(4),
    };
    let _held = ep
        .admit("m", only_endpoint(swapped), 10, far_deadline())
        .await
        .unwrap();

    let usage = http.throttle_statuses()[0].usage;
    assert_eq!(usage.limits, swapped);
    assert_eq!(usage.requests_in_window, 2);
    assert_eq!(usage.in_flight, 1);
}

#[tokio::test]
async fn a_key_with_no_rpm_or_tpm_counts_only_in_flight() {
    let http = test_http_client().with_default_limits(RateLimits {
        concurrency: Some(3),
        ..RateLimits::default()
    });
    let ep = http.endpoint("https://api.unwindowed/v1", RateLimits::default());
    let req = only_endpoint(RateLimits::default());
    let _held = ep.admit("m", req, 0, far_deadline()).await.unwrap();

    let usage = http.throttle_statuses()[0].usage;
    assert_eq!(usage.limits.rpm, None);
    assert_eq!(usage.requests_in_window, 0, "no window is kept");
    assert_eq!(usage.in_flight, 1);
}

fn capped_model(concurrency: usize) -> RequestLimits {
    RequestLimits {
        endpoint: ENDPOINT,
        model: RateLimits {
            concurrency: Some(concurrency),
            ..RateLimits::default()
        },
    }
}

#[tokio::test]
async fn a_model_request_without_limits_hides_the_models_gate_until_limits_return() {
    let http = test_http_client();
    let ep = http.endpoint("https://api.dropped/v1", ENDPOINT);
    let held = ep
        .admit("m", capped_model(1), 0, far_deadline())
        .await
        .unwrap();
    assert_eq!(http.throttle_statuses()[0].model_usage.len(), 1);

    // A swap removed m's limits: its next request brings none.
    drop(
        ep.admit("m", only_endpoint(ENDPOINT), 0, far_deadline())
            .await
            .unwrap(),
    );
    let status = &http.throttle_statuses()[0];
    assert!(status.model_usage.is_empty(), "no stale limits reported");
    assert_eq!(status.model, None, "a hidden gate never binds");

    // A caller still on the limits shows the gate again, permit and all.
    drop(held);
    let _again = ep
        .admit("m", capped_model(1), 0, far_deadline())
        .await
        .unwrap();
    let status = &http.throttle_statuses()[0];
    assert_eq!(status.model_usage["m"].in_flight, 1);
    assert_eq!(status.model.as_deref(), Some("m"));
}

#[tokio::test]
async fn mixed_limit_callers_never_exceed_a_models_cap() {
    use futures::FutureExt;
    // X1 holds the cap-1 model's only permit; Y (catalog without the
    // model's limits) admits past it; X2 (still on the limits) must wait.
    let http = test_http_client();
    let ep = http.endpoint("https://api.mixed/v1", ENDPOINT);
    let x1 = ep
        .admit("m", capped_model(1), 0, far_deadline())
        .await
        .unwrap();
    let y = ep
        .admit("m", only_endpoint(ENDPOINT), 0, far_deadline())
        .await
        .unwrap();
    let mut x2 = Box::pin(ep.admit("m", capped_model(1), 0, far_deadline()));
    assert!(
        (&mut x2).now_or_never().is_none(),
        "the cap holds across mixed callers"
    );
    drop(y);
    assert!(
        (&mut x2).now_or_never().is_none(),
        "Y never held m's permit"
    );
    drop(x1);
    assert!((&mut x2).now_or_never().is_some(), "X1's release admits X2");
}

#[tokio::test]
async fn throttle_status_skips_usage_while_statuses_fill_it() {
    let http = test_http_client();
    let ep = http.endpoint("https://api.parked-usage/v1", ENDPOINT);
    drop(
        ep.admit("m", only_endpoint(ENDPOINT), 10, far_deadline())
            .await
            .unwrap(),
    );
    ep.set_retry_after(Duration::from_secs(30));

    let quick = http.throttle_status().expect("parked");
    assert_eq!(
        quick.usage,
        Default::default(),
        "the per-frame poll skips it"
    );
    assert!(quick.model_usage.is_empty());
    let full = &http.throttle_statuses()[0];
    assert_eq!(full.usage.requests_in_window, 1);
    assert_eq!(full.key, "https://api.parked-usage/v1");
}

#[tokio::test]
async fn losing_both_rpm_and_tpm_keeps_the_window() {
    let http = test_http_client().with_default_limits(RateLimits::default());
    let ep = http.endpoint("https://api.unwindow/v1", ENDPOINT);
    drop(
        ep.admit("m", only_endpoint(ENDPOINT), 10, far_deadline())
            .await
            .unwrap(),
    );
    assert_eq!(http.throttle_statuses()[0].usage.requests_in_window, 1);

    let concurrency_only = RateLimits {
        concurrency: Some(2),
        ..RateLimits::default()
    };
    drop(
        ep.admit("m", only_endpoint(concurrency_only), 0, far_deadline())
            .await
            .unwrap(),
    );
    // A caller still on the old rpm/tpm shares this window, so it stays:
    // the earlier entry shows against a `None` limit until it ages out.
    let usage = http.throttle_statuses()[0].usage;
    assert_eq!((usage.limits.rpm, usage.limits.tpm), (None, None));
    assert_eq!((usage.requests_in_window, usage.tokens_in_window), (1, 10));
}

#[test]
fn the_cap_floors_concurrency_at_one() {
    let cap = |c| RateLimits {
        concurrency: c,
        ..RateLimits::default()
    };
    assert_eq!(cap(None).cap(), None);
    assert_eq!(cap(Some(0)).cap(), Some(1));
    assert_eq!(cap(Some(4)).cap(), Some(4));
}
