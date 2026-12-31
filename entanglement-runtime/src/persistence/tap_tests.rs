//! The tap's routing state, driven message by message (#1025).

use std::sync::{Arc, Mutex};

use entanglement_core::{content_text, PersistenceSignal};

use super::*;
use crate::persistence::RecordSink;

#[derive(Default)]
struct Sink(Mutex<Vec<(SessionId, LogRecord)>>);

impl RecordSink for Sink {
    fn append(&self, root: &SessionId, record: &LogRecord) -> anyhow::Result<()> {
        self.0.lock().unwrap().push((root.clone(), record.clone()));
        Ok(())
    }
}

fn tap() -> (Tap, GapWriter, Arc<Sink>) {
    let sink = Arc::new(Sink::default());
    let writer = GapWriter::new(sink.clone(), PersistenceSignal::detached());
    (Tap::default(), writer, sink)
}

fn id(s: &str) -> SessionId {
    SessionId::new(s)
}

fn started(session: &str, parent: Option<&str>) -> OutEvent {
    OutEvent::SessionStarted {
        session: id(session),
        parent: parent.map(id),
        predecessor: None,
        agent: "general".into(),
        mode: "build".into(),
        model: None,
        root: parent.is_none(),
        ts: 0,
        user: None,
    }
}

fn resume(session: &str, log: &[OutEvent], copy: bool) -> InMsg {
    let records: Vec<_> = log.iter().map(|ev| (None, ev.clone())).collect();
    InMsg::Resume {
        session: id(session),
        records: records.into(),
        copy,
    }
}

/// `(root, what)` per appended record: a prompt's text, a start's id, else
/// the record itself.
fn written(sink: &Sink) -> Vec<(String, String)> {
    let records = sink.0.lock().unwrap();
    records
        .iter()
        .map(|(root, r)| {
            let what = match &r.payload {
                LogPayload::In(InMsg::Prompt { content, .. }) => content_text(content),
                LogPayload::Out(OutEvent::SessionStarted { session, .. }) => {
                    format!("session_started:{}", session.0)
                }
                other => format!("{other:?}"),
            };
            (root.0.clone(), what)
        })
        .collect()
}

fn row(root: &str, what: &str) -> (String, String) {
    (root.into(), what.into())
}

#[test]
fn a_held_prompt_is_written_when_a_resume_seeds_its_root_and_keeps_its_place() {
    let (mut tap, mut w, sink) = tap();
    tap.on_in(&mut w, InMsg::prompt(id("kid"), "one"));
    assert!(written(&sink).is_empty(), "held until its root is known");
    tap.on_in(
        &mut w,
        resume(
            "kid",
            &[started("r", None), started("kid", Some("r"))],
            false,
        ),
    );
    tap.on_in(&mut w, InMsg::prompt(id("kid"), "two"));
    tap.on_out(&mut w, started("kid", Some("r")));
    assert_eq!(
        written(&sink),
        [
            row("r", "one"),
            row("r", "two"),
            row("r", "session_started:kid")
        ]
    );
}

#[test]
fn a_later_message_queues_behind_one_still_held() {
    let (mut tap, mut w, sink) = tap();
    tap.on_in(&mut w, InMsg::prompt(id("kid"), "one"));
    // A resume of another tree: `kid` is still unrooted.
    tap.on_in(&mut w, resume("o", &[started("o", None)], false));
    tap.on_in(&mut w, InMsg::prompt(id("kid"), "two"));
    tap.on_out(&mut w, started("r", None));
    tap.on_out(&mut w, started("kid", Some("r")));
    assert_eq!(
        written(&sink),
        [
            row("r", "session_started:r"),
            row("r", "one"),
            row("r", "two"),
            row("r", "session_started:kid")
        ]
    );
}

