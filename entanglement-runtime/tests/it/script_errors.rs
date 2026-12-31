//! #1019: a failed binding call is a catchable `Err(script::Error)` with a
//! structured `code` — `denied`, `rejected`, `invalid`, `timeout`,
//! `tool_error` — while a run limit (instruction budget, memory, wall
//! clock) ends the run with no script code after it.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{InMsg, Permission, SessionId};
use entanglement_runtime::attendance::Attendance;
use entanglement_runtime::capability::Capability;
use entanglement_runtime::mode::{Limits, Mode, ModeTable, Rules};
use entanglement_runtime::script::ScriptLimits;
use entanglement_runtime::tool_binding::ScriptBinding;
use entanglement_runtime::{Tool, ToolRegistry};

use crate::attended_mode::card;
use crate::script_bindings::{output, run_allowed, script_call, spawn, FetchDoc, WriteFile};
use crate::unattended_mode::{collect, done_text};

/// Bound at `bad::go()`: always fails; `bad::slow()` outlasts any budget.
struct Bad {
    slow: bool,
}

#[async_trait]
impl Tool for Bad {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(if self.slow { "slow" } else { "bad" })
    }
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Read]
    }
    async fn run(&self, _input: &str) -> anyhow::Result<String> {
        if self.slow {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
        anyhow::bail!("it broke")
    }
    fn script_bindings(&self) -> &'static [ScriptBinding] {
        if self.slow {
            &[ScriptBinding {
                path: "bad::slow",
                params: &[],
                json: false,
                budget_key: None,
                doc: "",
            }]
        } else {
            &[ScriptBinding {
                path: "bad::go",
                params: &[],
                json: false,
                budget_key: None,
                doc: "",
            }]
        }
    }
}

