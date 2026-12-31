//! The persistence tap's flush barrier (#1028) end to end: a barrier asked
//! while records are still in flight, or before they exist, resolves only
//! once the sink holds them; a failing, blocked or gone tap answers with an
//! error instead of hanging. Plus `Holly::await_live` for a sub-agent
//! resumed by its own id (#1025), with the barrier replacing a poll on the
//! store.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use entanglement_core::{Holly, InMsg, OutEvent, SessionId, UnknownSession};
use entanglement_runtime::persistence::{spawn_persistence_tap, FlushError, FlushUpTo, RecordSink};
use entanglement_runtime::session_store::{pair_records, LogPayload, LogRecord};
use tokio::sync::{broadcast, Semaphore};

use crate::record_sink::FlakySink;
use crate::resume_child_by_id::{engine, spawn, Requests, RootLoader, RootSink, Rows};

const WAIT: Duration = Duration::from_secs(5);

/// Takes `delay` per append and blocks while `blocked` is set: a sink that
/// runs behind the engine, so records are still in flight when a barrier is
/// asked.
#[derive(Default)]
pub(crate) struct SlowSink {
    pub(crate) delay: Duration,
    pub(crate) blocked: AtomicBool,
    pub(crate) stored: Mutex<Vec<LogRecord>>,
}

impl RecordSink for SlowSink {
    fn append(&self, _root: &SessionId, record: &LogRecord) -> anyhow::Result<()> {
        while self.blocked.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(self.delay);
        self.stored.lock().unwrap().push(record.clone());
        Ok(())
    }
}

impl SlowSink {
    pub(crate) fn holds(&self, pred: impl Fn(&OutEvent) -> bool) -> bool {
        self.stored
            .lock()
            .unwrap()
            .iter()
            .any(|r| matches!(&r.payload, LogPayload::Out(ev) if pred(ev)))
    }
}

fn slow(delay_ms: u64) -> Arc<SlowSink> {
    Arc::new(SlowSink {
        delay: Duration::from_millis(delay_ms),
        ..SlowSink::default()
    })
}

fn echo() -> Holly {
    Holly::spawn(entanglement_core::EngineConfig::default())
}

async fn next(
    sub: &mut broadcast::Receiver<OutEvent>,
    pred: impl Fn(&OutEvent) -> bool,
) -> OutEvent {
    loop {
        let ev = tokio::time::timeout(WAIT, sub.recv())
            .await
            .expect("timed out waiting for an event")
            .expect("events open");
        if pred(&ev) {
            return ev;
        }
    }
}

fn done_of(sid: &SessionId) -> impl Fn(&OutEvent) -> bool + '_ {
    move |e| matches!(e, OutEvent::Done { session, .. } if session == sid)
}

/// The barrier is asked the moment the `Done` is broadcast, while the slow
/// sink is still writing the turn: it resolves only once the `Done` landed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_barrier_asked_while_records_are_in_flight_waits_for_them() {
    let holly = echo();
    let sink = slow(10);
    let tap = spawn_persistence_tap(&holly, sink.clone());
    let mut sub = holly.subscribe();
    let sid = SessionId::new("inflight");
    holly.send(InMsg::prompt(sid.clone(), "hi")).await.unwrap();
    let seq = next(&mut sub, done_of(&sid))
        .await
        .seq()
        .expect("Done has a seq");
    assert_eq!(
        tap.flush.flush(&sid, FlushUpTo::Seq(seq), WAIT).await,
        Ok(())
    );
    assert!(
        sink.holds(done_of(&sid)),
        "the barrier resolved before the Done landed"
    );
}

/// Asked before the turn exists, a seq barrier waits for that seq.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_barrier_asked_before_its_seq_waits_for_it() {
    let holly = echo();
    let sink = slow(5);
    let tap = spawn_persistence_tap(&holly, sink.clone());
    let sid = SessionId::new("early");
    let barrier = {
        let (flush, sid) = (tap.flush.clone(), sid.clone());
        tokio::spawn(async move { flush.flush(&sid, FlushUpTo::Seq(1), WAIT).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!barrier.is_finished(), "nothing of the session exists yet");
    holly.send(InMsg::prompt(sid.clone(), "hi")).await.unwrap();
    assert_eq!(barrier.await.unwrap(), Ok(()));
    assert!(sink.holds(|e| e.session() == Some(&sid) && e.seq() >= Some(1)));
}

/// `Emitted` covers the seq-less events a seq barrier cannot name: the
/// `SessionEnded` after a close.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_emitted_barrier_covers_seq_less_events() {
    let holly = echo();
    let sink = slow(5);
    let tap = spawn_persistence_tap(&holly, sink.clone());
    let mut sub = holly.subscribe();
    let sid = SessionId::new("closing");
    holly.send(InMsg::prompt(sid.clone(), "hi")).await.unwrap();
    next(&mut sub, done_of(&sid)).await;
    holly
        .send(InMsg::CloseSession {
            session: sid.clone(),
        })
        .await
        .unwrap();
    let ended =
        |e: &OutEvent| matches!(e, OutEvent::SessionEnded { session, .. } if session == &sid);
    next(&mut sub, ended).await;
    assert_eq!(
        tap.flush.flush(&sid, FlushUpTo::Emitted, WAIT).await,
        Ok(())
    );
    assert!(sink.holds(ended));
}

