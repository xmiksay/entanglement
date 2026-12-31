use super::*;
use entanglement_core::InMsg;
use entanglement_runtime::session_store::LogPayload;

fn sid(s: &str) -> SessionId {
    SessionId::new(s)
}

fn setup() -> (tempfile::TempDir, Layout) {
    let temp = tempfile::tempdir().unwrap();
    let layout = Layout::new(temp.path());
    (temp, layout)
}

fn start<'a>(
    session: &'a SessionId,
    parent: Option<&'a SessionId>,
    predecessor: Option<&'a SessionId>,
    root: bool,
) -> Start<'a> {
    Start {
        session,
        parent,
        predecessor,
        root,
    }
}

fn prompt(s: &str, text: &str) -> LogRecord {
    LogRecord::new(
        sid(s),
        LogPayload::In(InMsg::prompt(sid(s), text.to_string())),
    )
}

/// A session file on disk in conversation `conv`.
fn on_disk(layout: &Layout, conv: &str, session: &str) {
    layout.create_conv_dir(&sid(conv)).unwrap();
    std::fs::write(layout.session_file(&sid(conv), &sid(session)).unwrap(), "").unwrap();
}

#[test]
fn rule_1_a_resumed_session_goes_back_to_its_conversation() {
    let (_t, layout) = setup();
    on_disk(&layout, "c1", "k");
    let mut loc = Locator::default();
    let (k, other) = (sid("k"), sid("elsewhere"));
    // Its start names a parent elsewhere; the file on disk wins.
    let p = loc
        .place(&layout, &start(&k, Some(&other), None, false), &other)
        .unwrap();
    assert_eq!(
        p,
        Placement {
            conv: sid("c1"),
            new: false,
            warning: None
        }
    );
    assert_eq!(loc.known(&k), Some(&sid("c1")));
}

#[test]
fn rule_2_a_sub_agent_joins_its_parent_else_the_tap_root() {
    let (_t, layout) = setup();
    let mut loc = Locator::default();
    let (r, k, j) = (sid("r"), sid("k"), sid("j"));
    loc.place(&layout, &start(&r, None, None, true), &r)
        .unwrap();
    let p = loc
        .place(&layout, &start(&k, Some(&r), None, false), &r)
        .unwrap();
    assert_eq!((p.conv, p.new), (sid("r"), false));
    // Its parent is unknown: the tap root's conversation.
    let ghost = sid("ghost");
    let p = loc
        .place(&layout, &start(&j, Some(&ghost), None, false), &k)
        .unwrap();
    assert_eq!(p.conv, sid("r"));
    assert!(p.warning.is_none());
}

#[test]
fn rule_2_resolves_a_parent_from_disk_after_a_restart() {
    let (_t, layout) = setup();
    on_disk(&layout, "c1", "r2");
    let mut loc = Locator::default();
    let (k, r2) = (sid("k"), sid("r2"));
    let p = loc
        .place(&layout, &start(&k, Some(&r2), None, false), &r2)
        .unwrap();
    assert_eq!(p.conv, sid("c1"));
    assert_eq!(loc.known(&r2), Some(&sid("c1")), "the disk hit is cached");
}

#[test]
fn rule_3_a_compaction_successor_keeps_the_conversation() {
    let (_t, layout) = setup();
    let mut loc = Locator::default();
    let (r1, r2, r3) = (sid("r1"), sid("r2"), sid("r3"));
    loc.place(&layout, &start(&r1, None, None, true), &r1)
        .unwrap();
    let p = loc
        .place(&layout, &start(&r2, None, Some(&r1), true), &r2)
        .unwrap();
    assert_eq!((p.conv.clone(), p.new), (sid("r1"), false));
    let p = loc
        .place(&layout, &start(&r3, None, Some(&r2), true), &r3)
        .unwrap();
    assert_eq!(p.conv, sid("r1"), "a chain of successors stays in one");
}

#[test]
fn rule_4_a_fresh_root_opens_a_conversation_named_after_it() {
    let (_t, layout) = setup();
    let mut loc = Locator::default();
    let f = sid("fork");
    let p = loc
        .place(&layout, &start(&f, None, None, true), &f)
        .unwrap();
    assert_eq!(
        p,
        Placement {
            conv: sid("fork"),
            new: true,
            warning: None
        }
    );
}

#[test]
fn rule_5_an_unresolvable_start_opens_its_own_with_a_warning() {
    let (_t, layout) = setup();
    let mut loc = Locator::default();
    let (r2, gone) = (sid("r2"), sid("gone"));
    let p = loc
        .place(&layout, &start(&r2, None, Some(&gone), true), &r2)
        .unwrap();
    assert_eq!((p.conv, p.new), (sid("r2"), true));
    assert!(p.warning.unwrap().contains("gone"));

    let (k, tap_root) = (sid("k"), sid("tap-root"));
    let p = loc
        .place(&layout, &start(&k, Some(&gone), None, false), &tap_root)
        .unwrap();
    assert_eq!(p.conv, sid("k"));
    assert!(p.warning.is_some());
}

