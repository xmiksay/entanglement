//! Tree-membership edge cases from the #870 reviews (ADR-0236), within one
//! conversation (#1106): grandchildren across a move, a moved child's turns,
//! an unreadable manifest, the order within the manifest, edges ordered by
//! `c` across files, and a move inside one tree.

use entanglement_core::{AgentState, OutEvent, SessionId};

use super::tests::Fixture;
use super::tests_moved::{exec, log, moved, prompt, sid, started, LiveTree};
use entanglement_runtime::session_store::LogPayload;
use entanglement_runtime::session_store::LogRecord;

fn pc(child: &SessionId, parent: &SessionId) -> LogPayload {
    LogPayload::Out(OutEvent::ParentChanged {
        session: child.clone(),
        parent: parent.clone(),
    })
}

/// `pred` spawned `child`; both log (and back up) in `pred`'s conversation.
fn base(f: &Fixture, pred: &str) -> (SessionId, SessionId, SessionId) {
    let (pred, succ, child) = (sid(pred), sid("succ"), sid("child"));
    log(f, &pred, started(&pred, None, None));
    log(f, &pred, prompt(&pred, "delegate"));
    log(f, &child, started(&child, Some(&pred), None));
    log(f, &child, prompt(&child, "task"));
    (pred, succ, child)
}

fn succ_starts(f: &Fixture, pred: &SessionId, succ: &SessionId) {
    log(f, succ, started(succ, None, Some(pred)));
    log(f, succ, prompt(succ, "[Conversation summary]"));
}

#[test]
fn rv_grandchild_before_and_after_move() {
    let f = Fixture::new();
    let tree = LiveTree::install(&f.backups);
    let (pred, succ, child) = base(&f, "pred");
    let (gk, gk2) = (sid("gk"), sid("gk2"));
    tree.set(&pred, None);
    tree.set(&child, Some(&pred));
    tree.set(&gk, Some(&child));
    log(&f, &gk, started(&gk, Some(&child), None));
    log(&f, &gk, exec(&gk, 1));
    f.change(&gk, "gpre.txt", Some(b"x"));
    tree.set(&succ, None);
    tree.set(&child, Some(&succ));
    log(&f, &child, pc(&child, &succ));
    succ_starts(&f, &pred, &succ);
    log(&f, &gk, exec(&gk, 2));
    f.change(&gk, "gpost.txt", Some(b"x"));
    tree.set(&gk2, Some(&child));
    log(&f, &gk2, started(&gk2, Some(&child), None));
    log(&f, &gk2, exec(&gk2, 1));
    f.change(&gk2, "g2.txt", Some(b"x"));
    let status = |state| OutEvent::Status {
        session: gk2.clone(),
        state,
    };
    f.backups.fold_for_test(&status(AgentState::Working));
    assert!(f.backups.revert(&succ, Some(0)).is_err(), "busy grandchild");
    assert!(
        f.backups.revert(&pred, Some(0)).is_ok(),
        "pred doesn't wait"
    );
    f.backups.fold_for_test(&status(AgentState::Idle));
    let mut r = f.backups.revert(&succ, Some(0)).unwrap().restored;
    r.sort();
    assert_eq!(r, vec!["g2.txt", "gpost.txt"]);
}

#[test]
fn rv_turns_of_moved_child_vs_successor_prompts() {
    let f = Fixture::new();
    let (pred, succ, child) = base(&f, "pred");
    log(&f, &child, pc(&child, &succ));
    succ_starts(&f, &pred, &succ);
    log(&f, &child, exec(&child, 1));
    f.change(&child, "t1.txt", Some(b"x"));
    log(&f, &succ, prompt(&succ, "p2"));
    log(&f, &child, exec(&child, 2));
    f.change(&child, "t2.txt", Some(b"x"));
    let t: Vec<u32> = f
        .backups
        .turns(&succ)
        .unwrap()
        .iter()
        .map(|t| t.turn)
        .collect();
    assert_eq!(t, vec![1, 2]);
    assert_eq!(
        f.backups.revert(&succ, Some(1)).unwrap().restored,
        vec!["t2.txt"]
    );
    assert_eq!(
        f.backups.revert(&succ, None).unwrap().restored,
        vec!["t1.txt"]
    );
}

