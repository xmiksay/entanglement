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
