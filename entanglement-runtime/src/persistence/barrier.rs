//! The persistence tap's flush barrier (#1028): an embedder awaits until a
//! session's records are in the sink — `RecordSink::append` returned `Ok`
//! for them — instead of polling its store.
//!
//! A request travels to the tap over its own channel and is answered from
//! the tap's loop, so it is ordered against the records the tap routes: it
//! resolves once the tap has consumed what it waits for, the session has no
//! record held for an unknown root, and the verdict reads the sink's state
//! for that session's root.

use std::collections::HashMap;
use std::time::Duration;

use entanglement_core::{OutEvent, SessionId};
use tokio::sync::{mpsc, oneshot};

use super::gap_writer::GapWriter;
use super::tap::Tap;

/// How far a [`FlushHandle::flush`] waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushUpTo {
    /// Until the tap has consumed the session's content event with this
    /// `seq` (or a later one) — and with it every inbound message before it
    /// (the tap drains inbound first). Seq-less events after it
    /// (`SessionEnded`, `ModeChanged`, …) are not covered: use
    /// [`Emitted`][Self::Emitted] once they were broadcast. Waits for a seq
    /// not yet emitted — and for one that never comes: the session ended
    /// first, or the seq was emitted before this engine started (the tap
    /// counts only the seqs it consumed itself), so such a barrier answers
    /// [`FlushError::Timeout`]. A root already [`Lost`][FlushError::Lost]
    /// or [`Degraded`][FlushError::Degraded] answers that at once, reached
    /// or not: a lag may have swallowed the awaited seq.
    Seq(u64),
    /// Until the tap has consumed every event and inbound message broadcast
    /// before the tap took the request — an `InMsg` counts once the
    /// supervisor took it from the inbox, not when `send` returned.
    Emitted,
}

/// Why a flush barrier did not confirm the session's records.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FlushError {
    /// The sink is failing for the session's root right now
    /// (`PersistenceDegraded`): its records are counted into a pending
    /// `Gap`, not written.
    #[error("persistence of root {root} is degraded: the sink is failing")]
    Degraded { root: SessionId },
    /// The session's root log got a hole since this engine started — a
    /// failed append, a broadcast lag or a held record dropped past the cap,
    /// tombstoned as a `Gap` — so it resumes only up to there
    /// (`resumable_prefix`). Every later barrier on that root says so. A
    /// hole an earlier process left is not reported: the tap knows only the
    /// losses it made itself.
    #[error("root {root} lost records: its log has a gap")]
    Lost { root: SessionId },
    /// Not confirmed within the timeout: the tap is behind (a slow sink), the
    /// awaited seq did not come, or the session's records wait for a root
    /// that has not started.
    #[error("persistence flush timed out")]
    Timeout,
    /// The tap ended (the engine shut down) before it could confirm them.
    #[error("persistence tap is gone")]
    Closed,
}

/// A request handed to the tap.
pub(super) struct Request {
    session: SessionId,
    upto: FlushUpTo,
    reply: oneshot::Sender<Result<(), FlushError>>,
}

/// The embedder's handle on the tap's flush barrier. Cheap to clone; a
/// handle outliving the tap answers [`FlushError::Closed`].
#[derive(Clone)]
pub struct FlushHandle {
    requests: mpsc::UnboundedSender<Request>,
}

impl FlushHandle {
    pub(super) fn new() -> (Self, mpsc::UnboundedReceiver<Request>) {
        let (requests, rx) = mpsc::unbounded_channel();
        (Self { requests }, rx)
    }

    /// Wait until `session`'s records up to `upto` were appended to the
    /// sink, at most `timeout`. With [`FlushUpTo::Emitted`], `Ok` also for
    /// a session the tap never saw (nothing of it is due); a
    /// [`FlushUpTo::Seq`] the tap never consumes waits out `timeout`. A
    /// sink `append` that never returns stalls the tap, so this answers
    /// [`FlushError::Timeout`] rather than hang.
    pub async fn flush(
        &self,
        session: &SessionId,
        upto: FlushUpTo,
        timeout: Duration,
    ) -> Result<(), FlushError> {
        let (reply, answer) = oneshot::channel();
        let request = Request {
            session: session.clone(),
            upto,
            reply,
        };
        self.requests
            .send(request)
            .map_err(|_| FlushError::Closed)?;
        match tokio::time::timeout(timeout, answer).await {
            Err(_) => Err(FlushError::Timeout),
            Ok(Err(_)) => Err(FlushError::Closed),
            Ok(Ok(verdict)) => verdict,
        }
    }
}

