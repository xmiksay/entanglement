//! Awaiting a parked decision, optionally bounded by a mode's
//! `question_timeout` (ADR-0207 §11).

use std::time::Duration;

use entanglement_core::SessionId;
use tokio::sync::oneshot;

use super::PendingDecisions;
use crate::seam::Decision;

/// A park's receiver, armed until its wait ends: dropped armed — the
/// waiting future itself dropped — it closes the receiver and takes its
/// own entry (`(session, request_id)` exactly, only while closed, so a card
/// a re-offer put under the key stays), reporting it `Stopped`.
pub(super) struct ParkGuard<'a> {
    pending: &'a PendingDecisions,
    session: &'a SessionId,
    request_id: &'a str,
    rx: oneshot::Receiver<Decision>,
    armed: bool,
}

impl<'a> ParkGuard<'a> {
    pub(super) fn new(
        pending: &'a PendingDecisions,
        session: &'a SessionId,
        request_id: &'a str,
        rx: oneshot::Receiver<Decision>,
    ) -> Self {
        Self {
            pending,
            session,
            request_id,
            rx,
            armed: true,
        }
    }

    pub(super) fn rx(&mut self) -> &mut oneshot::Receiver<Decision> {
        &mut self.rx
    }

    /// The wait ended on its own: the caller owns what follows.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ParkGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            // Closed first: `forget` only ever takes a waiter that is gone.
            self.rx.close();
            self.pending.abandon(self.session, self.request_id);
        }
    }
}

/// Await a registered waiter's decision. A dropped sender — the router resolved a
/// `Stop`, a re-register superseded this waiter, or the whole executor stopped —
/// resolves to [`Decision::Stop`], preserving the "inbox closed ⇒ unwind
/// silently" semantics the broadcast park had (ADR-0017).
pub async fn await_decision(rx: oneshot::Receiver<Decision>) -> Decision {
    rx.await.unwrap_or(Decision::Stop)
}

/// Like [`await_decision`], bounded by an optional `timeout` (ADR-0207 §11,
/// stage 5c: a mode's `question_timeout` governs both `ask_user` questions
/// and parked tool approvals). `None` waits forever, identical to
/// [`await_decision`] — this module knows nothing about modes, only
/// durations, so the `0` = infinite translation happens in the caller
/// (`crate::run_limits::timeout`). `None` in the *return* means the timeout
/// elapsed with no decision delivered; the receiver is then dropped, so a
/// decision landing after the deadline (a slow head, a stale approval)
/// resolves to nothing rather than being silently applied late.
pub async fn await_decision_timed(
    rx: oneshot::Receiver<Decision>,
    timeout: Option<Duration>,
) -> Option<Decision> {
    match timeout {
        None => Some(await_decision(rx).await),
        Some(d) => tokio::time::timeout(d, rx)
            .await
            .ok()
            .map(|res| res.unwrap_or(Decision::Stop)),
    }
}
