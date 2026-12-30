//! #1021 (ADR-0272): embedder binding sets through the real engine — each
//! graded call climbs the dispatch seam under its path with the calling
//! session (tenant included), a deny refuses it as a catchable `denied`, an
//! ask parks a card, a pure binding is never graded, typed argument errors
//! are a catchable `invalid`, a library composes a binding, the sets come
//! per session from the policy snapshot and `list_skills` lists their docs.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use entanglement_core::{InMsg, OutEvent, SessionId};
use entanglement_runtime::attendance::Attendance;
use entanglement_runtime::binding_set::{
    BindingCall, BindingFn, BindingSet, BindingSets, BindingType,
};
use entanglement_runtime::capability::Capability;
use entanglement_runtime::mode::rule_matches;
use entanglement_runtime::policy::{Grade, PermissionResolver, ResolveCtx};
use entanglement_runtime::script_library::{ScriptLibraries, ScriptLibrary};
use entanglement_runtime::session_policy::{PolicyContext, SessionPolicy};
use entanglement_runtime::{Engine, ToolRegistry};
use serde_json::json;

use crate::attended_mode::{approve, card_of};
use crate::session_policy::{output, turn, Outputs, Recorded, Scripted, Step};

/// Deny `kb::secret`, ask `kb::page_edit` and `kb::slug`, allow the rest —
/// recording every graded name.
#[derive(Clone, Default)]
struct Rules(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl PermissionResolver for Rules {
    async fn resolve(&self, _ctx: &ResolveCtx<'_>, tool: &str, _input: &str) -> Grade {
        self.0.lock().unwrap().push(tool.to_string());
        let hit = |key: &str| rule_matches(key, tool, None, None);
        if hit("kb::secret") {
            Grade::Deny(None)
        } else if hit("kb::page_edit") || hit("kb::slug") {
            Grade::Ask(None)
        } else {
            Grade::Allow
        }
    }
}

/// What the handlers did, in order.
type Log = Arc<Mutex<Vec<String>>>;

fn sets(log: &Log) -> BindingSets {
    let (read, edit, secret) = (log.clone(), log.clone(), log.clone());
    let kb = BindingSet::new("kb", "Knowledge-base pages")
        .function(
            BindingFn::new("page_read", move |call: BindingCall| {
                let log = read.clone();
                async move {
                    log.lock().unwrap().push(format!("read {}", call.session));
                    Ok(json!({
                        "path": call.arg("path"),
                        "tenant": call.tenant(),
                        "session": call.session.to_string(),
                    }))
                }
            })
            .param("path", BindingType::String, "the page path")
            .returns(BindingType::Map)
            .capabilities(&[Capability::Read])
            .doc("Read one page."),
        )
        .function(
            BindingFn::new("page_edit", move |call: BindingCall| {
                let log = edit.clone();
                async move {
                    log.lock()
                        .unwrap()
                        .push(format!("edit {:?}", call.arg("path")));
                    Ok(serde_json::Value::Null)
                }
            })
            .param("path", BindingType::String, "")
            .param("text", BindingType::String, "")
            .returns(BindingType::Null),
        )
        .function(BindingFn::new("secret", move |_| {
            let log = secret.clone();
            async move {
                log.lock().unwrap().push("secret".into());
                Ok(json!("s3cr3t"))
            }
        }))
        .function(
            BindingFn::new("slug", |call: BindingCall| async move {
                let title = call.arg("title").and_then(|t| t.as_str()).unwrap_or("");
                Ok(json!(title.to_lowercase().replace(' ', "-")))
            })
            .param("title", BindingType::String, "")
            .returns(BindingType::String)
            .example(r#"kb::slug("Hi There").await? // "hi-there""#)
            .pure(),
        );
    let crm = BindingSet::new("crm", "CRM records").function(
        BindingFn::new("lookup", |call: BindingCall| async move {
            Ok(json!({ "id": call.arg("id") }))
        })
        .param("id", BindingType::Int, "")
        .capabilities(&[Capability::Read]),
    );
    BindingSets::new(vec![kb, crm])
        .unwrap()
        .with_defaults(&["kb"])
        .unwrap()
}

fn engine(scripted: Scripted, rules: Rules, log: &Log, attendance: Attendance) -> Engine {
    let prelude = ScriptLibraries::new(vec![ScriptLibrary::new(
        "pages",
        "pub async fn path_of(path) { kb::page_read(path).await?.path }",
    )])
    .unwrap();
    Engine::builder(
        Arc::new(move || Box::new(scripted.clone()) as Box<dyn entanglement_core::Llm>),
        ToolRegistry::new().shared(),
        Arc::new(rules),
        Arc::new(Recorded::default()),
    )
    .attendance(attendance)
    .binding_sets(sets(log))
    .script_libraries(prelude)
    // A `crm:` tenant gets both sets; every other session the defaults.
    .session_policy(Arc::new(|ctx: &PolicyContext| SessionPolicy {
        binding_sets: ctx
            .session
            .to_string()
            .starts_with("crm:")
            .then(|| vec!["kb".to_string(), "crm".to_string()]),
        ..SessionPolicy::default()
    }))
    .build()
    .expect("the default config is valid")
}

fn script(id: &'static str, source: &str) -> Step {
    (id, "script", json!({ "script": source }).to_string())
}

fn ok<'a>(outs: &'a Outputs, id: &str) -> &'a str {
    let (out, is_error) = output(outs, id);
    assert!(!is_error, "{id}: {out}");
    out
}