#[test]
fn a_seeded_root_wins_over_the_parent_a_resumed_child_re_announces() {
    let (mut tap, mut w, sink) = tap();
    // `kid` started under `r`, then moved under `r`'s successor `s`, which
    // is a root of its own log.
    let mut log = vec![started("r", None), started("kid", Some("r"))];
    log.push(OutEvent::ParentChanged {
        session: id("kid"),
        parent: id("s"),
    });
    tap.on_out(&mut w, started("s", None));
    tap.on_in(&mut w, resume("kid", &log, false));
    tap.on_out(&mut w, started("kid", Some("s")));
    assert_eq!(
        written(&sink),
        [
            row("s", "session_started:s"),
            row("r", "session_started:kid")
        ]
    );
}

#[test]
fn a_refused_session_that_never_started_leaves_no_log() {
    let (mut tap, mut w, sink) = tap();
    tap.on_in(&mut w, InMsg::prompt(id("ghost"), "hi"));
    tap.on_out(
        &mut w,
        OutEvent::Error {
            session: id("ghost"),
            seq: 0,
            message: "refused".into(),
        },
    );
    tap.on_out(
        &mut w,
        OutEvent::Done {
            session: id("ghost"),
            seq: 0,
        },
    );
    tap.finish();
    assert!(written(&sink).is_empty(), "{:?}", written(&sink));
}

/// A live lazy root's `SetWorkdir` refused before its `SessionStarted`
/// reached the tap: the `Error` waits with the held prompt, in order, and
/// both land once the start resolves the root.
#[test]
fn an_error_before_a_lazy_roots_start_keeps_its_held_prompt() {
    let (mut tap, mut w, sink) = tap();
    tap.on_in(&mut w, InMsg::prompt(id("s"), "hi"));
    tap.on_in(
        &mut w,
        InMsg::SetWorkdir {
            session: id("s"),
            dir: "/nope".into(),
            approve: None,
        },
    );
    let refused = OutEvent::Error {
        session: id("s"),
        seq: 0,
        message: "workdir `/nope` refused".into(),
    };
    tap.on_out(&mut w, refused.clone());
    assert!(written(&sink).is_empty(), "held until the root resolves");
    tap.on_out(&mut w, started("s", None));
    let rows = written(&sink);
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(rows[0], row("s", "hi"));
    assert!(rows[1].1.starts_with("In(SetWorkdir"), "{rows:?}");
    assert_eq!(
        rows[2],
        row("s", &format!("{:?}", LogPayload::Out(refused)))
    );
    assert_eq!(rows[3], row("s", "session_started:s"));
}

/// Records dropped past `HELD_CAP` are tombstoned in the root they would
/// have gone to, ahead of what was still held (#723).
#[test]
fn held_records_dropped_past_the_cap_leave_a_gap() {
    let (mut tap, mut w, sink) = tap();
    tap.on_in(&mut w, InMsg::prompt(id("kid"), "lost"));
    for i in 0..crate::persistence::held::HELD_CAP {
        tap.on_in(&mut w, InMsg::prompt(id(&format!("n{i}")), "noise"));
    }
    tap.on_in(&mut w, InMsg::prompt(id("kid"), "kept"));
    tap.on_out(&mut w, started("r", None));
    tap.on_out(&mut w, started("kid", Some("r")));
    let rows = written(&sink);
    assert_eq!(
        rows,
        [
            row("r", "session_started:r"),
            row("r", &format!("{:?}", LogPayload::Gap { dropped: 1 })),
            row("r", "kept"),
            row("r", "session_started:kid")
        ]
    );
}

#[test]
fn a_copy_seeds_none_of_the_logs_sessions() {
    let (mut tap, mut w, sink) = tap();
    let log = [started("r", None), started("kid", Some("r"))];
    tap.on_in(&mut w, resume("copy", &log, true));
    assert!(tap.roots.is_empty());
    tap.on_out(&mut w, started("copy", None));
    assert_eq!(written(&sink), [row("copy", "session_started:copy")]);
}
