//! #1021 review (ADR-0272): an embedder binding is graded by the real
//! `ModeResolver` and agent narrowing under its declared capabilities and
//! scope argument — though it lives only in the run's registry snapshot,
//! never in the shared registry those read by default.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use entanglement_core::{AgentCatalog, InMsg, OutEvent, Permission, PermissionProfile, SessionId};
use entanglement_runtime::attendance::Attendance;
use entanglement_runtime::binding_set::{
    BindingCall, BindingFn, BindingSet, BindingSets, BindingType,
};
use entanglement_runtime::capability::Capability;
use entanglement_runtime::mode::{Limits, Mode, ModeTable, Rules};
use entanglement_runtime::policy::ModeResolver;
use entanglement_runtime::{Engine, ToolRegistry};
use serde_json::json;

use crate::attended_mode::{approve, card, card_of};
use crate::session_policy::{output, turn, Outputs, Recorded, Scripted, Step};

type Log = Arc<Mutex<Vec<String>>>;

/// `kb::page_read` (read), `kb::page_edit` (the default `write`, scoped on
/// its `path`): each logs what it ran.
fn sets(log: &Log) -> BindingSets {
    let (read, edit) = (log.clone(), log.clone());
    let kb = BindingSet::new("kb", "pages")
        .function(
            BindingFn::new("page_read", move |_| {
                let log = read.clone();
                async move {
                    log.lock().unwrap().push("read".into());
                    Ok(json!("page"))
                }
            })
            .param("path", BindingType::String, "")
            .capabilities(&[Capability::Read]),
        )
        .function(
            BindingFn::new("page_edit", move |call: BindingCall| {
                let log = edit.clone();
                async move {
                    let path = call.arg("path").and_then(|p| p.as_str()).unwrap_or("");
                    log.lock().unwrap().push(format!("edit {path}"));
                    Ok(json!("edited"))
                }
            })
            .param("path", BindingType::String, "")
            .scope_param("path"),
        );
    BindingSets::new(vec![kb]).unwrap()
}

fn mode(name: &str, default: Permission, deny: &[&str], allow: &[&str], prompt: &[&str]) -> Mode {
    let s = |l: &[&str]| l.iter().map(|k| k.to_string()).collect::<Vec<_>>();
    Mode {
        name: name.into(),
        default,
        rules: Rules::from_lists(&s(deny), &s(allow), &s(prompt)),
        limits: Limits::default(),
    }
}

/// `build` allows all, less `build_deny`. `research` is the built-in's
/// shape — reads allowed, the rest asks — save its `deny: [write]` (which
/// would read-grade the launch, #1048), so a write asks here; its launch
/// is allowed. `auto` allows all but
/// asks for a write — the launch included, so a run parks on its launch card
/// first.
fn table(build_deny: &[&str]) -> Arc<ModeTable> {
    let modes = vec![
        mode("build", Permission::Allow, build_deny, &[], &[]),
        // Unattended (a question timeout, no head watching): a first ask
        // collapses to a refusal instead of parking.
        Mode {
            limits: Limits {
                question_timeout: 60,
                ..Limits::default()
            },
            ..mode("research", Permission::Ask, &[], &["read", "script"], &[])
        },
        mode("auto", Permission::Allow, &[], &[], &["write"]),
    ];
    Arc::new(ModeTable::new(modes).unwrap())
}

fn engine(
    scripted: Scripted,
    table: Arc<ModeTable>,
    agents: AgentCatalog,
    log: &Log,
    attendance: Attendance,
) -> Engine {
    let tools = ToolRegistry::new().shared();
    let modes = Arc::new(Mutex::new(Default::default()));
    let resolver = ModeResolver::new(
        modes.clone(),
        table.clone(),
        tools.clone(),
        PermissionProfile::new(Permission::Allow),
        None,
    );
    Engine::builder(
        Arc::new(move || Box::new(scripted.clone()) as Box<dyn entanglement_core::Llm>),
        tools,
        Arc::new(resolver),
        Arc::new(Recorded::default()),
    )
    .perm_modes(modes)
    .mode_table(table)
    .agents(agents)
    .attendance(attendance)
    .binding_sets(sets(log))
    .build()
    .expect("the config is valid")
}

