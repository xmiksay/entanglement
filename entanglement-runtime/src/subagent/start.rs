//! Waiting for a spawned child's start (#1120): the supervisor refuses a
//! `Spawn` with only an `Error` on the child's id — an unknown agent or mode,
//! a model or engine default that does not resolve, a closed id — so a
//! launch that went straight to watching the child's turn would wait for a
//! `Done` that never comes, parking a blocking parent and holding the mode's
//! `max_agents` slot forever.

use std::time::Duration;

use entanglement_core::{Holly, InMsg, OutEvent, SessionId};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::broadcast::Receiver;
use tokio::time::{timeout, Instant};

/// How long a watcher that lagged keeps waiting for the child's start or
/// refusal before it gives up. A lag is already an overloaded engine, and a
/// `Spawn` may sit behind a supervisor backlog, so this is generous; giving up
/// is safe at any point, since the `CloseSession` it sends queues behind
/// that `Spawn` (see [`await_child_start`]).
const LAG_GRACE: Duration = Duration::from_secs(30);

/// How often a lagged watcher re-reads the engine's state: the child's
/// `SessionStarted` may be among the skipped events, and an idle engine
/// emits nothing more to wake the wait.
const LAG_POLL: Duration = Duration::from_millis(100);

/// The child started.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Started {
    /// The watcher lagged past the start, so the child's turn events —
    /// its `Done` included — may be lost: watching for them could wait
    /// forever, so the caller ends the watch as a lagging collector does.
    pub(super) lagged: bool,
}

/// How a [`watch_start`] ended short of a start.
#[derive(Debug, PartialEq, Eq)]
enum NotStarted {
    /// The supervisor refused the `Spawn`, with this reason.
    Refused(String),
    /// The watcher lagged and neither a start nor a refusal came within
    /// [`LAG_GRACE`].
    Unresolved,
    /// The engine shut down.
    Closed,
}

/// Wait until `child` starts, or return why its `Spawn` was refused.
/// `events` must be subscribed before the `Spawn` was sent.
///
/// A lag that leaves the outcome unknown is not read as a refusal: the
/// `Spawn` may still be queued, and a child started after its launch gave
/// up would run unwatched, its slot released. Past [`LAG_GRACE`] this sends
/// a trusted `CloseSession` for the id before failing — the supervisor
/// handles both frames in inbox order, so a still-queued `Spawn` starts and
/// is closed at once, and a refused or never-started id is tombstoned so
/// nothing can start it later (ADR-0028).
pub(super) async fn await_child_start(
    holly: &Holly,
    events: &mut Receiver<OutEvent>,
    child: &SessionId,
) -> Result<Started, String> {
    let starting = || holly.is_live(child) || holly.session_info(child).is_some();
    match watch_start(events, child, starting, LAG_GRACE).await {
        Ok(started) => Ok(started),
        Err(NotStarted::Refused(why)) => Err(why),
        Err(NotStarted::Closed) => Err("engine shut down".to_string()),
        Err(NotStarted::Unresolved) => {
            let _ = holly
                .send(InMsg::CloseSession {
                    session: child.clone(),
                })
                .await;
            Err(format!(
                "lost track of the child's start (event lag); it was closed \
                 after {}s without a start or refusal",
                LAG_GRACE.as_secs()
            ))
        }
    }
}