/// Every reachable code but `rejected`, caught in one run: a mode deny on
/// `write(deny.txt)`, a wrong argument type, a failing tool, a call cut at
/// the script's budget. The run then goes on and returns them all.
#[tokio::test]
async fn binding_failures_are_errs_with_a_code() {
    let mut reg = ToolRegistry::new();
    reg.register(FetchDoc);
    reg.register(WriteFile::default());
    reg.register(Bad { slow: false });
    reg.register(Bad { slow: true });
    let mode = Mode {
        name: "build".to_string(),
        default: Permission::Allow,
        rules: Rules::from_lists(&["write(deny.txt)".to_string()], &[], &[]),
        limits: Limits::default(),
    };
    let table = Arc::new(ModeTable::new(vec![mode]).unwrap());
    let script = r#"
        fn code(r) { match r { Ok(_) => "ok", Err(e) => `${e.code}: ${e}` } }
        [
            code(fs::write("deny.txt", "x").await),
            code(docs::fetch(1).await),
            code(bad::go().await),
            code(bad::slow().await),
        ]"#;
    let input = serde_json::json!({ "script": script, "timeout": 2 });
    let holly = spawn(
        reg,
        table,
        vec![script_call("r1", input), done_text()],
        ScriptLimits::default(),
        Attendance::new(),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let out = output(&collect(sub, &sid).await).unwrap_or_default();
    let json = out.strip_prefix("=> ").unwrap_or_else(|| panic!("{out}"));
    let codes: Vec<String> = serde_json::from_str(json).unwrap();
    let prefix: Vec<&str> = codes.iter().map(|c| c.split(':').next().unwrap()).collect();
    assert_eq!(
        prefix,
        ["denied", "invalid", "tool_error", "timeout"],
        "{out}"
    );
    assert!(codes[2].contains("it broke"), "{out}");
}

/// A human's Reject on the nested card is `rejected`.
#[tokio::test]
async fn a_rejected_card_is_a_rejected_err() {
    let mut reg = ToolRegistry::new();
    reg.register(FetchDoc);
    reg.register(WriteFile::default());
    let script = r#"match fs::write("a.txt", "x").await { Ok(_) => "ok", Err(e) => e.code }"#;
    let attendance = Attendance::new();
    std::mem::forget(attendance.watch_all());
    let holly = spawn(
        reg,
        crate::script_bindings::table(Permission::Ask, &["script"]),
        vec![
            script_call("r1", serde_json::json!({ "script": script })),
            done_text(),
        ],
        ScriptLimits::default(),
        attendance,
    );
    let sid = SessionId::new("s1");
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
    let rid = card(&mut sub, &sid).await;
    holly
        .send(InMsg::Reject {
            session: sid.clone(),
            request_id: rid,
            reason: None,
        })
        .await
        .unwrap();
    let out = output(&collect(sub, &sid).await).unwrap_or_default();
    assert_eq!(out, r#"=> "rejected""#);
}

/// A run limit is no `Err`: a `match` around the work that trips it never
/// gets to run its arms.
#[tokio::test]
async fn run_limits_are_not_catchable() {
    let cases = [
        (
            "async fn spin() { loop {} } match spin().await { _ => \"caught\" }",
            ScriptLimits {
                instructions: 50_000,
                ..ScriptLimits::default()
            },
            "instruction budget",
        ),
        (
            "async fn grow() { let v = []; loop { v.push(\"xxxxxxxxxxxxxxxx\"); } } \
             match grow().await { _ => \"caught\" }",
            ScriptLimits {
                memory: 1024 * 1024,
                ..ScriptLimits::default()
            },
            "memory limit",
        ),
    ];
    for (script, limits, want) in cases {
        let out = run_allowed(serde_json::json!({ "script": script }), limits).await;
        assert!(out.contains(want) && !out.contains("caught"), "{out}");
    }
    let out = run_allowed(
        serde_json::json!({
            "script": "match time::sleep(time::Duration::from_secs(5)).await { _ => \"caught\" }",
            "timeout": 1
        }),
        ScriptLimits::default(),
    )
    .await;
    assert!(
        out.contains("exceeded the 1s time limit") && !out.contains("caught"),
        "{out}"
    );
}

/// ADR-0273 (amending #1019): the `http` module grades by method — a
/// `GET`/`HEAD` as a fetch (`exec`, like `web_fetch`), so a mode allowing
/// only reads denies it, one allowing `exec` lets it out (here refused only
/// by the SSRF guard, a tool error); a `POST`/`DELETE` is a write either way.
#[tokio::test]
async fn http_get_grades_as_a_fetch_and_post_as_a_write() {
    let script = r#"
        fn code(r) { match r { Ok(_) => "ok", Err(e) => e.code } }
        [
            code(http::get("http://127.0.0.1:9/").await),
            code(http::Client::new().head("http://127.0.0.1:9/").send().await),
            code(http::Client::new().post("http://127.0.0.1:9/").body("x").send().await),
            code(http::Client::new().delete("http://127.0.0.1:9/").send().await),
        ]"#;
    for (allow, want) in [
        (
            &["read", "script"][..],
            r#"=> ["denied","denied","denied","denied"]"#,
        ),
        (
            &["read", "script", "exec"][..],
            r#"=> ["tool_error","tool_error","denied","denied"]"#,
        ),
    ] {
        // The session's mode (`build`): the allow list, nothing else.
        let mode = Mode {
            name: "build".to_string(),
            default: Permission::Deny,
            rules: Rules::from_lists(
                &[],
                &allow.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &[],
            ),
            limits: Limits::default(),
        };
        let table = Arc::new(ModeTable::new(vec![mode]).unwrap());
        let holly = crate::script_bindings::spawn_with_http(
            ToolRegistry::new(),
            table,
            vec![
                script_call("r1", serde_json::json!({ "script": script })),
                done_text(),
            ],
        );
        let sid = SessionId::new("s1");
        let sub = holly.subscribe();
        holly.send(InMsg::prompt(sid.clone(), "go")).await.unwrap();
        let out = output(&collect(sub, &sid).await).unwrap_or_default();
        assert_eq!(out, want, "{allow:?}");
    }
}
