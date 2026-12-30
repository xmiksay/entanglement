//! The detached `script` path (#637, ADR-0185): `background: true` registers
//! an `x-` handle in the shared [`ScriptRegistry`], replies immediately, and
//! runs the engine exactly as the blocking path does — same sandbox, same
//! bindings, same permission grading — with two differences: `print` output
//! streams into the registry entry instead of buffering for the reply, and
//! session-state transitions are suppressed (`detached`), since there is no
//! live turn for them to describe.
//!
//! A session `Stop` does not reach a background script (the executor skips
//! the canceller registration — [`super::is_background`]); its kill is the
//! stop signal a `poll` `kill: true` trips, which drops the run with any
//! in-flight binding call — but a tracked file write, which finishes and
//! records on its own task (ADR-0212). Mid-run binding `Ask`s stay enabled: the
//! `ToolRequest` → `Approve`/`Reject` round-trip works detached, parking the
//! script (its clock paused, #1019) until the head answers.
//!
//! [`ScriptRegistry`]: crate::script_ops::ScriptRegistry

use std::sync::Arc;

use crate::seam;
use crate::tool_runner::Dispatcher;

use super::engine::{run_engine, Ended, RunSpec};
use super::output::result_line;
use super::Launch;

/// Register, reply with the handle, then run the script to completion with
/// output streaming into the registry. Runs on the executor-spawned task the
/// blocking path would have used — the task simply outlives its `ToolResult`.
/// `label` names the run in the pending-operations listing; `run` is
/// already `detached`.
pub(super) async fn run_background(
    mut dispatcher: Dispatcher,
    launch: Launch,
    request_id: String,
    label: String,
    run: RunSpec,
) {
    // Pin the session's seq counter for the whole run (#891, ADR-0244): the
    // script may park a card long after its session retired, and must not
    // fall back to seq 0 when thousands of other sessions retire meanwhile.
    // Taken while the launching turn is still parked on this call, so the
    // session is usually live; a lease taken after it retired (a hibernate
    // landing first) pins the retired cell just the same. Released when
    // `dispatcher` drops at the end.
    let lease = dispatcher.holly.seq_lease(&dispatcher.session);
    dispatcher.seq_leases.push(lease);
    let timeout = run.timeout;
    let secs = timeout.as_secs();
    let (id, op) = launch.scripts.register(
        label,
        Some(dispatcher.session.clone()),
        timeout,
        run.stop.clone(),
    );
    seam::reply(
        &dispatcher.holly,
        dispatcher.session.clone(),
        request_id.clone(),
        format!(
            "[background script {id} started]\n\
             Poll with `poll` (handle=\"{id}\") for incremental print output; \
             the final poll carries the script's `=> result` (or error) line. \
             Pass kill=true to stop it at once, its in-flight binding call \
             included (a file write already running still completes). \
             Stopped automatically after {secs}s of running time (time \
             parked on an approval does not count) if still running."
        ),
        false,
    )
    .await;

    let print_op = op.clone();
    let on_print = Arc::new(move |text: &str| print_op.append_output(text));
    let ended = run_engine(&mut dispatcher, &launch, &request_id, run, on_print).await;
    // Unlike the blocking path, a stopped run still records a terminal
    // state: nothing else ever resolves this handle, so a poll of a killed
    // script must see *something* final rather than `running` forever.
    if matches!(ended, Ended::TimedOut(_)) {
        op.mark_timed_out();
    }
    let (line, is_error) = result_line(ended, &dispatcher.tools);
    op.finish(&line, is_error);
}

/// The listing label for an inline script (#607): its first non-empty line,
/// truncated — a whole script would bloat every pending-operations reply.
pub(super) fn script_label(script: &str) -> String {
    let line = script
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut label: String = line.chars().take(80).collect();
    if label.len() < line.len() {
        label.push('…');
    }
    format!("script: {label}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_is_the_first_nonempty_line_truncated() {
        assert_eq!(script_label("\n  let x = 1;\nx + 1"), "script: let x = 1;");
        let long = "a".repeat(120);
        let label = script_label(&long);
        assert!(label.starts_with("script: aaa"));
        assert!(label.ends_with('…'));
        assert!(label.chars().count() <= 89);
        assert_eq!(script_label(""), "script: ");
    }
}