/// [`await_child_start`]'s wait, over any event stream and state probe.
/// `starting` says whether the supervisor has recorded (or started) the
/// child: it records the id before the session announces its start, so an
/// `Error` of a starting child is its own and keeps the wait going, as in
/// `Holly::await_live`.
async fn watch_start(
    events: &mut Receiver<OutEvent>,
    child: &SessionId,
    starting: impl Fn() -> bool,
    grace: Duration,
) -> Result<Started, NotStarted> {
    // Set by a lag: from then on the state probe, not the stream, has the
    // last word on a start, and the wait is bounded.
    let mut deadline: Option<Instant> = None;
    loop {
        let next = match deadline {
            None => events.recv().await,
            // Checked on every pass, not only when the stream goes quiet: a
            // busy engine never lets the poll time out. A child found
            // starting here may yet announce its start on this receiver,
            // but that cannot be told from a start lost to the lag, so it
            // is treated as lost.
            Some(_) if starting() => return Ok(Started { lagged: true }),
            Some(at) if Instant::now() >= at => return Err(NotStarted::Unresolved),
            Some(_) => match timeout(LAG_POLL, events.recv()).await {
                Ok(next) => next,
                Err(_) => continue,
            },
        };
        match next {
            // Seen after any lag: everything the child emits next is still
            // to come on this receiver.
            Ok(OutEvent::SessionStarted { session, .. }) if &session == child => {
                return Ok(Started { lagged: false })
            }
            Ok(OutEvent::Error {
                session, message, ..
            }) if &session == child && !starting() => return Err(NotStarted::Refused(message)),
            Ok(_) => {}
            Err(RecvError::Lagged(_)) if starting() => return Ok(Started { lagged: true }),
            // The refusal may be among the skipped events, or the `Spawn`
            // still queued: keep waiting, bounded, on the state probe.
            Err(RecvError::Lagged(_)) => {
                deadline.get_or_insert_with(|| Instant::now() + grace);
            }
            Err(RecvError::Closed) => return Err(NotStarted::Closed),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use tokio::sync::broadcast;

    use super::*;

    fn child() -> SessionId {
        SessionId::new("child")
    }

    fn error(session: &SessionId, message: &str) -> OutEvent {
        OutEvent::Error {
            session: session.clone(),
            seq: 0,
            message: message.into(),
        }
    }

    fn started(session: &SessionId) -> OutEvent {
        OutEvent::SessionStarted {
            session: session.clone(),
            parent: None,
            predecessor: None,
            agent: "general".into(),
            mode: "build".into(),
            model: None,
            root: false,
            ts: 0,
            user: None,
        }
    }

    /// A state probe the test flips: whether the supervisor recorded the child.
    fn probe() -> (Arc<AtomicBool>, impl Fn() -> bool) {
        let flag = Arc::new(AtomicBool::new(false));
        let read = flag.clone();
        (flag, move || read.load(Ordering::SeqCst))
    }

    /// A one-slot channel whose receiver lagged past `skipped`.
    fn lagged_past(skipped: &[OutEvent]) -> (broadcast::Sender<OutEvent>, Receiver<OutEvent>) {
        let (tx, rx) = broadcast::channel(1);
        for ev in skipped {
            tx.send(ev.clone()).unwrap();
        }
        // Two past a one-slot buffer: the receiver lags even with no
        // `skipped` events.
        for _ in 0..2 {
            tx.send(error(&SessionId::new("other"), "filler")).unwrap();
        }
        (tx, rx)
    }

    #[tokio::test]
    async fn an_error_of_a_starting_child_is_its_own_not_a_refusal() {
        let (tx, mut rx) = broadcast::channel(8);
        let (flag, starting) = probe();
        flag.store(true, Ordering::SeqCst);
        tx.send(error(&child(), "turn failed")).unwrap();
        tx.send(started(&child())).unwrap();
        let got = watch_start(&mut rx, &child(), starting, LAG_GRACE).await;
        assert_eq!(got, Ok(Started { lagged: false }));
    }

    #[tokio::test]
    async fn an_error_on_an_unrecorded_child_is_its_refusal() {
        let (tx, mut rx) = broadcast::channel(8);
        let (_flag, starting) = probe();
        tx.send(error(&SessionId::new("other"), "not mine"))
            .unwrap();
        tx.send(error(&child(), "unknown agent")).unwrap();
        let got = watch_start(&mut rx, &child(), starting, LAG_GRACE).await;
        assert_eq!(got, Err(NotStarted::Refused("unknown agent".into())));
    }

    #[tokio::test]
    async fn a_lag_past_a_start_reports_the_start_as_lagged() {
        let (_tx, mut rx) = lagged_past(&[started(&child())]);
        let (flag, starting) = probe();
        flag.store(true, Ordering::SeqCst);
        let got = watch_start(&mut rx, &child(), starting, LAG_GRACE).await;
        assert_eq!(got, Ok(Started { lagged: true }));
    }

    /// The `Spawn` was still queued when the watcher lagged: the wait goes
    /// on, and a start found by the probe ends it as lagged.
    #[tokio::test(start_paused = true)]
    async fn a_lag_before_the_start_keeps_waiting_for_it() {
        let (_tx, mut rx) = lagged_past(&[]);
        let (flag, starting) = probe();
        let wait =
            tokio::spawn(async move { watch_start(&mut rx, &child(), starting, LAG_GRACE).await });
        tokio::time::sleep(LAG_GRACE / 2).await;
        assert!(!wait.is_finished(), "a lag alone is not a refusal");
        flag.store(true, Ordering::SeqCst);
        assert_eq!(wait.await.unwrap(), Ok(Started { lagged: true }));
    }

    /// After a lag the stream still carries what is sent later: a start, or
    /// a refusal.
    #[tokio::test(start_paused = true)]
    async fn a_lag_still_sees_a_later_start_or_refusal() {
        for (late, want) in [
            (started(&child()), Ok(Started { lagged: false })),
            (
                error(&child(), "refused"),
                Err(NotStarted::Refused("refused".into())),
            ),
        ] {
            let (tx, mut rx) = lagged_past(&[]);
            let (_flag, starting) = probe();
            let wait =
                tokio::spawn(
                    async move { watch_start(&mut rx, &child(), starting, LAG_GRACE).await },
                );
            tokio::time::sleep(LAG_POLL * 3).await;
            tx.send(late).unwrap();
            assert_eq!(wait.await.unwrap(), want);
        }
    }

    /// Neither a start nor a refusal within the grace: unresolved, which
    /// the caller answers by closing the id.
    #[tokio::test(start_paused = true)]
    async fn a_lag_with_no_outcome_gives_up_after_the_grace() {
        let (tx, mut rx) = lagged_past(&[error(&child(), "refused")]);
        let (_flag, starting) = probe();
        let wait =
            tokio::spawn(async move { watch_start(&mut rx, &child(), starting, LAG_GRACE).await });
        // Other sessions keep the stream busy: the deadline still holds.
        let other = SessionId::new("other");
        let chatter = tokio::spawn(async move {
            loop {
                let _ = tx.send(error(&other, "chatter"));
                tokio::time::sleep(LAG_POLL / 4).await;
            }
        });
        let got = wait.await.unwrap();
        chatter.abort();
        assert_eq!(got, Err(NotStarted::Unresolved));
    }
}