/// What the tap has consumed so far.
#[derive(Default)]
pub(super) struct Progress {
    inbound: u64,
    outbound: u64,
    /// session → the highest content seq consumed. Grows with the sessions
    /// seen, as the tap's root map does.
    seqs: HashMap<SessionId, u64>,
}

impl Progress {
    /// `n` inbound messages consumed (a lag skips `n` at once).
    pub(super) fn inbound(&mut self, n: u64) {
        self.inbound = self.inbound.saturating_add(n);
    }

    pub(super) fn outbound(&mut self, n: u64) {
        self.outbound = self.outbound.saturating_add(n);
    }

    /// Note `ev`'s seq. The seq-`0` sentinel of a supervisor `Error` never
    /// advances a session.
    pub(super) fn event(&mut self, ev: &OutEvent) {
        self.outbound(1);
        if let (Some(session), Some(seq @ 1..)) = (ev.session(), ev.seq()) {
            let high = self.seqs.entry(session.clone()).or_default();
            *high = (*high).max(seq);
        }
    }
}

enum Target {
    Seq(u64),
    Counts { inbound: u64, outbound: u64 },
}

struct Pending {
    session: SessionId,
    target: Target,
    reply: oneshot::Sender<Result<(), FlushError>>,
}

/// The barriers waiting in the tap.
#[derive(Default)]
pub(super) struct Barriers(Vec<Pending>);

impl Barriers {
    /// Take `request`; `queued` is what the tap's receivers still hold
    /// (inbound, outbound) — all broadcast before it took the request.
    pub(super) fn register(&mut self, request: Request, progress: &Progress, queued: (u64, u64)) {
        let target = match request.upto {
            FlushUpTo::Seq(seq) => Target::Seq(seq),
            FlushUpTo::Emitted => Target::Counts {
                inbound: progress.inbound.saturating_add(queued.0),
                outbound: progress.outbound.saturating_add(queued.1),
            },
        };
        self.0.push(Pending {
            session: request.session,
            target,
            reply: request.reply,
        });
    }

    /// Answer every barrier the tap has now reached; drop those whose
    /// caller gave up.
    pub(super) fn settle(&mut self, progress: &Progress, tap: &Tap, writer: &GapWriter) {
        if self.0.is_empty() {
            return;
        }
        let mut waiting = Vec::with_capacity(self.0.len());
        for barrier in self.0.drain(..) {
            if barrier.reply.is_closed() {
                continue;
            }
            // A failing or holed root can only stay failed (an outage
            // ends in a `Gap`), so its verdict needs no waiting — and a
            // `Seq` swallowed by a lag would never be reached.
            let answer = match verdict(&barrier.session, tap, writer) {
                Some(Err(e)) => Some(Err(e)),
                ok if reached(&barrier, progress) => ok,
                _ => None,
            };
            match answer {
                Some(answer) => {
                    let _ = barrier.reply.send(answer);
                }
                None => waiting.push(barrier),
            }
        }
        self.0 = waiting;
    }

    /// The tap is ending: settle what it reached, refuse the rest.
    pub(super) fn close(mut self, progress: &Progress, tap: &Tap, writer: &GapWriter) {
        self.settle(progress, tap, writer);
        for barrier in self.0 {
            let _ = barrier.reply.send(Err(FlushError::Closed));
        }
    }
}

fn reached(barrier: &Pending, progress: &Progress) -> bool {
    match barrier.target {
        Target::Seq(seq) => progress
            .seqs
            .get(&barrier.session)
            .is_some_and(|&high| high >= seq),
        Target::Counts { inbound, outbound } => {
            progress.inbound >= inbound && progress.outbound >= outbound
        }
    }
}

/// `None` while the tap defers a write of the session's until a root
/// starts; else whether its root's log is whole (`Ok` too for a session the
/// tap never saw: nothing of it is due).
fn verdict(session: &SessionId, tap: &Tap, writer: &GapWriter) -> Option<Result<(), FlushError>> {
    if tap.defers(session) {
        return None;
    }
    // A session whose start the tap never saw logs under its own id.
    let root = tap.roots.get(session).unwrap_or(session);
    Some(if writer.outage.contains(root) {
        Err(FlushError::Degraded { root: root.clone() })
    } else if writer.holed(root) {
        Err(FlushError::Lost { root: root.clone() })
    } else {
        Ok(())
    })
}

#[cfg(test)]
#[path = "barrier_tests.rs"]
mod tests;
