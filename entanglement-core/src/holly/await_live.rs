//! [`Holly::await_live`] (#1028): wait for a session to be live — a lazy
//! root's first message, a [`SessionLoader`][super::SessionLoader] load, an
//! explicit or by-id resume — instead of polling [`Holly::is_live`].

use std::time::Duration;

use tokio::sync::broadcast::{self, error::RecvError, error::TryRecvError};

use super::Holly;
use crate::protocol::{OutEvent, SessionId};

/// Why [`Holly::await_live`] returned without the session going live.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LiveError {
    /// The engine answered the id with an `Error` while nothing was starting
    /// it: a refused or failed load or resume, an unknown id under a loader
    /// answering `Ok(None)`, a closed id, a lazy root whose engine default
    /// model no longer resolves (#1120). Carries the `Error`'s message.
    #[error("session refused: {0}")]
    Refused(String),
    /// Neither a start nor a refusal within the timeout.
    #[error("session did not go live in time")]
    Timeout,
    /// The engine shut down.
    #[error("engine shut down")]
    Closed,
}

impl Holly {
    /// Resolve once `session` is live: at once when it already is, else on
    /// its [`SessionStarted`][OutEvent::SessionStarted] — whatever starts it
    /// (a lazy root, a [`SessionLoader`][super::SessionLoader] load, an
    /// explicit [`resume`][Self::resume] of a root or a sub-agent by its own
    /// id). It subscribes before it checks, so a start racing the call is
    /// never missed.
    ///
    /// [`LiveError::Refused`] when an [`OutEvent::Error`] for the id arrives
    /// while the supervisor is not starting it (it has no directory entry,
    /// [`session_info`][Self::session_info]): the refusal of the message or
    /// resume that would have started it. An `Error` of a session already
    /// being started (a resumed workdir that fell back to the project root,
    /// a refused `SetWorkdir` ahead of a lazy root's start) keeps waiting.
    /// `Refused` is best-effort under races: a late `Error` of an earlier
    /// incarnation of the id (its teardown, broadcast after this call
    /// subscribed) reads as a refusal too — nothing on the event tells
    /// it from one. Re-check [`is_live`][Self::is_live] or call again when
    /// that matters.
    /// [`LiveError::Timeout`] when neither comes within `timeout`;
    /// [`LiveError::Closed`] when the engine shuts down.
    ///
    /// It only waits: send the message (or resume) that starts the session
    /// yourself, before or after calling this. A broadcast lag that skipped
    /// the start is covered by re-reading [`is_live`][Self::is_live]; one
    /// that skipped a refusal waits out the timeout.
    pub async fn await_live(
        &self,
        session: &SessionId,
        timeout: Duration,
    ) -> Result<(), LiveError> {
        let mut events = self.subscribe();
        if self.is_live(session) {
            return Ok(());
        }
        tokio::time::timeout(timeout, self.watch_start(&mut events, session))
            .await
            .unwrap_or(Err(LiveError::Timeout))
    }

    async fn watch_start(
        &self,
        events: &mut broadcast::Receiver<OutEvent>,
        session: &SessionId,
    ) -> Result<(), LiveError> {
        loop {
            match events.recv().await {
                Ok(ev) if is_start_of(&ev, session) => return Ok(()),
                Ok(OutEvent::Error {
                    session: s,
                    message,
                    ..
                }) if &s == session && !self.starting(session) => {
                    return match start_queued(events, session) {
                        true => Ok(()),
                        false => Err(LiveError::Refused(message)),
                    };
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) if self.is_live(session) => return Ok(()),
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return Err(LiveError::Closed),
            }
        }
    }

    /// Whether the supervisor is starting (or runs) `session`: it registers
    /// the id before the task announces its start.
    fn starting(&self, session: &SessionId) -> bool {
        self.is_live(session) || self.session_info(session).is_some()
    }
}

/// Whether a start of `session` is already queued behind an `Error` read
/// while nothing was starting it: a session that started and went down
/// again before that read announced its start first.
fn start_queued(events: &mut broadcast::Receiver<OutEvent>, session: &SessionId) -> bool {
    loop {
        match events.try_recv() {
            Ok(ev) if is_start_of(&ev, session) => return true,
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty | TryRecvError::Closed) => return false,
        }
    }
}

fn is_start_of(ev: &OutEvent, session: &SessionId) -> bool {
    matches!(ev, OutEvent::SessionStarted { session: s, .. } if s == session)
}
