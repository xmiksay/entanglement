//! The engine's persistence drain on shutdown (#1046) and its flush barrier
//! (#1028): `persistence_drain` sets how long shutdown waits for a slow
//! sink — longer than its delay drains, shorter gives up — and `shutdown_with_tap` hands the tap's task to the
//! embedder's own deadline.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use entanglement_core::{EchoLlm, InMsg, Llm, OutEvent, SessionId};
use entanglement_runtime::persistence::FlushUpTo;
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::{Engine, EngineBuilder, ToolRegistry};

use crate::flush_barrier::SlowSink;

struct AllowAll;

#[async_trait::async_trait]
impl PermissionResolver for AllowAll {
    async fn resolve(&self, _ctx: &ResolveCtx<'_>, _tool: &str, _input: &str) -> Grade {
        Grade::Allow
    }
}

fn builder(sink: Arc<SlowSink>) -> EngineBuilder {
    Engine::builder(
        Arc::new(|| Box::new(EchoLlm) as Box<dyn Llm>),
        ToolRegistry::new().shared(),
        Arc::new(AllowAll),
        sink,
    )
}

fn is_done(sid: &SessionId) -> impl Fn(&OutEvent) -> bool + '_ {
    move |e| matches!(e, OutEvent::Done { session, .. } if session == sid)
}

/// Runs one turn on `engine` with the sink blocked, so its whole log is
/// still buffered in the tap when the engine shuts down.
async fn turn_into_a_blocked_sink(engine: &Engine, sink: &SlowSink, sid: &SessionId) {
    sink.blocked.store(true, Ordering::SeqCst);
    let mut sub = engine.holly().subscribe();
    engine
        .holly()
        .send(InMsg::prompt(sid.clone(), "hi"))
        .await
        .unwrap();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
            .await
            .expect("turn never finished")
            .expect("outbox open");
        if is_done(sid)(&ev) {
            return;
        }
    }
}

/// Unblocks `sink` after `after`, from a plain thread: the sink blocks a
/// runtime worker, so the release must not need the runtime.
fn release_after(sink: &Arc<SlowSink>, after: Duration) -> std::thread::JoinHandle<()> {
    let sink = sink.clone();
    std::thread::spawn(move || {
        std::thread::sleep(after);
        sink.blocked.store(false, Ordering::SeqCst);
    })
}

/// How long the sink stays blocked after shutdown starts: between the two
/// drains below, so the configured drain alone decides the outcome.
const SINK_DELAY: Duration = Duration::from_millis(300);

/// A drain longer than the sink's delay waits it out — nothing is lost at
/// shutdown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drain_longer_than_the_sink_delay_waits_for_it() {
    let sink = Arc::new(SlowSink::default());
    let engine = builder(sink.clone())
        .persistence_drain(Duration::from_secs(1))
        .build()
        .expect("valid config");
    let sid = SessionId::new("slow-db");
    turn_into_a_blocked_sink(&engine, &sink, &sid).await;
    let started = Instant::now();
    let release = release_after(&sink, SINK_DELAY);
    assert!(engine.shutdown().await, "the tap drained within the drain");
    assert!(started.elapsed() >= SINK_DELAY, "waited for the sink");
    assert!(
        sink.holds(is_done(&sid)),
        "the buffered turn reached the sink"
    );
    release.join().unwrap();
}

/// A drain shorter than the sink's delay gives up on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drain_shorter_than_the_sink_delay_gives_up() {
    let sink = Arc::new(SlowSink::default());
    let engine = builder(sink.clone())
        .persistence_drain(Duration::from_millis(100))
        .build()
        .expect("valid config");
    turn_into_a_blocked_sink(&engine, &sink, &SessionId::new("stuck")).await;
    let release = release_after(&sink, SINK_DELAY);
    assert!(
        !engine.shutdown().await,
        "the tap is detached past the drain"
    );
    release.join().unwrap();
}

/// `shutdown_with_tap` waits for nothing; the embedder awaits the tap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_with_tap_hands_the_tap_to_the_embedder() {
    let sink = Arc::new(SlowSink::default());
    let engine = builder(sink.clone()).build().expect("valid config");
    let sid = SessionId::new("own-deadline");
    turn_into_a_blocked_sink(&engine, &sink, &sid).await;
    let tap = engine.shutdown_with_tap().await;
    assert!(!tap.is_finished(), "the sink is still blocked");
    let release = release_after(&sink, Duration::from_millis(200));
    tokio::time::timeout(Duration::from_secs(10), tap)
        .await
        .expect("the tap ends once the sink moves")
        .expect("tap task");
    assert!(sink.holds(is_done(&sid)));
    release.join().unwrap();
}

/// The engine's own barrier: a turn's `Done` is in the sink once `flush`
/// returns, the tap having been behind when it was asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_engine_flushes_a_session() {
    let sink = Arc::new(SlowSink::default());
    let engine = builder(sink.clone()).build().expect("valid config");
    let sid = SessionId::new("flushed");
    turn_into_a_blocked_sink(&engine, &sink, &sid).await;
    let release = release_after(&sink, Duration::from_millis(100));
    let wait = Duration::from_secs(10);
    engine
        .flush(&sid, FlushUpTo::Emitted, wait)
        .await
        .expect("flushed");
    assert!(sink.holds(is_done(&sid)));
    // The handle is owned, so it moves into a task without the engine.
    let handle = engine.flush_handle();
    let id = sid.clone();
    let task = tokio::spawn(async move { handle.flush(&id, FlushUpTo::Emitted, wait).await });
    assert_eq!(task.await.expect("flush task"), Ok(()));
    release.join().unwrap();
    engine.shutdown().await;
}
