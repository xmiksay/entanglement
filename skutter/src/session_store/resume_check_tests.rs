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
        mode: "build".into(),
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
fn a_removed_agent_root_resumes_as_general() {
    let c = check(&[started("root", None, "gone")]);
    let [f] = c.fallbacks.as_slice() else {
        panic!("{c:?}")
    };
    assert_eq!(
        f.note(),
        "note: session used agent `gone`, which is no longer defined; resuming as `general`"
    );
}

/// The note follows the *last* agent the session named: a `gone` root that
/// switched to `plan` resumes as plan — no fallback, no note.
#[test]
fn a_switch_away_from_a_removed_agent_is_no_fallback() {
    let c = check(&[started("root", None, "gone"), changed("root", "plan")]);
    assert!(c.fallbacks.is_empty(), "{c:?}");
}

/// A switch *to* a removed agent keeps the last known one (replay skips an
/// unknown `AgentChanged`), and that is what the note names.
#[test]
fn a_switch_to_a_removed_agent_resumes_as_the_last_known_one() {
    let c = check(&[
        started("root", None, "site-editor"),
        changed("root", "gone"),
    ]);
    assert_eq!(c.fallbacks[0].resumed_as, "site-editor");
    assert_eq!(c.fallbacks[0].missing, "gone");
}

/// A child is named in its note, and a child resume won't rebuild (closed or
/// hibernated) gets none.
#[test]
fn children_are_named_and_only_live_ones_count() {
    let c = check(&[
        started("root", None, "site-editor"),
        started("kid", Some("root"), "gone"),
        started("ended", Some("root"), "gone"),
        out(OutEvent::SessionEnded {
            session: SessionId::new("ended"),
            ts: 0,
        }),
    ]);
    let notes: Vec<String> = c.fallbacks.iter().map(|f| f.note()).collect();
    assert_eq!(
        notes,
        [
            "note: session `kid` used agent `gone`, which is no longer defined; resuming as \
          `general`"
        ]
    );
}

/// An agent the catalog carries is no fallback, whatever its name.
#[test]
fn a_known_agent_is_no_fallback() {
    let c = check_for_resume(&[started("root", None, "build")], |n| n == "build").unwrap();
    assert!(c.fallbacks.is_empty(), "{c:?}");
}

#[test]
fn a_gap_still_refuses() {
    let gap = LogRecord::new(SessionId::new("root"), LogPayload::Gap { dropped: 2 });
    let err = check_for_resume(&[started("root", None, "general"), gap], known).unwrap_err();
    assert!(err.to_string().contains("missing 2 record"), "{err}");
}

fn src() -> String {
    "/x/config.yml".to_string()
}

/// #752: `--mode` beats config `mode:`.
#[test]
fn launch_mode_prefers_the_flag_over_config() {
    let both = LaunchMode::resolve(Some("research".into()), Some("build".into()), src).unwrap();
    assert_eq!(both.mode.as_deref(), Some("research"));
    let config = LaunchMode::resolve(None, Some("build".into()), src).unwrap();
    assert_eq!(config.mode.as_deref(), Some("build"));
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
/// by `resume_with_mode`, so it gets the fallback note like a live one.
#[test]
fn a_revived_child_gets_its_fallback_note() {
    let hibernated = |sid: &str| {
        out(OutEvent::SessionHibernated {
            session: SessionId::new(sid),
            ts: 0,
        })
    };
    let records = [
        started("root", None, "general"),
        started("kid", Some("root"), "gone"),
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
    let fell_back: Vec<&str> = c.fallbacks.iter().map(|f| f.session.0.as_str()).collect();
    assert_eq!(fell_back, ["kid"]);
}

fn successor(sid: &str, predecessor: &str, agent: &str) -> LogRecord {
    out(OutEvent::SessionStarted {
        session: SessionId::new(sid),
        parent: None,
        predecessor: Some(SessionId::new(predecessor)),
        agent: agent.into(),
        mode: "build".into(),
        model: None,
        root: true,
        ts: 0,
        user: None,
    })
}

/// The resumed root is the one no later root succeeds — not the first root
/// a conversation's merged stream lists.
#[test]
fn the_resumed_root_is_the_unsucceeded_one() {
    let records = [
        started("pred", None, "general"),
        successor("succ", "pred", "general"),
    ];
    let succeeded = predecessors(&records);
    assert_eq!(
        resumed_root(&records, &succeeded),
        Some(SessionId::new("succ"))
    );
}

/// A conversation's merged set starts at its compacted-away root: that root
/// is not rebuilt, so it gets no fallback note.
#[test]
fn a_compacted_away_root_is_not_resumed() {
    let records = [
        started("pred", None, "gone"),
        started("kid", Some("pred"), "general"),
        successor("succ", "pred", "gone"),
        out(OutEvent::ParentChanged {
            session: SessionId::new("kid"),
            parent: SessionId::new("succ"),
        }),
    ];
    let c = check(&records);
    let fell_back: Vec<&str> = c.fallbacks.iter().map(|f| f.session.0.as_str()).collect();
    assert_eq!(fell_back, ["succ"]);
}