fn script(id: &'static str, source: &str) -> Step {
    (id, "script", json!({ "script": source }).to_string())
}

/// A script that reports a binding call's `Err` code instead of failing.
fn caught(id: &'static str, call: &str) -> Step {
    script(
        id,
        &format!("match {call}.await {{ Ok(v) => v, Err(e) => [e.code, e.message] }}"),
    )
}

fn ok<'a>(outs: &'a Outputs, id: &str) -> &'a str {
    let (out, is_error) = output(outs, id);
    assert!(!is_error, "{id}: {out}");
    out
}

async fn set_mode(engine: &Engine, sid: &SessionId, mode: &str) {
    let mut events = engine.holly().subscribe();
    let msg = InMsg::SetMode {
        session: sid.clone(),
        mode: mode.into(),
    };
    engine.holly().send(msg).await.unwrap();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the mode never changed")
            .expect("outbox closed");
        if matches!(&ev, OutEvent::ModeChanged { session, .. } if session == sid) {
            return;
        }
    }
}

#[tokio::test]
async fn research_allows_a_read_binding_and_refuses_a_write_binding() {
    let scripted = Scripted::new(vec![(
        "go",
        vec![
            script("read", r#"kb::page_read("/a").await?"#),
            caught("write", r#"kb::page_edit("/a")"#),
        ],
    )]);
    let log = Log::default();
    let engine = engine(
        scripted,
        table(&[]),
        AgentCatalog::new(),
        &log,
        Attendance::new(),
    );
    let sid = SessionId::new("acme:r");
    set_mode(&engine, &sid, "research").await;
    let outs = turn(&engine, &sid, "go").await;
    assert!(ok(&outs, "read").contains("page"), "{outs:?}");
    // Unattended, its first ask collapses to a refusal.
    let write = ok(&outs, "write");
    assert!(
        write.contains(r#"["denied","#) && write.contains("kb::page_edit"),
        "{write}"
    );
    assert_eq!(*log.lock().unwrap(), ["read"]);
    engine.shutdown().await;
}

/// #1048 (ADR-0273): the real built-in `research` and `plan` launch an
/// inline script — read-graded, no card — and deny its write binding
/// call by call, a catchable `denied`.
#[tokio::test]
async fn builtin_read_only_modes_launch_and_deny_the_write_binding() {
    for mode in ["research", "plan"] {
        let scripted = Scripted::new(vec![(
            "go",
            vec![script(
                "s",
                r#"kb::page_read("/a").await?;
match kb::page_edit("/a").await { Ok(v) => v, Err(e) => [e.code, e.message] }"#,
            )],
        )]);
        let log = Log::default();
        let table = Arc::new(ModeTable::builtin().unwrap());
        let engine = engine(
            scripted,
            table,
            AgentCatalog::new(),
            &log,
            Attendance::new(),
        );
        let sid = SessionId::new(format!("acme:{mode}"));
        set_mode(&engine, &sid, mode).await;
        let outs = turn(&engine, &sid, "go").await;
        let out = ok(&outs, "s");
        assert!(out.contains(r#"["denied","#), "{mode}: {out}");
        assert_eq!(*log.lock().unwrap(), ["read"], "{mode}");
        engine.shutdown().await;
    }
}

#[tokio::test]
async fn an_auto_prompt_write_rule_parks_a_default_binding() {
    let scripted = Scripted::new(vec![(
        "go",
        vec![script(
            "edit",
            r#"kb::page_read("/a").await?; kb::page_edit("/a").await?"#,
        )],
    )]);
    let attendance = Attendance::new();
    let _watching = attendance.watch_all();
    let log = Log::default();
    let engine = engine(scripted, table(&[]), AgentCatalog::new(), &log, attendance);
    let sid = SessionId::new("acme:a");
    set_mode(&engine, &sid, "auto").await;
    let mut events = engine.holly().subscribe();
    engine
        .holly()
        .send(InMsg::prompt(sid.clone(), "go"))
        .await
        .unwrap();
    // The launch asks (a script can write); approved per command, every
    // nested call is graded on its own.
    let launch = card(&mut events, &sid).await;
    assert_eq!(launch, "edit");
    engine.holly().send(approve(&sid, &launch)).await.unwrap();
    let (rid, tool) = card_of(&mut events, &sid).await;
    assert_eq!(rid, "edit:script:kb::page_edit");
    assert_eq!(tool, "kb::page_edit (script)");
    assert_eq!(
        *log.lock().unwrap(),
        ["read"],
        "the read ran, the write parked"
    );
    engine.holly().send(approve(&sid, &rid)).await.unwrap();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("the run never finished")
            .expect("outbox closed");
        if let OutEvent::ToolOutput {
            request_id, output, ..
        } = ev
        {
            if request_id == "edit" {
                assert!(output.contains("edited"), "{output}");
                break;
            }
        }
    }
    assert_eq!(*log.lock().unwrap(), ["read", "edit /a"]);
    engine.shutdown().await;
}

/// An agent's scoped key narrows a binding on its scope argument. (A
/// class key — `write` — already refuses the `script` launch itself, which
/// carries every class.)
#[tokio::test]
async fn an_agent_s_scoped_disallowed_key_refuses_a_binding() {
    let mut agents = AgentCatalog::new();
    for agent in crate::agents().iter() {
        let mut agent = agent.clone();
        if agent.name == "general" {
            agent.disallowed_tools = vec!["kb::page_edit(private/*)".into()];
        }
        agents.insert(agent);
    }
    let scripted = Scripted::new(vec![(
        "go",
        vec![
            caught("private", r#"kb::page_edit("private/x")"#),
            caught("public", r#"kb::page_edit("public/x")"#),
        ],
    )]);
    let log = Log::default();
    let engine = engine(scripted, table(&[]), agents, &log, Attendance::new());
    let outs = turn(&engine, &SessionId::new("acme:g"), "go").await;
    let private = ok(&outs, "private");
    assert!(
        private.contains(r#"["denied","#) && private.contains("disallowed for agent `general`"),
        "{private}"
    );
    assert!(ok(&outs, "public").contains("edited"));
    assert_eq!(*log.lock().unwrap(), ["edit public/x"]);
    engine.shutdown().await;
}

/// An agent's class key covers a binding's declared capabilities too — and
/// with them the `script` launch, which carries every class, so the run
/// never starts.
#[tokio::test]
async fn an_agent_s_disallowed_write_refuses_the_launch_and_so_every_binding() {
    let mut agents = AgentCatalog::new();
    for agent in crate::agents().iter() {
        let mut agent = agent.clone();
        if agent.name == "general" {
            agent.disallowed_tools = vec!["write".into()];
        }
        agents.insert(agent);
    }
    let scripted = Scripted::new(vec![("go", vec![caught("edit", r#"kb::page_edit("/a")"#)])]);
    let log = Log::default();
    let engine = engine(scripted, table(&[]), agents, &log, Attendance::new());
    let outs = turn(&engine, &SessionId::new("acme:w"), "go").await;
    let (edit, is_error) = output(&outs, "edit");
    assert!(
        is_error && edit.contains("disallowed for agent `general`"),
        "{edit}"
    );
    assert!(log.lock().unwrap().is_empty());
    engine.shutdown().await;
}

#[tokio::test]
async fn a_scoped_rule_grades_a_binding_on_its_scope_param() {
    let scripted = Scripted::new(vec![(
        "go",
        vec![
            caught("private", r#"kb::page_edit("private/x")"#),
            caught("public", r#"kb::page_edit("public/x")"#),
        ],
    )]);
    let log = Log::default();
    let engine = engine(
        scripted,
        table(&["kb::page_edit(private/*)"]),
        AgentCatalog::new(),
        &log,
        Attendance::new(),
    );
    let outs = turn(&engine, &SessionId::new("acme:s"), "go").await;
    let private = ok(&outs, "private");
    assert!(private.contains(r#"["denied","#), "{private}");
    assert!(ok(&outs, "public").contains("edited"), "{outs:?}");
    assert_eq!(*log.lock().unwrap(), ["edit public/x"]);
    engine.shutdown().await;
}
