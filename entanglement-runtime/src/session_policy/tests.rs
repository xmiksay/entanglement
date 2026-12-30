use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use entanglement_core::{EngineConfig, Holly, OutEvent};

use super::*;
use crate::mcp::McpServerConfig;
use crate::skills::SkillMeta;

fn skills(name: &str) -> Arc<SkillRegistry> {
    let mut reg = SkillRegistry::default();
    reg.insert(SkillMeta::new(name, "d", "body"));
    Arc::new(reg)
}

fn server(url: &str) -> McpServerConfig {
    serde_yaml::from_str(&format!("url: {url}")).expect("a url-only server parses")
}

fn scope(servers: &[&str]) -> McpScope {
    McpScope {
        key: "k".into(),
        servers: servers
            .iter()
            .map(|s| (s.to_string(), server(&format!("http://{s}/mcp"))))
            .collect(),
        token_store: None,
    }
}

#[test]
fn equal_policies_share_a_fingerprint_and_every_part_moves_it() {
    let base = || SessionPolicy {
        skills: Some(skills("a")),
        mcp: Some(scope(&["kb", "gh"])),
        ..SessionPolicy::default()
    };
    let print = base().fingerprint();
    assert_eq!(print, base().fingerprint(), "stable across builds of it");
    assert_eq!(print.len(), 64, "a hex SHA-256");
    assert_ne!(print, SessionPolicy::default().fingerprint());
    let changed = [
        SessionPolicy {
            skills: Some(skills("b")),
            ..base()
        },
        SessionPolicy {
            mcp: Some(scope(&["kb"])),
            ..base()
        },
        SessionPolicy {
            script_libraries: vec![ScriptLibrary {
                name: "kb".into(),
                source: "pub fn f() {}".into(),
            }],
            ..base()
        },
        SessionPolicy {
            skill_sets: vec!["crm".into()],
            ..base()
        },
        SessionPolicy {
            script_limits: Some(ScriptLimits::default()),
            ..base()
        },
    ];
    for policy in changed {
        assert_ne!(policy.fingerprint(), print);
    }
}

#[test]
fn the_fingerprint_never_carries_a_secret() {
    let mut cfg = server("http://kb/mcp?token=hunter2");
    cfg.headers
        .insert("Authorization".into(), "Bearer hunter2".into());
    let policy = SessionPolicy {
        mcp: Some(McpScope {
            servers: HashMap::from([("kb".to_string(), cfg)]),
            ..scope(&[])
        }),
        ..SessionPolicy::default()
    };
    assert!(!policy.fingerprint().contains("hunter2"));
}

#[test]
fn the_parts_policy_asks_each_setter_for_its_part() {
    let resolve = from_parts(
        Some(Arc::new(|s: &SessionId| {
            (s.to_string() == "a:1").then(|| skills("a"))
        })),
        Some(Arc::new(|_: &SessionId| Some(scope(&["kb"])))),
    );
    let ctx = |id: &str| PolicyContext {
        session: SessionId::new(id),
        parent: None,
        agent: "general".into(),
        model: None,
    };
    let a = resolve(&ctx("a:1"));
    assert!(a.skills.is_some_and(|r| r.get("a").is_some()));
    assert!(a.mcp.is_some_and(|s| s.servers.contains_key("kb")));
    assert!(resolve(&ctx("b:1")).skills.is_none());
    assert!(from_parts(None, None)(&ctx("a:1")).mcp.is_none());
}

/// A store bound to a fresh engine whose resolver counts its calls and
/// answers each session with the current `limits` value.
fn bound(limits: Arc<Mutex<usize>>) -> (Holly, SessionPolicies, Arc<AtomicUsize>) {
    let holly = Holly::spawn(EngineConfig::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let policies = SessionPolicies::default();
    policies.bind(
        holly.clone(),
        Arc::new(move |_: &PolicyContext| {
            counted.fetch_add(1, Ordering::SeqCst);
            SessionPolicy {
                script_limits: Some(ScriptLimits {
                    instructions: *limits.lock().unwrap(),
                    ..ScriptLimits::default()
                }),
                ..SessionPolicy::default()
            }
        }),
        ScriptLimits::default(),
    );
    (holly, policies, calls)
}

fn started(id: &str) -> OutEvent {
    OutEvent::SessionStarted {
        session: SessionId::new(id),
        parent: None,
        predecessor: None,
        agent: "general".into(),
        model: None,
        root: true,
        ts: 0,
        user: None,
    }
}

#[tokio::test]
async fn a_start_resolves_once_and_every_read_shares_it() {
    let (_holly, policies, calls) = bound(Arc::new(Mutex::new(7)));
    let sid = SessionId::new("t:1");
    policies.fold(&started("t:1"));
    policies.fold(&started("t:1"));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a re-emitted start keeps it"
    );
    assert!(Arc::ptr_eq(
        &policies.snapshot(&sid),
        &policies.snapshot(&sid)
    ));
    assert_eq!(policies.script_limits(&sid).instructions, 7);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    policies.fold(&OutEvent::SessionEnded {
        session: sid.clone(),
        ts: 0,
    });
    assert!(
        !policies.refresh(&sid),
        "an ended session has nothing to refresh"
    );
}

#[tokio::test]
async fn an_unchanged_refresh_is_silent_and_a_changed_one_is_reported() {
    let limits = Arc::new(Mutex::new(7));
    let (holly, policies, _) = bound(limits.clone());
    policies.fold(&started("t:1"));
    policies.fold(&started("u:1"));
    let sid = SessionId::new("t:1");
    let before = policies.snapshot(&sid).fingerprint.clone();
    assert!(!policies.refresh(&sid));
    *limits.lock().unwrap() = 9;
    assert_eq!(
        policies.script_limits(&sid).instructions,
        7,
        "until refreshed"
    );
    assert_eq!(
        policies.refresh_tenant("t:"),
        1,
        "only the tenant's session"
    );
    assert_eq!(policies.script_limits(&sid).instructions, 9);
    assert_ne!(policies.snapshot(&sid).fingerprint, before);
    let other = SessionId::new("u:1");
    assert_eq!(policies.script_limits(&other).instructions, 7);
    assert_eq!(policies.refresh_all(), 1, "t:1 is current already");
    // None of these sessions is live in `holly`, so nothing was emitted.
    let mut events = holly.subscribe();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), events.recv())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_unbound_store_reads_the_empty_policy() {
    let policies = SessionPolicies::default();
    let sid = SessionId::new("t:1");
    assert!(policies.snapshot(&sid).policy.mcp.is_none());
    assert_eq!(policies.script_limits(&sid), ScriptLimits::default());
    assert!(!policies.refresh(&sid));
}