#[tokio::test]
async fn graded_pure_typed_library_and_listing_through_the_engine() {
    let scripted = Scripted::new(vec![(
        "go",
        vec![
            script("read", r#"kb::page_read("/a").await?"#),
            script(
                "deny",
                r#"match kb::secret().await { Ok(_) => "ran", Err(e) => [e.code, e.message] }"#,
            ),
            script(
                "typed",
                r#"match kb::page_read(1).await { Ok(_) => "ran", Err(e) => e.code }"#,
            ),
            script("pure", r#"kb::slug("Hi There").await?"#),
            script("lib", r#"pages::path_of("/lib").await"#),
            script("crm", "crm::lookup(1).await?"),
            ("list", "list_skills", "{}".into()),
        ],
    )]);
    let (rules, log) = (Rules::default(), Log::default());
    let engine = engine(scripted, rules.clone(), &log, Attendance::new());
    let outs = turn(&engine, &SessionId::new("acme:1"), "go").await;

    let read = ok(&outs, "read");
    assert!(
        read.contains(r#""tenant":"acme""#) && read.contains(r#""session":"acme:1""#),
        "{read}"
    );
    let deny = ok(&outs, "deny");
    assert!(deny.contains(r#"["denied","#), "{deny}");
    assert!(ok(&outs, "typed").contains(r#""invalid""#));
    assert!(ok(&outs, "pure").contains(r#""hi-there""#));
    assert!(ok(&outs, "lib").contains(r#""/lib""#));
    // Not in this session's sets: no such function.
    let (crm, is_error) = output(&outs, "crm");
    assert!(is_error && crm.contains("crm"), "{crm}");

    let graded = rules.0.lock().unwrap().clone();
    assert!(graded.iter().any(|t| t == "kb::page_read"), "{graded:?}");
    assert!(graded.iter().any(|t| t == "kb::secret"), "{graded:?}");
    assert!(
        !graded.iter().any(|t| t == "kb::slug"),
        "a pure binding is never graded, so its ask rule never parks: {graded:?}"
    );
    let ran = log.lock().unwrap().clone();
    assert!(
        !ran.iter().any(|l| l == "secret"),
        "denied, never ran: {ran:?}"
    );
    assert_eq!(
        ran.iter().filter(|l| l.starts_with("read")).count(),
        2,
        "{ran:?}"
    );

    let listed = ok(&outs, "list");
    for want in [
        "kb — Knowledge-base pages",
        "kb::page_read(path: string).await -> map",
        "Read one page.",
        "path: the page path",
        "kb::slug(title: string).await -> string (pure)",
        r#"e.g. kb::slug("Hi There").await? // "hi-there""#,
    ] {
        assert!(listed.contains(want), "{want} in {listed}");
    }
    assert!(!listed.contains("crm::lookup"), "{listed}");
    engine.shutdown().await;
}

#[tokio::test]
async fn the_policy_picks_a_session_s_sets() {
    let scripted = Scripted::new(vec![(
        "go",
        vec![
            script("crm", "crm::lookup(7).await?.id"),
            ("list", "list_skills", "{}".into()),
        ],
    )]);
    let log = Log::default();
    let engine = engine(scripted, Rules::default(), &log, Attendance::new());
    let outs = turn(&engine, &SessionId::new("crm:1"), "go").await;
    assert!(ok(&outs, "crm").contains("=> 7"), "{outs:?}");
    assert!(ok(&outs, "list").contains("crm::lookup(id: int).await -> json"));
    engine.shutdown().await;
}

#[tokio::test]
async fn an_ask_parks_a_card_under_the_binding_path_and_an_approval_runs_it() {
    let scripted = Scripted::new(vec![(
        "go",
        vec![script(
            "edit",
            r#"kb::page_edit("/p", "new").await?; "edited""#,
        )],
    )]);
    let attendance = Attendance::new();
    let _watching = attendance.watch_all();
    let log = Log::default();
    let engine = engine(scripted, Rules::default(), &log, attendance);
    let sid = SessionId::new("acme:2");
    let mut events = engine.holly().subscribe();
    engine
        .holly()
        .send(InMsg::prompt(sid.clone(), "go"))
        .await
        .unwrap();
    let (rid, tool) = card_of(&mut events, &sid).await;
    assert_eq!(
        tool, "kb::page_edit (script)",
        "a nested card names the binding path"
    );
    assert!(log.lock().unwrap().is_empty(), "parked, not yet run");
    engine.holly().send(approve(&sid, &rid)).await.unwrap();
    let (mut nested, mut out) = (None, None);
    while out.is_none() {
        let ev = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("the run never finished")
            .expect("outbox closed");
        match ev {
            OutEvent::NestedCall { tool, .. } => nested = Some(tool),
            OutEvent::ToolOutput {
                request_id, output, ..
            } if request_id == "edit" => out = Some(output),
            _ => {}
        }
    }
    assert!(out.unwrap().contains("edited"));
    assert_eq!(nested.as_deref(), Some("kb::page_edit"));
    assert_eq!(*log.lock().unwrap(), [r#"edit Some(String("/p"))"#]);
    engine.shutdown().await;
}
