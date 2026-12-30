use super::*;

fn out(ev: OutEvent) -> LogRecord {
    LogRecord::new(SessionId::new("root"), LogPayload::Out(ev))
}

fn started(sid: &str, parent: Option<&str>, agent: &str) -> LogRecord {
    out(OutEvent::SessionStarted {
        session: SessionId::new(sid),
        parent: parent.map(SessionId::new),
        predecessor: None,
        agent: agent.to_string(),
        model: None,
        root: parent.is_none(),
        ts: 0,
        user: None,
    })
}

fn changed(sid: &str, agent: &str) -> LogRecord {
    out(OutEvent::AgentChanged {
        session: SessionId::new(sid),
        agent: agent.to_string(),
    })
}

/// The current built-in roster plus one embedder agent.
fn known(name: &str) -> bool {
    matches!(name, "general" | "plan" | "debug" | "site-editor")
}

fn check(records: &[LogRecord]) -> ResumeCheck {
    check_for_resume(records, known).expect("no gap")
}

#[test]
fn a_retired_build_root_resumes_as_general_in_the_default_mode() {
    let c = check(&[started("root", None, "build")]);
    let [f] = c.fallbacks.as_slice() else {
        panic!("{c:?}")
    };
    assert_eq!(f.forced_mode(false), None, "build was never read-only");
    assert_eq!(
        f.note(false),
        "note: session used retired agent `build`; resuming as `general` (ADR-0215)"
    );
}

#[test]
fn a_read_only_retired_root_is_forced_into_research_unless_mode_is_explicit() {
    let c = check(&[started("root", None, "explore")]);
    let f = &c.fallbacks[0];
    assert_eq!(f.forced_mode(false), Some("research"));
    assert_eq!(
        f.note(false),
        "note: session used retired agent `explore`; resuming as `general` in `research` mode \
         (ADR-0215)"
    );
    assert_eq!(f.forced_mode(true), None, "an explicit --mode wins");
    assert!(!f.note(true).contains("mode"), "{}", f.note(true));
}

/// The note follows the *last* agent the session named: a `build` root that
/// switched to `plan` resumes as plan — no fallback, no note.
#[test]
fn a_switch_away_from_a_retired_agent_is_no_fallback() {
    let c = check(&[started("root", None, "build"), changed("root", "plan")]);
    assert!(c.fallbacks.is_empty(), "{c:?}");
}

/// A switch *to* a retired agent keeps the last known one (replay skips an
/// unknown `AgentChanged`), and that is what the note names.
#[test]
fn a_switch_to_a_retired_agent_resumes_as_the_last_known_one() {
    let c = check(&[
        started("root", None, "site-editor"),
        changed("root", "explore"),
    ]);
    assert_eq!(c.fallbacks[0].resumed_as, "site-editor");
    assert_eq!(c.fallbacks[0].retired, "explore");
}

/// A child is named in its note, and a child resume won't rebuild (closed or
/// hibernated) gets none.
#[test]
fn children_are_named_and_only_live_ones_count() {
    let c = check(&[
        started("root", None, "site-editor"),
        started("kid", Some("root"), "explore"),
        started("gone", Some("root"), "explore"),
        out(OutEvent::SessionEnded {
            session: SessionId::new("gone"),
            ts: 0,
        }),
    ]);
    let notes: Vec<String> = c.fallbacks.iter().map(|f| f.note(false)).collect();
    assert_eq!(
        notes,
        ["note: session `kid` used retired agent `explore`; resuming as `general` in `research` \
          mode (ADR-0215)"]
    );
}

/// A user agent that still carries a retired name is a real agent: no fallback.
#[test]
fn a_user_agent_named_like_a_retired_one_is_no_fallback() {
    let c = check_for_resume(&[started("root", None, "build")], |n| n == "build").unwrap();
    assert!(c.fallbacks.is_empty(), "{c:?}");
}

#[test]
fn a_gap_still_refuses() {
    let gap = LogRecord::new(SessionId::new("root"), LogPayload::Gap { dropped: 2 });
    let err = check_for_resume(&[started("root", None, "general"), gap], known).unwrap_err();
    assert!(err.to_string().contains("missing 2 record"), "{err}");
}

fn mode(sid: &str) -> LogRecord {
    let (session, mode) = (SessionId::new(sid), "plan".to_string());
    out(OutEvent::ModeChanged { session, mode })
}

/// #1027: a resumed session that lost its mode record refuses the log; one
/// from before modes (no `ModeChanged` at all) and an ended child do not.
#[test]
fn a_resumed_session_without_its_mode_refuses() {
    let kid = || started("kid", Some("root"), "general");
    let root = || started("root", None, "general");
    let err = check_for_resume(&[root(), mode("root"), kid()], known).unwrap_err();
    assert!(err.to_string().contains("`kid`'s permission-mode"), "{err}");
    let err = check_for_resume(&[root(), kid(), mode("kid")], known).unwrap_err();
    assert!(
        err.to_string().contains("`root`'s permission-mode"),
        "{err}"
    );

    check(&[root(), mode("root"), kid(), mode("kid")]);
    check(&[root(), kid()]);
    let ended = out(OutEvent::SessionEnded {
        session: SessionId::new("kid"),
        ts: 0,
    });
    check(&[root(), mode("root"), kid(), ended]);
}