/// A sink that does not return stalls the tap: the barrier times out, and
/// confirms once the sink moves again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_sink_times_out_instead_of_hanging() {
    let holly = echo();
    let sink = slow(0);
    sink.blocked.store(true, Ordering::SeqCst);
    let tap = spawn_persistence_tap(&holly, sink.clone());
    let mut sub = holly.subscribe();
    let sid = SessionId::new("blocked");
    holly.send(InMsg::prompt(sid.clone(), "hi")).await.unwrap();
    next(&mut sub, done_of(&sid)).await;
    let short = Duration::from_millis(100);
    assert_eq!(
        tap.flush.flush(&sid, FlushUpTo::Emitted, short).await,
        Err(FlushError::Timeout)
    );
    sink.blocked.store(false, Ordering::SeqCst);
    assert_eq!(
        tap.flush.flush(&sid, FlushUpTo::Emitted, WAIT).await,
        Ok(())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_sink_answers_degraded() {
    let holly = echo();
    let all: Vec<usize> = (0..10_000).collect();
    let tap = spawn_persistence_tap(&holly, FlakySink::new(&all, Arc::default()));
    let mut sub = holly.subscribe();
    let sid = SessionId::new("down");
    holly.send(InMsg::prompt(sid.clone(), "hi")).await.unwrap();
    next(&mut sub, done_of(&sid)).await;
    assert_eq!(
        tap.flush.flush(&sid, FlushUpTo::Emitted, WAIT).await,
        Err(FlushError::Degraded { root: sid })
    );
}

/// A barrier still waiting when the engine shuts down is answered, and one
/// asked of a finished tap too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_answers_waiting_barriers_closed() {
    let holly = echo();
    let tap = spawn_persistence_tap(&holly, slow(0));
    let sid = SessionId::new("never");
    let barrier = {
        let (flush, sid) = (tap.flush.clone(), sid.clone());
        tokio::spawn(async move { flush.flush(&sid, FlushUpTo::Seq(1_000), WAIT).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    holly.shutdown().await;
    tap.task.await.unwrap();
    assert_eq!(barrier.await.unwrap(), Err(FlushError::Closed));
    assert_eq!(
        tap.flush.flush(&sid, FlushUpTo::Emitted, WAIT).await,
        Err(FlushError::Closed)
    );
}

/// A sub-agent resumed by its own id through a loader (#1025): the barrier
/// confirms the live tree's log is in the store before the fresh engine
/// loads it, and `await_live` resolves on the kid's start — with no poll.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sub_agent_resumed_by_its_id_goes_live() {
    let (root, kid) = (SessionId::new("bar-root"), SessionId::new("bar-kid"));
    let (requests, gate, rows) = (
        Requests::default(),
        Arc::new(Semaphore::new(0)),
        Rows::default(),
    );
    let holly = engine(&requests, &gate, UnknownSession::SpawnBlank);
    let tap = spawn_persistence_tap(&holly, Arc::new(RootSink(rows.clone())));
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(root.clone(), "r1")).await.unwrap();
    next(&mut sub, done_of(&root)).await;
    holly.send(spawn(&kid, &root, "k1")).await.unwrap();
    let seq = next(&mut sub, done_of(&kid)).await.seq().expect("seq");
    tap.flush
        .flush(&kid, FlushUpTo::Seq(seq), WAIT)
        .await
        .unwrap();
    let history = rows.lock().unwrap().clone();

    let loader = Arc::new(RootLoader(history.clone()));
    let fresh = engine(&requests, &gate, UnknownSession::Resume(loader));
    let waiter = {
        let (fresh, kid) = (fresh.clone(), kid.clone());
        tokio::spawn(async move { fresh.await_live(&kid, WAIT).await })
    };
    fresh.send(InMsg::prompt(kid.clone(), "k2")).await.unwrap();
    assert_eq!(waiter.await.unwrap(), Ok(()));
    assert!(!fresh.is_live(&root), "the ancestors stay down");

    // Explicitly, from the root's whole log.
    let log: Vec<LogRecord> = history.into_iter().map(|(_, r)| r).collect();
    let other = engine(&requests, &gate, UnknownSession::SpawnBlank);
    other.resume(kid.clone(), pair_records(&log)).await.unwrap();
    assert_eq!(other.await_live(&kid, WAIT).await, Ok(()));
}
