//! The flush barrier's bookkeeping, driven record by record (#1028).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use entanglement_core::{InMsg, PersistenceSignal};
use tokio::sync::oneshot::error::TryRecvError;

use super::*;
use crate::persistence::RecordSink;
use crate::session_store::LogRecord;

/// Fails every append while `down` is set.
#[derive(Default)]
struct Switch {
    down: AtomicBool,
}

impl RecordSink for Switch {
    fn append(&self, _root: &SessionId, _record: &LogRecord) -> anyhow::Result<()> {
        if self.down.load(Ordering::SeqCst) {
            anyhow::bail!("store down");
        }
        Ok(())
    }
}

struct Rig {
    tap: Tap,
    writer: GapWriter,
    sink: Arc<Switch>,
    progress: Progress,
    barriers: Barriers,
}

type Answer = oneshot::Receiver<Result<(), FlushError>>;

impl Rig {
    fn new() -> Self {
        let sink = Arc::new(Switch::default());
        Self {
            tap: Tap::default(),
            writer: GapWriter::new(sink.clone(), PersistenceSignal::detached()),
            sink,
            progress: Progress::default(),
            barriers: Barriers::default(),
        }
    }

    fn ask(&mut self, session: &str, upto: FlushUpTo, queued: (u64, u64)) -> Answer {
        let (reply, answer) = oneshot::channel();
        let request = Request {
            session: id(session),
            upto,
            reply,
        };
        self.barriers.register(request, &self.progress, queued);
        self.settle();
        answer
    }

    fn out(&mut self, ev: OutEvent) {
        self.progress.event(&ev);
        self.tap.on_out(&mut self.writer, ev);
        self.settle();
    }

    fn inbound(&mut self, msg: InMsg) {
        self.progress.inbound(1);
        self.tap.on_in(&mut self.writer, msg);
        self.settle();
    }

    fn settle(&mut self) {
        self.barriers
            .settle(&self.progress, &self.tap, &self.writer);
    }
}

fn id(s: &str) -> SessionId {
    SessionId::new(s)
}

fn started(session: &str) -> OutEvent {
    OutEvent::SessionStarted {
        session: id(session),
        parent: None,
        predecessor: None,
        agent: "general".into(),
        mode: "build".into(),
        model: None,
        root: true,
        ts: 0,
        user: None,
    }
}

fn text(session: &str, seq: u64) -> OutEvent {
    OutEvent::TextDelta {
        session: id(session),
        seq,
        text: "x".into(),
    }
}

fn pending(answer: &mut Answer) -> bool {
    matches!(answer.try_recv(), Err(TryRecvError::Empty))
}

#[test]
fn a_seq_barrier_waits_for_that_seq() {
    let mut rig = Rig::new();
    rig.out(started("a"));
    let mut answer = rig.ask("a", FlushUpTo::Seq(2), (0, 0));
    rig.out(text("a", 1));
    rig.out(text("b", 5));
    assert!(pending(&mut answer), "another session's seq is not a's");
    rig.out(text("a", 2));
    assert_eq!(answer.try_recv(), Ok(Ok(())));
    // Asked again once passed, it answers at once.
    let mut again = rig.ask("a", FlushUpTo::Seq(1), (0, 0));
    assert_eq!(again.try_recv(), Ok(Ok(())));
}

#[test]
fn the_seq_zero_sentinel_never_advances_a_session() {
    let mut rig = Rig::new();
    rig.out(started("a"));
    let mut answer = rig.ask("a", FlushUpTo::Seq(0), (0, 0));
    assert!(pending(&mut answer), "seq 0 is never consumed");
    rig.out(OutEvent::Error {
        session: id("a"),
        seq: 0,
        message: "shed".into(),
    });
    assert!(pending(&mut answer));
}

#[test]
fn an_emitted_barrier_waits_for_what_was_queued() {
    let mut rig = Rig::new();
    rig.out(started("a"));
    let mut answer = rig.ask("a", FlushUpTo::Emitted, (1, 2));
    rig.out(text("a", 1));
    rig.inbound(InMsg::prompt(id("a"), "hi"));
    assert!(pending(&mut answer), "one outbound still queued");
    rig.out(OutEvent::SessionEnded {
        session: id("a"),
        ts: 0,
    });
    assert_eq!(answer.try_recv(), Ok(Ok(())));
}

#[test]
fn a_never_seen_session_has_nothing_due() {
    let mut rig = Rig::new();
    let mut answer = rig.ask("ghost", FlushUpTo::Emitted, (0, 0));
    assert_eq!(answer.try_recv(), Ok(Ok(())));
}