/// The synthetic `ModeChanged`s `paired_for_resume` appends, as `(session, mode)`.
fn injected(c: &ResumeCheck, records: &[LogRecord], mode: Option<&str>) -> Vec<(String, String)> {
    let base = super::super::pair_records(records).len();
    c.paired_for_resume(records, false, mode)[base..]
        .iter()
        .map(|(_, ev)| match ev {
            OutEvent::ModeChanged { session, mode } => (session.to_string(), mode.clone()),
            other => panic!("unexpected {other:?}"),
        })
        .collect()
}

/// #757 (ADR-0216): with a forced child, the configured mode rides the replay for every
/// session outside the forced sub-tree, and the forced child's own live
/// descendants stay narrowed with it — no session is left for a cascading
/// `SetMode` to widen.
#[test]
fn a_forced_sub_tree_gets_research_and_the_rest_the_configured_mode() {
    let records = [
        started("root", None, "general"),
        started("kid", Some("root"), "explore"),
        started("grandkid", Some("kid"), "general"),
        started("sibling", Some("root"), "general"),
    ];
    let c = check(&records);
    let pair = |s: &str, m: &str| (s.to_string(), m.to_string());
    assert_eq!(
        injected(&c, &records, Some("build")),
        [
            pair("root", "build"),
            pair("kid", "research"),
            pair("grandkid", "research"),
            pair("sibling", "build"),
        ]
    );
    // No configured mode: the forced sub-tree gets `research`, the rest of a
    // log recording no mode the default it replays under — else core would
    // read its silence as a lost `ModeChanged` (#1027).
    assert_eq!(
        injected(&c, &records, None),
        [
            pair("root", "build"),
            pair("kid", "research"),
            pair("grandkid", "research"),
            pair("sibling", "build"),
        ]
    );
    // A session whose log records its mode keeps it.
    let mut moded = records.to_vec();
    moded.extend(["root", "kid", "grandkid", "sibling"].map(mode));
    let c = check(&moded);
    let got = injected(&c, &moded, None);
    assert!(!got.iter().any(|(s, _)| s == "root"), "{got:?}");
    // Nothing forced: nothing injected, the head's `SetMode` cascades as usual.
    let records = [started("root", None, "general")];
    assert!(injected(&check(&records), &records, Some("build")).is_empty());
}

fn src() -> String {
    "/x/config.yml".to_string()
}

/// #752: `--mode` beats config `mode:` and alone marks the choice explicit.
#[test]
fn launch_mode_prefers_the_flag_over_config() {
    let both = LaunchMode::resolve(Some("research".into()), Some("build".into()), src).unwrap();
    assert_eq!(both.mode.as_deref(), Some("research"));
    assert!(both.explicit);
    let config = LaunchMode::resolve(None, Some("build".into()), src).unwrap();
    assert_eq!(config.mode.as_deref(), Some("build"));
    assert!(!config.explicit);
    assert_eq!(
        LaunchMode::resolve(None, None, src).unwrap(),
        LaunchMode::default()
    );
}

/// ADR-0218: a typo'd mode stops the launch instead of falling open.
#[test]
fn launch_mode_rejects_an_unknown_name_from_either_source() {
    let flag = LaunchMode::resolve(Some("reserch".into()), None, src).unwrap_err();
    assert!(
        format!("{flag}").contains("`reserch` from --mode"),
        "{flag}"
    );
    // A bad config value fails even when the flag would have out-ranked it.
    let config = LaunchMode::resolve(Some("plan".into()), Some("bild".into()), src).unwrap_err();
    let config = format!("{config}");
    assert!(
        config.contains("(/x/config.yml) — fix or remove it"),
        "{config}"
    );
}

/// ADR-0247 (review F3): a child the root's hibernate put down is rebuilt
/// by `resume_with_mode`, so it gets the fallback note and the forced
/// `research` mode like a live one.
#[test]
fn a_revived_child_gets_its_fallback_and_forced_mode() {
    let hibernated = |sid: &str| {
        out(OutEvent::SessionHibernated {
            session: SessionId::new(sid),
            ts: 0,
        })
    };
    let records = [
        started("root", None, "general"),
        started("kid", Some("root"), "explore"),
        LogRecord::new(
            SessionId::new("root"),
            LogPayload::In(InMsg::HibernateSession {
                session: SessionId::new("root"),
            }),
        ),
        hibernated("kid"),
        hibernated("root"),
    ];
    let c = check(&records);
    let notes: Vec<String> = c.fallbacks.iter().map(|f| f.note(false)).collect();
    assert_eq!(
        notes,
        ["note: session `kid` used retired agent `explore`; resuming as `general` in `research` \
          mode (ADR-0215)"]
    );
    let modes = injected(&c, &records, None);
    assert!(
        modes.contains(&("kid".to_string(), "research".to_string())),
        "{modes:?}"
    );
}

/// The resumed root is the one no later root succeeds — not the first root
/// a tree with a compaction predecessor's records lists.
#[test]
fn the_resumed_root_is_the_unsucceeded_one() {
    let succ = out(OutEvent::SessionStarted {
        session: SessionId::new("succ"),
        parent: None,
        predecessor: Some(SessionId::new("pred")),
        agent: "general".into(),
        model: None,
        root: true,
        ts: 0,
        user: None,
    });
    let records = [started("pred", None, "general"), succ];
    assert_eq!(resumed_root(&records), Some(SessionId::new("succ")));
}
