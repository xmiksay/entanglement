//! The `pipe` head relays `skutter`'s coding protocol (#939): a wire-allowed
//! query sent just before stdin closes still gets its reply, because the
//! end-of-input drain flushes the coding stream as well as the engine's; a
//! trusted-only MCP mutation is refused.

use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use serde_json::Value;

use crate::skutter_cmd::isolated_skutter;

#[test]
fn replies_to_the_last_frames_survive_the_end_of_input() {
    let (mut cmd, sandbox) = isolated_skutter();
    let mut child = cmd
        .current_dir(sandbox.path())
        .arg("pipe")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn skutter pipe");
    let mut stdin = child.stdin.take().expect("piped stdin");
    for frame in [
        r#"{"kind":"mcp_remove","name":"kb"}"#,
        r#"{"kind":"mcp_list","correlation_id":"c1"}"#,
        r#"{"kind":"replay_from","session":"nope","correlation_id":"c2","after_seq":0}"#,
    ] {
        writeln!(stdin, "{frame}").unwrap();
    }
    drop(stdin);
    let pid = child.id();
    // A watchdog, so a relay that never ends fails the test instead of hanging
    // it; disarmed once the child is reaped, so it never signals a reused pid.
    let (reaped, watch) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        if let Err(RecvTimeoutError::Timeout) = watch.recv_timeout(Duration::from_secs(60)) {
            let _ = std::process::Command::new("kill")
                .arg(pid.to_string())
                .status();
        }
    });

    let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let events: Vec<Value> = stdout
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect();
    let output = child.wait_with_output().expect("pipe exits");
    drop(reaped);
    watchdog.join().expect("watchdog");
    let stderr = String::from_utf8_lossy(&output.stderr);

    let reply = |kind: &str, id: &str| {
        events
            .iter()
            .any(|ev| ev["kind"] == kind && ev["correlation_id"] == id)
    };
    assert!(reply("mcp_list", "c1"), "{events:?}");
    assert!(reply("history", "c2"), "{events:?}");
    assert!(
        !events.iter().any(|ev| ev["kind"] == "mcp_changed"),
        "{events:?}"
    );
    assert!(stderr.contains("`mcp_remove` is trusted-only"), "{stderr}");
}
