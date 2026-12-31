//! #1045 (absorbing #1043): per-session script limits chosen by the policy
//! by tenant or provider, with the builder's `script_limits` as the engine
//! default; one resolver call per session (at its first round) shared by
//! every consumer; a
//! tenant-wide refresh that only marks, so only the sessions that run again
//! re-resolve.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use entanglement_core::{ModelChoice, SessionId};
use entanglement_runtime::script::ScriptLimits;
use entanglement_runtime::session_policy::{
    PolicyContext, ScriptLibrary, SessionPolicy, SessionPolicyResolver,
};
use entanglement_runtime::skills::{SkillMeta, SkillRegistry};
use entanglement_runtime::Engine;
use serde_json::json;

use crate::session_policy::{
    changes_within, engine, engine_with, output, turn, Outputs, Recorded, Scripted, Step,
};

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

#[tokio::test]
async fn the_provider_picks_the_limits() {
    let policy: SessionPolicyResolver = Arc::new(|ctx: &PolicyContext| SessionPolicy {
        script_limits: (ctx.provider.as_deref() == Some("cheap")).then(|| ScriptLimits {
            instructions: 50_000,
            ..ScriptLimits::default()
        }),
        ..SessionPolicy::default()
    });
    for (provider, fails) in [("cheap", true), ("premium", false)] {
        let scripted = Scripted::new(vec![("count", vec![script("c", COUNT, 10)])]);
        let engine = engine_with(scripted, policy.clone(), Recorded::default(), None, |b| {
            b.default_model(Some(ModelChoice::new(provider, "m")))
        });
        let (out, is_error) = one(&engine, &SessionId::new("t:1"), "count", "c").await;
        assert_eq!(is_error, fails, "{provider}: {out}");
        engine.shutdown().await;
    }
}

/// A one-skill registry.
fn skills(name: &str) -> Arc<SkillRegistry> {
    let mut reg = SkillRegistry::default();
    reg.insert(SkillMeta::new(name, format!("{name} skill"), "body"));
    Arc::new(reg)
}

/// A resolver answering every session with `version`'s skills and a
/// library of the same name whose `tag()` answers it, counting its calls
/// per session.
fn versioned(
    version: Arc<Mutex<&'static str>>,
    calls: Arc<Mutex<Vec<String>>>,
) -> SessionPolicyResolver {
    Arc::new(move |ctx: &PolicyContext| {
        calls.lock().unwrap().push(ctx.session.to_string());
        let version = *version.lock().unwrap();
        SessionPolicy {
            skills: Some(skills(version)),
            script_libraries: vec![ScriptLibrary::new(
                version,
                format!(r#"pub fn tag() {{ "{version}" }}"#),
            )],
            ..SessionPolicy::default()
        }
    })
}

#[tokio::test]
async fn list_skills_load_skill_and_a_script_read_one_snapshot() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let version = Arc::new(Mutex::new("v1"));
    let steps = vec![
        ("l", "list_skills", "{}".to_string()),
        ("k", "load_skill", json!({"skill_name": "v1"}).to_string()),
        script("s", "v1::tag()", 5),
    ];
    let scripted = Scripted::new(vec![("go", steps)]);
    let engine = engine(
        scripted,
        versioned(version, calls.clone()),
        Recorded::default(),
        None,
    );
    let outs = turn(&engine, &SessionId::new("a:1"), "go").await;
    assert!(output(&outs, "l").0.contains("v1"));
    assert!(!output(&outs, "k").1, "the listed skill loads");
    let (tagged, is_error) = output(&outs, "s");
    assert!(!is_error && tagged.contains("v1"), "its lib runs: {tagged}");
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "three readers, one resolution"
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn a_tenant_refresh_only_marks_and_only_sessions_that_run_again_re_resolve() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let version = Arc::new(Mutex::new("v1"));
    let scripted = Scripted::new(vec![("list", vec![("l", "list_skills", "{}".into())])]);
    let engine = engine(
        scripted,
        versioned(version.clone(), calls.clone()),
        Recorded::default(),
        None,
    );
    let tenant: Vec<SessionId> = (0..12).map(|i| SessionId::new(format!("a:{i}"))).collect();
    let others: Vec<SessionId> = (0..3).map(|i| SessionId::new(format!("b:{i}"))).collect();
    for sid in tenant.iter().chain(&others) {
        turn(&engine, sid, "list").await;
    }
    assert_eq!(calls.lock().unwrap().len(), 15, "once per session start");

    *version.lock().unwrap() = "v2";
    let mut events = engine.holly().subscribe();
    assert_eq!(engine.policies().refresh_tenant("a").unwrap(), 12);
    assert_eq!(calls.lock().unwrap().len(), 15, "marking asks nobody");

    let listed = |outs: Outputs| output(&outs, "l").0.to_string();
    for sid in &tenant[..3] {
        assert!(listed(turn(&engine, sid, "list").await).contains("v2"));
    }
    assert!(listed(turn(&engine, &others[0], "list").await).contains("v1"));
    let asked: Vec<String> = calls.lock().unwrap()[15..].to_vec();
    assert_eq!(
        asked,
        ["a:0", "a:1", "a:2"],
        "only the sessions that ran again"
    );

    let mut changed: Vec<String> = changes_within(&mut events, Duration::from_millis(300))
        .await
        .into_iter()
        .map(|(sid, print)| {
            assert_eq!(print, engine.policies().snapshot(&sid).fingerprint());
            sid.to_string()
        })
        .collect();
    changed.sort();
    assert_eq!(changed, ["a:0", "a:1", "a:2"]);
    engine.shutdown().await;
}
