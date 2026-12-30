//! #1045 (absorbing #1043): per-session script limits chosen by the policy,
//! with the builder's `script_limits` as the engine default; one resolver
//! call per session start shared by every consumer; a tenant-wide refresh
//! that re-resolves only that tenant's sessions.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use entanglement_core::SessionId;
use entanglement_runtime::script::ScriptLimits;
use entanglement_runtime::session_policy::{PolicyContext, SessionPolicy, SessionPolicyResolver};
use entanglement_runtime::skills::{SkillMeta, SkillRegistry};
use entanglement_runtime::Engine;
use serde_json::json;

use crate::session_policy::{changes_within, engine, output, turn, Recorded, Scripted, Step};

/// About 100k loop iterations: over a 50k-instruction budget, well under
/// the 10M default.
const COUNT: &str = "let i = 0; while i < 100000 { i += 1; } i";

fn script(id: &'static str, source: &str, timeout: u64) -> Step {
    (
        id,
        "script",
        json!({"script": source, "timeout": timeout}).to_string(),
    )
}

/// One turn's output of call `id`.
async fn one(engine: &Engine, sid: &SessionId, prompt: &str, id: &str) -> (String, bool) {
    let outs = turn(engine, sid, prompt).await;
    let (out, is_error) = output(&outs, id);
    (out.to_string(), is_error)
}

#[tokio::test]
async fn each_session_runs_under_its_own_limits_or_the_engine_default() {
    let tight = Arc::new(Mutex::new(Some(ScriptLimits {
        instructions: 50_000,
        ..ScriptLimits::default()
    })));
    let agents = Arc::new(Mutex::new(Vec::new()));
    let policy: SessionPolicyResolver = {
        let (tight, agents) = (tight.clone(), agents.clone());
        Arc::new(move |ctx: &PolicyContext| {
            agents.lock().unwrap().push(ctx.agent.clone());
            let id = ctx.session.to_string();
            let script_limits = if id.starts_with("small:") {
                *tight.lock().unwrap()
            } else if id.starts_with("slow:") {
                Some(ScriptLimits {
                    wall_clock: Some(Duration::from_secs(1)),
                    ..ScriptLimits::default()
                })
            } else {
                None
            };
            SessionPolicy {
                script_limits,
                ..SessionPolicy::default()
            }
        })
    };
    let sleep = "time::sleep(time::Duration::from_secs(3)).await; 1";
    let scripted = Scripted::new(vec![
        ("count", vec![script("c", COUNT, 10)]),
        ("sleep", vec![script("s", sleep, 10)]),
    ]);
    let engine = engine(scripted, policy, Recorded::default(), None);

    let small = SessionId::new("small:1");
    let (out, is_error) = one(&engine, &small, "count", "c").await;
    assert!(
        is_error && out.contains("instruction budget (50000 instructions)"),
        "{out}"
    );
    let (out, is_error) = one(&engine, &SessionId::new("big:1"), "count", "c").await;
    assert!(
        !is_error && out.contains("100000"),
        "the engine default: {out}"
    );
    let (out, is_error) = one(&engine, &SessionId::new("slow:1"), "sleep", "s").await;
    assert!(
        is_error && out.contains("exceeded the 1s time limit"),
        "a lower wall-clock ceiling: {out}"
    );
    assert!(agents.lock().unwrap().iter().all(|a| a == "general"));

    // The next launch runs under a refreshed policy's limits.
    *tight.lock().unwrap() = None;
    assert!(engine.policies().refresh(&small));
    let (out, is_error) = one(&engine, &small, "count", "c").await;
    assert!(!is_error && out.contains("100000"), "{out}");
    engine.shutdown().await;
}

fn skills(name: &str) -> Arc<SkillRegistry> {
    let mut reg = SkillRegistry::default();
    reg.insert(SkillMeta::new(name, format!("{name} skill"), "body"));
    Arc::new(reg)
}

#[tokio::test]
async fn one_resolution_per_start_and_a_tenant_refresh_reaches_only_its_sessions() {
    let calls = Arc::new(AtomicUsize::new(0));
    let version = Arc::new(Mutex::new("v1"));
    let policy: SessionPolicyResolver = {
        let (calls, version) = (calls.clone(), version.clone());
        Arc::new(move |_: &PolicyContext| {
            calls.fetch_add(1, Ordering::SeqCst);
            SessionPolicy {
                skills: Some(skills(*version.lock().unwrap())),
                ..SessionPolicy::default()
            }
        })
    };
    // Every consumer of one round reads the same snapshot: skills listed,
    // a skill loaded and a script run, three reads, one resolution.
    let steps = vec![
        ("l", "list_skills", "{}".to_string()),
        ("k", "load_skill", json!({"skill_name": "v1"}).to_string()),
        script("s", "1", 5),
    ];
    let scripted = Scripted::new(vec![
        ("go", steps),
        ("list", vec![("l", "list_skills", "{}".into())]),
    ]);
    let engine = engine(scripted, policy, Recorded::default(), None);
    let ids = ["a:1", "a:2", "b:1"].map(SessionId::new);
    for sid in &ids {
        let outs = turn(&engine, sid, "go").await;
        assert!(output(&outs, "l").0.contains("v1"));
        assert!(!output(&outs, "k").1, "the listed skill loads");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3, "once per session start");

    *version.lock().unwrap() = "v2";
    let mut events = engine.holly().subscribe();
    assert_eq!(engine.policies().refresh_tenant("a:"), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 5, "b:1 was not asked");
    let mut changed: Vec<String> = changes_within(&mut events, Duration::from_millis(300))
        .await
        .into_iter()
        .map(|(sid, print)| {
            assert_eq!(print, engine.policies().snapshot(&sid).fingerprint);
            sid.to_string()
        })
        .collect();
    changed.sort();
    assert_eq!(changed, ["a:1", "a:2"]);

    let listed = |outs: crate::session_policy::Outputs| output(&outs, "l").0.to_string();
    assert!(listed(turn(&engine, &ids[0], "list").await).contains("v2"));
    assert!(listed(turn(&engine, &ids[2], "list").await).contains("v1"));
    engine.shutdown().await;
}