/// A lazy root's first prompt waits for its start; so does its barrier.
#[test]
fn held_records_hold_the_barrier_until_their_root_resolves() {
    let mut rig = Rig::new();
    rig.inbound(InMsg::prompt(id("lazy"), "hi"));
    let mut answer = rig.ask("lazy", FlushUpTo::Emitted, (0, 0));
    assert!(pending(&mut answer), "the prompt is held, not written");
    rig.out(started("lazy"));
    assert_eq!(answer.try_recv(), Ok(Ok(())));
}

#[test]
fn a_failing_sink_is_degraded_then_lost_after_recovery() {
    let mut rig = Rig::new();
    rig.out(started("a"));
    rig.sink.down.store(true, Ordering::SeqCst);
    rig.out(text("a", 1));
    let mut answer = rig.ask("a", FlushUpTo::Seq(1), (0, 0));
    assert_eq!(
        answer.try_recv(),
        Ok(Err(FlushError::Degraded { root: id("a") }))
    );
    rig.sink.down.store(false, Ordering::SeqCst);
    rig.out(text("a", 2));
    let mut answer = rig.ask("a", FlushUpTo::Seq(2), (0, 0));
    assert_eq!(
        answer.try_recv(),
        Ok(Err(FlushError::Lost { root: id("a") }))
    );
    // Another root's log is whole.
    rig.out(started("b"));
    let mut whole = rig.ask("b", FlushUpTo::Emitted, (0, 0));
    assert_eq!(whole.try_recv(), Ok(Ok(())));
}

#[test]
fn closing_refuses_what_never_came_and_drops_a_caller_that_left() {
    let mut rig = Rig::new();
    rig.out(started("a"));
    let mut unreached = rig.ask("a", FlushUpTo::Seq(9), (0, 0));
    let gone = rig.ask("a", FlushUpTo::Seq(9), (0, 0));
    drop(gone);
    rig.settle();
    assert_eq!(rig.barriers.0.len(), 1, "the abandoned barrier is dropped");
    rig.barriers.close(&rig.progress, &rig.tap, &rig.writer);
    assert_eq!(unreached.try_recv(), Ok(Err(FlushError::Closed)));
}

/// A lag that swallowed the awaited seq tombstones the root: the barrier
/// answers `Lost` at once instead of waiting out its timeout.
#[test]
fn a_lag_that_swallows_the_seq_answers_lost() {
    let mut rig = Rig::new();
    rig.out(started("a"));
    let mut answer = rig.ask("a", FlushUpTo::Seq(2), (0, 0));
    rig.out(text("a", 1));
    assert!(pending(&mut answer));
    rig.progress.outbound(3);
    crate::persistence::record_gap(&mut rig.writer, &rig.tap.roots, 3, "outbound");
    rig.settle();
    assert_eq!(
        answer.try_recv(),
        Ok(Err(FlushError::Lost { root: id("a") }))
    );
}

/// A child's spawn prompt is written only after its start; its barrier waits.
#[test]
fn a_cached_spawn_prompt_holds_the_barrier_until_the_child_starts() {
    let mut rig = Rig::new();
    rig.inbound(InMsg::Spawn {
        session: id("kid"),
        parent: None,
        predecessor: None,
        agent: "general".into(),
        prompt: "go".into(),
        user: None,
        model: None,
        mode: None,
        workdir: None,
    });
    let mut answer = rig.ask("kid", FlushUpTo::Emitted, (0, 0));
    assert!(pending(&mut answer), "the spawn prompt waits for the start");
    rig.out(started("kid"));
    assert_eq!(answer.try_recv(), Ok(Ok(())));
}

/// An adoption pointer waits for its adopting parent's start; so do the
/// barriers of the parent and of the moved session.
#[test]
fn a_pending_adoption_holds_the_barrier_until_the_parent_starts() {
    let mut rig = Rig::new();
    rig.out(started("a"));
    rig.out(OutEvent::ParentChanged {
        session: id("a"),
        parent: id("succ"),
    });
    let mut moved = rig.ask("a", FlushUpTo::Emitted, (0, 0));
    let mut parent = rig.ask("succ", FlushUpTo::Emitted, (0, 0));
    assert!(
        pending(&mut moved),
        "the pointer to a's history is not written"
    );
    assert!(pending(&mut parent));
    rig.out(started("succ"));
    assert_eq!(moved.try_recv(), Ok(Ok(())));
    assert_eq!(parent.try_recv(), Ok(Ok(())));
}