#[test]
fn resolve_reads_memory_then_disk() {
    let (_t, layout) = setup();
    let mut loc = Locator::default();
    assert_eq!(loc.resolve(&layout, &sid("s")).unwrap(), None);
    on_disk(&layout, "c", "s");
    // The miss is cached: a file another process wrote is not seen...
    assert_eq!(loc.resolve(&layout, &sid("s")).unwrap(), None);
    // ...until the resume path forgets it.
    loc.forget(&sid("s"));
    assert_eq!(loc.resolve(&layout, &sid("s")).unwrap(), Some(sid("c")));
    // Cached: still answered after the file goes.
    std::fs::remove_dir_all(layout.conv_dir(&sid("c")).unwrap()).unwrap();
    assert_eq!(loc.resolve(&layout, &sid("s")).unwrap(), Some(sid("c")));
    loc.forget(&sid("s"));
    assert_eq!(loc.resolve(&layout, &sid("s")).unwrap(), None);
}

#[test]
fn placing_a_session_clears_its_cached_miss() {
    let (_t, layout) = setup();
    let mut loc = Locator::default();
    let r = sid("r");
    assert_eq!(loc.resolve(&layout, &r).unwrap(), None);
    loc.place(&layout, &start(&r, None, None, true), &r)
        .unwrap();
    assert_eq!(loc.resolve(&layout, &r).unwrap(), Some(sid("r")));
}

/// What the sink needs to keep a drop visible: the placed session's rows
/// that survived, and how many were dropped ahead of them (its `Gap`).
#[test]
fn take_held_reports_the_rows_dropped_ahead_of_the_survivors() {
    let mut loc = Locator::default();
    let (s, t) = (sid("s"), sid("t"));
    for i in 0..3 {
        loc.hold(&s, prompt("s", &i.to_string()));
    }
    for i in 3..HELD_CAP + 2 {
        loc.hold(&t, prompt("t", &i.to_string()));
    }
    // Two rows past the cap: the two oldest, both `s`'s.
    let held = loc.take_held(&s);
    assert_eq!(held.dropped, 2);
    assert_eq!(held.records.len(), 1, "the newest of s survives");
    let t_held = loc.take_held(&t);
    assert_eq!((t_held.dropped, t_held.records.len()), (0, HELD_CAP - 1));
}

#[test]
fn held_rows_come_back_in_order() {
    let mut loc = Locator::default();
    let s = sid("s");
    assert!(!loc.holds(&s));
    loc.hold(&s, prompt("s", "a"));
    loc.hold(&sid("t"), prompt("t", "x"));
    loc.hold(&s, prompt("s", "b"));
    assert!(loc.holds(&s));
    let held = loc.take_held(&s);
    let texts: Vec<_> = held
        .records
        .iter()
        .map(|r| match &r.payload {
            LogPayload::In(InMsg::Prompt { content, .. }) => {
                entanglement_core::content_text(content)
            }
            _ => panic!("prompt"),
        })
        .collect();
    assert_eq!(texts, ["a", "b"]);
    assert_eq!(held.dropped, 0);
    assert!(!loc.holds(&s));
    assert_eq!(loc.drain_held().len(), 1, "t is still held");
    assert!(!loc.holds(&sid("t")));
}

#[test]
fn past_the_cap_the_oldest_row_is_dropped_and_counted() {
    let mut loc = Locator::default();
    let (old, new) = (sid("old"), sid("new"));
    assert_eq!(loc.hold(&old, prompt("old", "0")), None);
    for i in 1..HELD_CAP {
        assert_eq!(loc.hold(&new, prompt("new", &i.to_string())), None);
    }
    assert_eq!(loc.hold(&new, prompt("new", "last")), Some(old.clone()));
    let held = loc.take_held(&old);
    assert!(held.records.is_empty());
    assert_eq!(held.dropped, 1);
    assert_eq!(loc.take_held(&new).records.len(), HELD_CAP);
}

/// A session whose parent (or predecessor) this process placed joins that
/// conversation straight from memory — no scan of the conversation dirs, so
/// even a same-named file elsewhere (a hand-made one) does not divert it.
#[test]
fn a_start_under_a_placed_session_skips_the_disk_lookup() {
    let (_t, layout) = setup();
    let mut loc = Locator::default();
    let (p, k, s) = (sid("p"), sid("k"), sid("s"));
    loc.place(&layout, &start(&p, None, None, true), &p)
        .unwrap();
    on_disk(&layout, "elsewhere", "k");
    on_disk(&layout, "elsewhere", "s");
    let kid = loc
        .place(&layout, &start(&k, Some(&p), None, false), &p)
        .unwrap();
    assert_eq!(kid.conv, p);
    let succ = loc
        .place(&layout, &start(&s, None, Some(&p), true), &s)
        .unwrap();
    assert_eq!(succ.conv, p);
}
