//! #1019: a host copy of a script value is bounded in bytes, not only in
//! nodes — a string shared many times over is refused `too_large`, never
//! expanded outside the run's memory limit — and the copies held by calls
//! made but not yet awaited share one cap.

use super::{binding, Harness};
use crate::tool_binding::ScriptArg;

/// A 1 MiB string `s`, and `v`: `s` shared 2^7 times (128 MiB as text).
const SHARED: &str = r#"
    let s = "xxxxxxxx";
    for _ in 0..17 { s = s + s; }
    let v = s;
    for _ in 0..7 { v = [v, v]; }
"#;

fn put() -> Harness {
    Harness {
        tool_bindings: vec![(
            "put".into(),
            binding("bind::put", &[("data", ScriptArg::Map)]),
        )],
        ..Harness::default()
    }
}

#[tokio::test]
async fn a_widely_shared_string_is_refused_too_large_not_copied() {
    let script = format!(
        "{SHARED}
        let call = match bind::put(#{{data: v}}).await {{ Ok(_) => \"ran\", Err(e) => e.code }};
        let json = match json::to_string(v) {{ Ok(_) => \"copied\", Err(_) => \"refused\" }};
        [call, json]"
    );
    let ran = put().run(&script, |_, _| Ok(String::new())).await;
    assert_eq!(ran.result.unwrap(), r#"["too_large","refused"]"#);
    assert!(ran.calls.is_empty(), "nothing reached the host");
    // The return value is walked under the same cap.
    let ran = put()
        .run(&format!("{SHARED} v"), |_, _| Ok(String::new()))
        .await;
    assert!(ran.result.unwrap_err().contains("too large"));
}

/// 100 un-awaited calls each holding a 1 MiB argument: the ones past the
/// queued cap resolve `too_large`; the ones that fit still run.
#[tokio::test]
async fn un_awaited_calls_share_one_queued_cap() {
    let script = r#"
        let s = "xxxxxxxx";
        for _ in 0..17 { s = s + s; }
        let calls = [];
        for _ in 0..100 { calls.push(bind::put(#{data: s})); }
        let last = match calls[99].await { Ok(_) => "ran", Err(e) => e.code };
        let first = match calls[0].await { Ok(_) => "ran", Err(e) => e.code };
        [first, last]"#;
    let ran = put().run(script, |_, _| Ok(String::new())).await;
    assert_eq!(ran.result.unwrap(), r#"["ran","too_large"]"#);
    assert_eq!(ran.calls.len(), 1);
}

/// The http builder keeps the script's body value and copies it at
/// `send()` only — a GET carrying one is refused there, `invalid`.
#[tokio::test]
async fn a_get_with_a_body_is_an_invalid_err() {
    let h = Harness {
        http: true,
        ..Harness::default()
    };
    let ran = h
        .run(
            r#"let rb = http::Client::new().get("https://a.io").body("x");
               match rb.send().await { Ok(_) => "sent", Err(e) => e.code }"#,
            |_, _| Ok(String::new()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#""invalid""#);
    assert!(ran.calls.is_empty());
}