/// A conversation keeps one manifest (#1106), the successor's and the
/// moved child's alike: unreadable (here a directory, a real I/O error), it
/// fails the revert rather than reverting part of the tree.
#[test]
fn an_unreadable_manifest_fails_the_revert() {
    let f = Fixture::new();
    let (pred, succ, child) = base(&f, "pred");
    log(&f, &child, pc(&child, &succ));
    succ_starts(&f, &pred, &succ);
    log(&f, &succ, exec(&succ, 1));
    f.change(&succ, "s.txt", Some(b"x"));
    assert_eq!(f.store.conversation_of(&succ).unwrap(), Some(pred.clone()));
    let own = f
        .store
        .backups_dir(&pred)
        .unwrap()
        .join(super::manifest::MANIFEST);
    assert!(
        own.is_file(),
        "the successor's change is in pred's manifest"
    );
    std::fs::remove_file(&own).unwrap();
    std::fs::create_dir_all(&own).unwrap();
    assert!(f.backups.revert(&succ, Some(0)).is_err());
}

/// The clock steps back between two changes of one file in one manifest:
/// record order, not the wall clock, decides which change is first.
#[test]
fn one_manifests_order_survives_a_clock_step_back() {
    let f = Fixture::new();
    std::fs::write(f.path("a.txt"), "v0").unwrap();
    f.prompt(&f.sid, "edit");
    f.change(&f.sid, "a.txt", Some(b"v1"));
    f.change(&f.sid, "a.txt", Some(b"v2"));
    let manifest = f
        .store
        .backups_dir(&f.sid)
        .unwrap()
        .join(super::manifest::MANIFEST);
    let text = std::fs::read_to_string(&manifest).unwrap();
    let mut lines: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let first = lines[0]["ts"].as_u64().unwrap();
    lines[1]["ts"] = (first - 1).into();
    let out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    std::fs::write(&manifest, out.join("\n") + "\n").unwrap();

    let r = f.backups.revert(&f.sid, Some(0)).unwrap();
    assert_eq!(r.restored, vec!["a.txt"], "{r:?}");
    assert_eq!(f.read("a.txt").unwrap(), b"v0");
}

/// A child resumed under `succ` and moved again to `succ2` (in a conversation
/// named `zpred`, so no name order helps): the index takes each edge by `c`,
/// its latest parent is `succ2`, so its post-resume write is `succ2`'s.
#[test]
fn a_resumed_childs_latest_edge_is_taken_by_c() {
    let f = Fixture::new();
    let (pred, succ, child) = base(&f, "zpred");
    let succ2 = sid("succ2");
    log(&f, &child, pc(&child, &succ));
    succ_starts(&f, &pred, &succ);
    // A cold resume: the child re-announces itself under `succ`'s root.
    log(&f, &child, started(&child, Some(&succ), None));
    log(&f, &child, pc(&child, &succ2));
    succ_starts(&f, &succ, &succ2);
    log(&f, &child, exec(&child, 1));
    f.change(&child, "late.txt", Some(b"x"));

    f.backups.fold_for_test(&OutEvent::Status {
        session: child.clone(),
        state: AgentState::Working,
    });
    assert!(
        f.backups.revert(&succ2, Some(0)).is_err(),
        "succ2 waits on it"
    );
    f.backups.fold_for_test(&OutEvent::Status {
        session: child,
        state: AgentState::Idle,
    });
    assert_eq!(
        f.backups.revert(&succ2, Some(0)).unwrap().restored,
        vec!["late.txt"]
    );
}

/// The same file changed by the moved child first and the successor after,
/// in the conversation's one manifest: record order puts the child's change
/// first, so its `before` is restored and the successor's `after` is what
/// the conflict check expects.
#[test]
fn a_file_the_moved_child_changed_before_the_successor_restores_the_childs_before() {
    let m = moved();
    let f = &m.f;
    std::fs::write(f.path("a.txt"), "v0").unwrap();
    log(f, &m.child, exec(&m.child, 2));
    f.change(&m.child, "a.txt", Some(b"child"));
    log(f, &m.succ, exec(&m.succ, 1));
    f.change(&m.succ, "a.txt", Some(b"succ"));

    let report = f.backups.revert(&m.succ, Some(0)).unwrap();
    assert_eq!(report.restored, vec!["a.txt"], "{report:?}");
    assert!(report.skipped.is_empty());
    assert_eq!(f.read("a.txt").unwrap(), b"v0");
}

