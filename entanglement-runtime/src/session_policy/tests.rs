use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, RwLock};
use std::time::Duration;

use entanglement_core::{AgentCatalog, EngineConfig, Holly, InMsg, OutEvent};

use super::store::Bound;
use super::*;
use crate::mcp::{InMemoryTokenStore, McpServerConfig};
use crate::skills::SkillMeta;

const KEY: &[u8] = b"test key";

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

/// RFC 4231 test cases 2 and 6 (a key longer than the block): the HMAC
/// is the standard one.
#[test]
fn the_hmac_matches_the_rfc_4231_vectors() {
    let mac = |key: &[u8], data: &[u8]| {
        let mut mac = fingerprint::Hmac::new(key);
        mac.update(data);
        mac.hex()
    };
    assert_eq!(
        mac(b"Jefe", b"what do ya want for nothing?"),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    assert_eq!(
        mac(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        ),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
}

/// A list's boundary is part of the encoding: moving an item from one list
/// to the next changes the digest.
#[test]
fn list_boundaries_are_encoded() {
    let sets = |sets: &[&str], libs: usize| SessionPolicy {
        binding_sets: Some(sets.iter().map(|s| s.to_string()).collect()),
        script_libraries: (0..libs).map(|_| ScriptLibrary::new("x", "x")).collect(),
        ..SessionPolicy::default()
    };
    assert_ne!(
        sets(&["a", "b"], 0).fingerprint(KEY),
        sets(&["a"], 0).fingerprint(KEY)
    );
    assert_ne!(
        sets(&[], 1).fingerprint(KEY),
        sets(&["x", "x"], 0).fingerprint(KEY)
    );
}

#[test]
fn equal_policies_share_a_fingerprint_and_every_part_moves_it() {
    let base = || SessionPolicy {
        skills: Some(skills("a")),
        mcp: Some(Arc::new(scope(&["kb", "gh"]))),
        ..SessionPolicy::default()
    };
    let print = base().fingerprint(KEY);
    assert_eq!(print, base().fingerprint(KEY), "stable across builds of it");
    assert_eq!(print.len(), 64, "a hex HMAC-SHA256");
    assert_ne!(print, SessionPolicy::default().fingerprint(KEY));
    let limits = |wall| ScriptLimits {
        wall_clock: wall,
        ..ScriptLimits::default()
    };
    let changed = [
        SessionPolicy {
            skills: Some(skills("b")),
            ..base()
        },
        SessionPolicy {
            mcp: Some(Arc::new(scope(&["kb"]))),
            ..base()
        },
        SessionPolicy {
            script_libraries: vec![ScriptLibrary::new("kb", "pub fn f() {}")],
            ..base()
        },
        SessionPolicy {
            script_libraries: vec![
                ScriptLibrary::new("kb", "pub fn f() {}").with_description("KB helpers")
            ],
            ..base()
        },
        SessionPolicy {
            binding_sets: Some(vec!["crm".into()]),
            ..base()
        },
        SessionPolicy {
            script_limits: Some(limits(None)),
            ..base()
        },
        SessionPolicy {
            script_limits: Some(limits(Some(Duration::from_millis(1500)))),
            ..base()
        },
    ];
    let prints: Vec<String> = changed.iter().map(|p| p.fingerprint(KEY)).collect();
    for (i, p) in prints.iter().enumerate() {
        assert_ne!(*p, print);
        assert!(prints[i + 1..].iter().all(|q| q != p), "part {i} collides");
    }
}

/// A store with a stable `identity()` is counted by it, not its address:
/// a fresh instance of the same store (a restart) keeps the fingerprint,
/// another store moves it.
#[test]
fn a_named_token_store_counts_by_its_identity() {
    struct Named(&'static str);
    impl entanglement_core::TokenStore for Named {
        fn identity(&self) -> Option<String> {
            Some(self.0.to_string())
        }
        fn load(&self, _: &str) -> anyhow::Result<Option<entanglement_core::StoredAuth>> {
            Ok(None)
        }
        fn save(&self, _: &str, _: &entanglement_core::StoredAuth) -> anyhow::Result<()> {
            Ok(())
        }
        fn delete(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }
    let with_store = |store: Option<Arc<dyn entanglement_core::TokenStore>>| {
        SessionPolicy {
            mcp: Some(Arc::new(McpScope {
                token_store: store,
                ..scope(&["kb"])
            })),
            ..SessionPolicy::default()
        }
        .fingerprint(KEY)
    };
    let named = |name| Some(Arc::new(Named(name)) as Arc<dyn entanglement_core::TokenStore>);
    // Both alive at once: two addresses, one identity.
    let (a1, a2) = (named("a"), named("a"));
    assert_eq!(with_store(a1.clone()), with_store(a2.clone()));
    assert_ne!(with_store(named("a")), with_store(named("b")));
    assert_ne!(with_store(named("a")), with_store(None));
    // An unnamed store counts by address, so it never passes for a named one.
    let unnamed: Arc<dyn entanglement_core::TokenStore> = Arc::new(InMemoryTokenStore::default());
    assert_ne!(with_store(named("a")), with_store(Some(unnamed)));
}

#[test]
fn the_digest_is_keyed_and_follows_a_swapped_token_store() {
    let mut cfg = server("http://kb/mcp");
    cfg.headers
        .insert("Authorization".into(), "Bearer weak".into());
    let with_store = |store: Arc<InMemoryTokenStore>| SessionPolicy {
        mcp: Some(Arc::new(McpScope {
            servers: HashMap::from([("kb".to_string(), cfg.clone())]),
            token_store: Some(store),
            ..scope(&[])
        })),
        ..SessionPolicy::default()
    };
    let store = Arc::new(InMemoryTokenStore::default());
    let policy = with_store(store.clone());
    // Without the key, a guess at the header cannot be checked offline.
    assert_ne!(
        policy.fingerprint(b"engine a"),
        policy.fingerprint(b"engine b")
    );
    assert_eq!(
        policy.fingerprint(KEY),
        with_store(store).fingerprint(KEY),
        "the same store keeps it"
    );
    assert_ne!(
        policy.fingerprint(KEY),
        with_store(Arc::default()).fingerprint(KEY),
        "a swapped store changes it"
    );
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
        provider: None,
        model: None,
    };
    let a = resolve(&ctx("a:1"));
    assert!(a.skills.is_some_and(|r| r.get("a").is_some()));
    assert!(a.mcp.is_some_and(|s| s.servers.contains_key("kb")));
    assert!(resolve(&ctx("b:1")).skills.is_none());
    assert!(from_parts(None, None)(&ctx("a:1")).mcp.is_none());
}

/// The resolver's state in these tests: each answer's instruction budget is
/// `version`; `seen` records every context it was asked with.
#[derive(Clone, Default)]
struct Probe {
    version: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<PolicyContext>>>,
    /// When set, the call with this index blocks until released.
    hold: Arc<(Mutex<Option<usize>>, Condvar)>,
}

impl Probe {
    fn resolver(&self) -> SessionPolicyResolver {
        let probe = self.clone();
        Arc::new(move |ctx: &PolicyContext| {
            let call = probe.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let version = probe.version.load(Ordering::SeqCst);
            probe.seen.lock().unwrap().push(ctx.clone());
            let (held, released) = &*probe.hold;
            let mut held = held.lock().unwrap();
            while *held == Some(call) {
                held = released.wait(held).unwrap();
            }
            SessionPolicy {
                script_limits: Some(ScriptLimits {
                    instructions: version,
                    ..ScriptLimits::default()
                }),
                ..SessionPolicy::default()
            }
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn release(&self) {
        *self.hold.0.lock().unwrap() = None;
        self.hold.1.notify_all();
    }
}

fn bound(probe: &Probe) -> (Holly, SessionPolicies) {
    let holly = Holly::spawn(EngineConfig::default());
    let policies = SessionPolicies::default();
    policies.bind(Bound {
        holly: holly.clone(),
        resolver: probe.resolver(),
        default_limits: ScriptLimits::default(),
        key: Arc::from(KEY),
        agents: Arc::new(RwLock::new(AgentCatalog::new())),
        default_provider: Some("default-provider".into()),
        default_model: None,
    });
    (holly, policies)
}

/// A session live in `holly`, its start folded into `policies`.
async fn started(holly: &Holly, policies: &SessionPolicies, id: &str) -> SessionId {
    let sid = SessionId::new(id);
    holly.send(InMsg::prompt(sid.clone(), "hi")).await.unwrap();
    for _ in 0..500 {
        if holly.is_live(&sid) {
            policies.fold(&start_event(&sid));
            return sid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{id} never went live");
}

fn start_event(sid: &SessionId) -> OutEvent {
    OutEvent::SessionStarted {
        session: sid.clone(),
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

/// Every `PolicyChanged` broadcast within a short window.
async fn changes(
    events: &mut tokio::sync::broadcast::Receiver<OutEvent>,
) -> Vec<(SessionId, String)> {
    let mut seen = Vec::new();
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(100), events.recv()).await {
        if let OutEvent::PolicyChanged {
            session,
            fingerprint,
            ..
        } = ev
        {
            seen.push((session, fingerprint));
        }
    }
    seen
}

#[tokio::test]
async fn a_session_resolves_once_at_its_first_read_and_a_refresh_only_marks() {
    let probe = Probe::default();
    probe.version.store(7, Ordering::SeqCst);
    let (holly, policies) = bound(&probe);
    let sid = started(&holly, &policies, "t:1").await;
    assert_eq!(probe.calls(), 0, "a start only creates the entry");
    let first = policies.snapshot(&sid);
    policies.fold(&start_event(&sid));
    assert!(
        Arc::ptr_eq(&first, &policies.snapshot(&sid)),
        "a re-emitted start keeps it"
    );
    assert_eq!(probe.calls(), 1);
    assert_eq!(
        probe.seen.lock().unwrap()[0].provider.as_deref(),
        Some("default-provider")
    );

    probe.version.store(9, Ordering::SeqCst);
    assert!(policies.refresh(&sid));
    assert!(policies.refresh(&sid));
    assert_eq!(probe.calls(), 1, "marking never asks the resolver");
    assert_eq!(policies.script_limits(&sid).instructions, 9);
    assert_eq!(policies.script_limits(&sid).instructions, 9);
    assert_eq!(probe.calls(), 2, "two marks, one lazy re-resolve");
    policies.fold(&OutEvent::SessionEnded {
        session: sid.clone(),
        ts: 0,
    });
    assert!(
        !policies.refresh(&sid),
        "an ended session has nothing to mark"
    );
}

#[tokio::test]
async fn a_tenant_refresh_matches_whole_segments_and_idle_sessions_never_ask() {
    let probe = Probe::default();
    let (holly, policies) = bound(&probe);
    let acme = started(&holly, &policies, "acme:1").await;
    started(&holly, &policies, "acme2:1").await;
    started(&holly, &policies, "b:1").await;
    assert_eq!(policies.refresh_tenant("acme").unwrap(), 1, "not acme2:");
    assert_eq!(policies.refresh_tenant("acme:").unwrap(), 1);
    assert_eq!(policies.refresh_all(), 3);
    assert_eq!(probe.calls(), 0, "nobody has run");
    policies.snapshot(&acme);
    assert_eq!(probe.calls(), 1, "only the session that ran");
}

/// A tenant is the first segment only: a narrower prefix would miss the
/// group's sub-agents (they inherit `acme:`), so it is refused, never a
/// silent partial match.
#[tokio::test]
async fn a_tenant_with_an_inner_colon_is_refused() {
    let probe = Probe::default();
    let (holly, policies) = bound(&probe);
    started(&holly, &policies, "acme:team:1").await;
    started(&holly, &policies, "acme:sub").await;
    for narrow in ["acme:team", "acme:team:"] {
        let err = policies.refresh_tenant(narrow).unwrap_err();
        assert!(err.to_string().contains("first segment"), "{err}");
    }
    assert_eq!(policies.refresh_tenant("acme").unwrap(), 2);
    assert_eq!(
        policies.refresh_tenant("").unwrap(),
        0,
        "an empty tenant is `:`"
    );
}

#[tokio::test]
async fn only_a_changed_re_resolve_reports_and_in_order() {
    let probe = Probe::default();
    let (holly, policies) = bound(&probe);
    let sid = started(&holly, &policies, "t:1").await;
    let mut events = holly.subscribe();
    policies.snapshot(&sid);
    policies.refresh(&sid);
    policies.snapshot(&sid);
    assert!(
        changes(&mut events).await.is_empty(),
        "first and unchanged: silent"
    );
    for version in [1, 2] {
        probe.version.store(version, Ordering::SeqCst);
        policies.refresh(&sid);
        policies.snapshot(&sid);
    }
    let seen = changes(&mut events).await;
    let expect = |v| {
        SessionPolicy {
            script_limits: Some(ScriptLimits {
                instructions: v,
                ..ScriptLimits::default()
            }),
            ..SessionPolicy::default()
        }
        .fingerprint(KEY)
    };
    assert_eq!(seen, vec![(sid.clone(), expect(1)), (sid, expect(2))]);
}

#[tokio::test]
async fn concurrent_readers_of_a_stale_snapshot_resolve_it_once() {
    let probe = Probe::default();
    let (holly, policies) = bound(&probe);
    let sid = started(&holly, &policies, "t:1").await;
    policies.snapshot(&sid);
    probe.version.store(5, Ordering::SeqCst);
    *probe.hold.0.lock().unwrap() = Some(2);
    policies.refresh(&sid);
    let readers: Vec<_> = (0..8)
        .map(|_| {
            let (policies, sid) = (policies.clone(), sid.clone());
            std::thread::spawn(move || policies.script_limits(&sid).instructions)
        })
        .collect();
    std::thread::sleep(Duration::from_millis(50));
    probe.release();
    for reader in readers {
        assert_eq!(reader.join().unwrap(), 5);
    }
    assert_eq!(probe.calls(), 2, "the first resolution and one re-resolve");
}

/// A refresh that lands while the first resolution is in flight is not
/// lost: that answer is stored, but the next read resolves again.
#[tokio::test]
async fn a_refresh_during_the_first_resolution_is_kept() {
    let probe = Probe::default();
    let (holly, policies) = bound(&probe);
    let sid = started(&holly, &policies, "t:1").await;
    probe.version.store(1, Ordering::SeqCst);
    *probe.hold.0.lock().unwrap() = Some(1);
    let first = {
        let (policies, sid) = (policies.clone(), sid.clone());
        std::thread::spawn(move || policies.script_limits(&sid).instructions)
    };
    while probe.calls() < 1 {
        std::thread::sleep(Duration::from_millis(5));
    }
    probe.version.store(2, Ordering::SeqCst);
    assert!(policies.refresh(&sid));
    probe.release();
    assert_eq!(
        first.join().unwrap(),
        1,
        "the read in flight answers as asked"
    );
    assert_eq!(
        policies.script_limits(&sid).instructions,
        2,
        "the mark survived"
    );
    assert_eq!(probe.calls(), 2);
}

#[tokio::test]
async fn a_re_resolve_overtaken_by_a_resume_never_lands() {
    let probe = Probe::default();
    let (holly, policies) = bound(&probe);
    let sid = started(&holly, &policies, "t:1").await;
    policies.snapshot(&sid);
    let mut events = holly.subscribe();
    probe.version.store(1, Ordering::SeqCst);
    *probe.hold.0.lock().unwrap() = Some(2);
    policies.refresh(&sid);
    let slow = {
        let (policies, sid) = (policies.clone(), sid.clone());
        std::thread::spawn(move || policies.snapshot(&sid))
    };
    while probe.calls() < 2 {
        std::thread::sleep(Duration::from_millis(5));
    }
    // Hibernated and resumed while the re-resolve (version 1) is held.
    policies.fold(&OutEvent::SessionHibernated {
        session: sid.clone(),
        ts: 0,
    });
    probe.version.store(2, Ordering::SeqCst);
    policies.fold(&start_event(&sid));
    probe.release();
    slow.join().unwrap();
    assert_eq!(
        policies.script_limits(&sid).instructions,
        2,
        "the newer start wins"
    );
    assert!(
        changes(&mut events).await.is_empty(),
        "the stale answer is not reported"
    );
}

/// A pin or a spawn's model arrives as a `ModelChanged` right after the
/// start: the first resolution already sees it. Later, a context change only
/// waits for the next re-resolve.
#[tokio::test]
async fn the_first_resolution_sees_the_binding_that_follows_the_start() {
    let probe = Probe::default();
    let (holly, policies) = bound(&probe);
    let sid = started(&holly, &policies, "t:1").await;
    policies.fold(&OutEvent::ModelChanged {
        session: sid.clone(),
        provider: "acme".into(),
        model: "m1".into(),
        context_window: None,
    });
    policies.snapshot(&sid);
    let first = probe.seen.lock().unwrap()[0].clone();
    assert_eq!(first.provider.as_deref(), Some("acme"));
    assert_eq!(first.model.as_deref(), Some("m1"));

    policies.fold(&OutEvent::ParentChanged {
        session: sid.clone(),
        parent: SessionId::new("t:p"),
    });
    policies.fold(&OutEvent::AgentChanged {
        session: sid.clone(),
        agent: "debug".into(),
    });
    assert_eq!(probe.calls(), 1, "a context change never re-resolves");
    policies.refresh(&sid);
    policies.snapshot(&sid);
    let last = probe.seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last.parent, Some(SessionId::new("t:p")));
    assert_eq!(last.agent, "debug");
}

#[tokio::test]
async fn a_resume_reports_a_policy_that_changed_while_it_slept() {
    let probe = Probe::default();
    let (holly, policies) = bound(&probe);
    let sid = SessionId::new("t:1");
    let logged = |fingerprint: &str| {
        vec![
            (
                None,
                OutEvent::ModelChanged {
                    session: sid.clone(),
                    provider: "acme".into(),
                    model: "m1".into(),
                    context_window: None,
                },
            ),
            (
                None,
                OutEvent::PolicyChanged {
                    session: sid.clone(),
                    seq: 3,
                    fingerprint: fingerprint.into(),
                },
            ),
        ]
    };
    let mut events = holly.subscribe();
    policies.learn_resume(&sid, &logged("an older one"), false);
    started(&holly, &policies, "t:1").await;
    let current = policies_fingerprint(&policies, &sid);
    let seen = changes(&mut events).await;
    assert_eq!(seen, vec![(sid.clone(), current.clone())]);
    assert_eq!(
        probe.seen.lock().unwrap()[0].provider.as_deref(),
        Some("acme")
    );

    // The same fingerprint as logged: nothing to report.
    policies.fold(&OutEvent::SessionHibernated {
        session: sid.clone(),
        ts: 0,
    });
    policies.learn_resume(&sid, &logged(&current), false);
    policies.fold(&start_event(&sid));
    policies.snapshot(&sid);
    assert!(changes(&mut events).await.is_empty());
}

/// A hint whose resume never started is dropped with the session's end,
/// never applied to a later start.
#[tokio::test]
async fn a_resume_hint_never_outlives_its_session() {
    let probe = Probe::default();
    let (holly, policies) = bound(&probe);
    let sid = SessionId::new("t:1");
    let hint = vec![(
        None,
        OutEvent::PolicyChanged {
            session: sid.clone(),
            seq: 3,
            fingerprint: "stale".into(),
        },
    )];
    policies.learn_resume(&sid, &hint, false);
    policies.fold(&OutEvent::SessionEnded {
        session: sid.clone(),
        ts: 0,
    });
    let mut events = holly.subscribe();
    started(&holly, &policies, "t:1").await;
    policies.snapshot(&sid);
    assert!(changes(&mut events).await.is_empty());
}

/// What the session's current resolver answer fingerprints to.
fn policies_fingerprint(policies: &SessionPolicies, sid: &SessionId) -> String {
    policies.snapshot(sid).fingerprint().to_string()
}

#[tokio::test]
async fn an_unbound_store_reads_the_empty_policy() {
    let policies = SessionPolicies::default();
    let sid = SessionId::new("t:1");
    assert!(policies.snapshot(&sid).policy.mcp.is_none());
    assert_eq!(policies.script_limits(&sid), ScriptLimits::default());
    assert!(!policies.refresh(&sid));
}

/// #1025: a copy replays the log root's history as its own, so the root's
/// logged model binding is the copy's starting hint.
#[tokio::test]
async fn a_copy_learns_the_log_roots_hint() {
    let probe = Probe::default();
    let (holly, policies) = bound(&probe);
    let source = SessionId::new("t:src");
    let log = vec![
        (None, start_event(&source)),
        (
            None,
            OutEvent::ModelChanged {
                session: source.clone(),
                provider: "acme".into(),
                model: "m1".into(),
                context_window: None,
            },
        ),
    ];
    let copy = SessionId::new("t:copy");
    policies.learn_resume(&copy, &log, true);
    started(&holly, &policies, "t:copy").await;
    policies.snapshot(&copy);
    let seen = probe.seen.lock().unwrap()[0].clone();
    assert_eq!(seen.provider.as_deref(), Some("acme"));
    assert_eq!(seen.model.as_deref(), Some("m1"));
}
