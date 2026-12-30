//! #1048 (ADR-0273): a run's **Run all** posture does not survive a switch
//! into a mode that read-grades a launch — there, every call inside is
//! graded by the mode, so the next call that mode asks for parks its card.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use entanglement_core::{
    EngineConfig, Holly, InMsg, Llm, OutEvent, Permission, PermissionProfile, SessionId,
};
use entanglement_runtime::mode::{Limits, Mode, ModeTable, Rules};
use entanglement_runtime::policy::{InMemoryGrantStore, ModeResolver};
use entanglement_runtime::tool_names::SCRIPT_TOOL;
use entanglement_runtime::tool_runner::ToolExecutor;
use serde_json::json;
use skutter::host::{host_tools_with, BashTool, HostToolOptions};

use super::background_follow::{no_card, until, Follow};
use super::background_follow_mode::{gate, wait_for_file, wait_on};
use super::script_live_authority::{fold_mode, Modes};
use super::TempDir;

/// `build` cards a launch; `ro` read-grades it (a class `write` deny). Both
/// ask for `bash(echo *)` and allow everything else.
fn table() -> Arc<ModeTable> {
    let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let mode = |name: &str, deny: &[&str], prompt: &[&str]| Mode {
        name: name.to_string(),
        default: Permission::Allow,
        rules: Rules::from_lists(&list(deny), &[], &list(prompt)),
        limits: Limits::default(),
    };
    let modes = vec![
        mode("build", &[], &["script", "bash(echo *)"]),
        mode("ro", &["write"], &["bash(echo *)"]),
    ];
    Arc::new(ModeTable::new(modes).expect("valid table"))
}

/// The engine over [`Follow`] (`run` launches `script` blocking) with
/// `bash`; every launch card is approved **Run all**.
fn engine(root: &Path, script: String) -> (Holly, Modes) {
    let agents = skutter::agents::built_in_registry().expect("built-in agents must parse");
    let holly = Holly::spawn(EngineConfig {
        llm_factory: Arc::new(move || {
            Box::new(Follow {
                script: script.clone(),
                direct: json!({}),
            }) as Box<dyn Llm>
        }),
        agents: agents.clone(),
        ..EngineConfig::default()
    });
    run_all_launch_cards(&holly);
    let base = PermissionProfile::new(Permission::Allow);
    let mut tools = host_tools_with(root.to_path_buf(), HostToolOptions::default());
    tools.register(BashTool::new(root.to_path_buf()));
    let tools = tools.shared();
    let modes: Modes = Arc::new(Mutex::new(HashMap::new()));
    let resolver = Arc::new(ModeResolver::new(
        modes.clone(),
        table(),
        tools.clone(),
        base.clone(),
        None,
    ));
    let _executor = ToolExecutor::builder(&holly, tools)
        .agents(agents)
        .base(base)
        .perm_modes(modes.clone())
        .resolver(resolver)
        .grants(Arc::new(InMemoryGrantStore::new()))
        .mode_table(table())
        .spawn();
    (holly, modes)
}

fn run_all_launch_cards(holly: &Holly) {
    let mut sub = holly.subscribe();
    let holly = holly.clone();
    tokio::spawn(async move {
        while let Ok(ev) = sub.recv().await {
            if let OutEvent::ToolRequest {
                session,
                request_id,
                tool,
                ..
            } = ev
            {
                if tool == SCRIPT_TOOL {
                    let _ = holly
                        .send(InMsg::Approve {
                            session,
                            request_id,
                            scope: Default::default(),
                            mode: None,
                            run_all: true,
                        })
                        .await;
                }
            }
        }
    });
}

#[tokio::test]
async fn run_all_lapses_on_a_switch_into_a_read_grading_mode() {
    let dir = TempDir::new("run-all-demoted");
    let (g1, waiting) = (gate(&dir, "g1"), gate(&dir, "waiting"));
    // Run all passes the first `echo` with no card; after the switch to
    // `ro` the second one asks.
    let script = format!(
        r#"host::bash("echo a").await?; {} host::bash("echo b").await?; "finished""#,
        wait_on(&g1, Some(&waiting))
    );
    let (holly, modes) = engine(&dir.path, script);
    let s = SessionId::new("s");
    let mut sub = holly.subscribe();
    holly.send(InMsg::prompt(s.clone(), "run")).await.unwrap();
    wait_for_file(&waiting).await;

    fold_mode(&holly, &modes, &s, "ro").await;
    std::fs::write(&g1, "").unwrap();
    let card = until(&mut sub, "the second echo's card", no_card, |ev| {
        matches!(ev, OutEvent::ToolRequest { session, tool, .. } if session == &s && tool.starts_with("bash"))
    })
    .await;
    let OutEvent::ToolRequest { input, .. } = card else {
        unreachable!("matched a ToolRequest")
    };
    assert!(input.contains("echo b"), "{input}");
}
