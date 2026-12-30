//! A session forked away by a compaction (ADR-0205) still holds the commands
//! it never got to: stashed behind the turn that overflowed, or queued in its
//! inbox. A compaction request among them can no longer run here — the
//! history it would summarize now lives in the successor — yet its sender
//! waits for a `Done`. Each one is answered with an `Error` naming the
//! successor, then a `Done`, so a host never mistakes a dropped request for a
//! successful one (#1047: a lost `Compact` would leave the successor on the
//! old prompt). Every other leftover keeps its old fate: dropped with the
//! retired session.

use std::collections::VecDeque;

use tokio::sync::{broadcast, mpsc};

use super::emit::emit_turn_error;
use super::fork::PendingFork;
use super::SessionCmd;
use crate::holly::SeqCell;
use crate::protocol::{OutEvent, SessionId};

/// Answer the leftovers, then dispatch `fork`. Answering *before* the
/// dispatch keeps these records — and the `SessionEnded` the caller emits
/// next — ahead of the successor's on the wire, as for every retired source.
pub(super) fn retire_into(
    fork: Box<PendingFork>,
    session: &SessionId,
    seq: &SeqCell,
    events: &broadcast::Sender<OutEvent>,
    stash: &mut VecDeque<SessionCmd>,
    rx: &mut mpsc::Receiver<SessionCmd>,
) {
    let successor = fork.successor().clone();
    let answer = |cmd: SessionCmd| {
        if awaits_done(&cmd) {
            emit_turn_error(
                session,
                seq,
                events,
                format!("this session was compacted into {successor}; resend there"),
            );
        }
    };
    stash.drain(..).for_each(answer);
    while let Ok(cmd) = rx.try_recv() {
        answer(cmd);
    }
    fork.dispatch();
}

/// A compaction request — the typed `Compact` or any `Oneshot`, whose only
/// op is `compact` — whose sender waits for this session's `Done`.
fn awaits_done(cmd: &SessionCmd) -> bool {
    matches!(cmd, SessionCmd::Compact(_) | SessionCmd::Oneshot(..))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::CompactRequest;

    #[test]
    fn only_compaction_requests_are_answered() {
        assert!(awaits_done(&SessionCmd::Compact(CompactRequest::default())));
        assert!(awaits_done(&SessionCmd::Oneshot(
            "compact".into(),
            serde_json::Value::Null
        )));
        assert!(!awaits_done(&SessionCmd::Prompt(vec![])));
        assert!(!awaits_done(&SessionCmd::Stop));
        assert!(!awaits_done(&SessionCmd::SetMode("plan".into())));
    }
}