/// A sub-agent's compaction moves its children to its successor, both under
/// the same root: the grandchild's writes from before and after the move
/// both stay in the root's tree.
#[test]
fn a_move_within_the_tree_keeps_every_write() {
    let f = Fixture::new();
    let (root, sub, sub2, kid) = (sid("root"), sid("sub"), sid("sub2"), sid("kid"));
    log(&f, &root, started(&root, None, None));
    log(&f, &root, prompt(&root, "go"));
    log(&f, &sub, started(&sub, Some(&root), None));
    log(&f, &kid, started(&kid, Some(&sub), None));
    log(&f, &kid, exec(&kid, 1));
    f.change(&kid, "pre.txt", Some(b"pre"));
    log(&f, &kid, pc(&kid, &sub2));
    log(&f, &sub2, started(&sub2, Some(&root), Some(&sub)));
    log(&f, &kid, exec(&kid, 2));
    f.change(&kid, "post.txt", Some(b"post"));

    let report = f.backups.revert(&root, Some(0)).unwrap();
    let mut restored = report.restored.clone();
    restored.sort();
    assert_eq!(restored, vec!["post.txt", "pre.txt"]);
}

/// Before a session's start lands, its folded link decides: a successor of
/// a placed root joins that conversation; one whose predecessor is placed
/// nowhere (neither by the sink nor on disk) gets no guessed
/// `conv/<pred>/backups` beside no journal; a fresh root's conversation is
/// named after it.
#[test]
fn an_unplaced_lineage_gets_no_guessed_backups_dir() {
    let f = Fixture::new();
    let (pred, succ, fresh) = (sid("gone"), sid("succ2"), sid("fresh"));
    let fold = |p: LogPayload| match p {
        LogPayload::Out(ev) => f.backups.fold_for_test(&ev),
        other => unreachable!("{other:?}"),
    };
    fold(started(&succ, None, Some(&pred)));
    let err = f.backups.conv_of(&succ).unwrap_err();
    assert!(
        format!("{err:#}").contains("no conversation known"),
        "{err:#}"
    );
    fold(started(&fresh, None, None));
    assert_eq!(f.backups.conv_of(&fresh).unwrap(), fresh);
    let next = sid("next");
    fold(started(&next, None, Some(&f.sid)));
    assert_eq!(f.backups.conv_of(&next).unwrap(), f.sid);
}

/// A background call launched before the move writes after the successor's
/// second prompt: the call (logged before the child joined the successor's
/// tree) cannot date the write — `c` would put it before the seed, in turn
/// 1 — so the wall clock places it in turn 2.
#[test]
fn a_call_from_before_the_move_dates_its_later_write_by_the_clock() {
    let m = moved();
    let f = &m.f;
    log(f, &m.succ, prompt(&m.succ, "two"));
    // Placed by the child's `exec(1)` from before the move (request `req`).
    f.change(&m.child, "late.txt", Some(b"x"));
    let turns: Vec<(u32, usize)> = f
        .backups
        .turns(&m.succ)
        .unwrap()
        .iter()
        .map(|t| (t.turn, t.files))
        .collect();
    assert_eq!(turns, vec![(2, 1)]);
}

/// A sub-agent re-announced (resumed) under the parent it already had did not
/// join anew: its pre-restart call, after the successor's skewed-clock
/// second prompt, is still placed by `c` (turn 2), not by the clock (turn 1).
#[test]
fn a_resumed_childs_pre_restart_call_is_still_placed_by_c() {
    let m = moved();
    let f = &m.f;
    let mut ahead = LogRecord::new(m.succ.clone(), prompt(&m.succ, "two"));
    ahead.ts = u64::MAX / 2;
    f.store.append(&m.succ, &ahead).unwrap();
    log(f, &m.child, exec(&m.child, 2));
    f.change(&m.child, "a.txt", Some(b"x"));
    log(f, &m.child, started(&m.child, Some(&m.succ), None));
    let turns: Vec<u32> = f
        .backups
        .turns(&m.succ)
        .unwrap()
        .iter()
        .map(|t| t.turn)
        .collect();
    assert_eq!(turns, vec![2]);
}

/// A revert reads only the files of the sessions that wrote the target's
/// changes: the predecessor's file, broken inside, does not fail the
/// successor's revert.
#[test]
fn a_revert_reads_only_its_own_writers_files() {
    let m = moved();
    let f = &m.f;
    log(f, &m.child, exec(&m.child, 2));
    f.change(&m.child, "a.txt", Some(b"x"));
    let path = f.store.session_file(&m.pred).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let (head, tail) = text.split_once('\n').unwrap();
    std::fs::write(&path, format!("{head}\nnot json\n{tail}")).unwrap();
    assert!(f.store.read(&m.pred).is_err(), "pred's file is broken");
    let report = f.backups.revert(&m.succ, Some(0)).unwrap();
    assert_eq!(report.restored, vec!["a.txt"]);
}
