//! #1019: the `rune-modules`-shaped `fs` and `process` modules skutter's host
//! tools back. Each call climbs the dispatch seam as the tool it rides on —
//! an `Ask`-graded `fs::write` parks a `write (script)` card mid-script, and
//! `process::Command` runs as one `bash` call on the quoted command line.

use std::time::Duration;

use entanglement_core::{InMsg, OutEvent, Permission, PermissionProfile, SessionId};

use super::{
    collect, is_launch_card, mode_table_for, one_profile, prompt, script_output,
    spawn_with_script_exec, spawn_with_script_exec_and_base, spawn_with_script_mode, TempDir,
};

/// The script runs up to the `fs::write`, parks there on a `write (script)`
/// card (nothing written yet), and finishes after the approval — its print
/// from before the park and the file read back after it both in the result.
#[tokio::test]
async fn an_fs_write_parks_a_write_card_mid_script() {
    let dir = TempDir::new("fs-write-card");
    let permission = PermissionProfile::new(Permission::Allow).with("write", Permission::Ask);
    let holly = spawn_with_script_mode(
        r#"print("before"); fs::write("f.txt", "carded\n").await?; fs::read_to_string("f.txt").await?"#,
        &dir.path,
        one_profile("askwrite", permission.clone()),
        mode_table_for(&permission),
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    let mut watch = holly.subscribe();
    prompt(&holly, &sid, "askwrite").await;

    let mut card = None;
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), watch.recv()).await {
        if is_launch_card(&ev) {
            continue;
        }
        if let OutEvent::ToolRequest {
            request_id, tool, ..
        } = &ev
        {
            card = Some((request_id.clone(), tool.clone()));
            break;
        }
    }
    let (request_id, tool) = card.expect("the fs::write must park a card");
    assert_eq!(tool, "write (script)");
    assert_eq!(request_id, "t1:script:write");
    assert!(
        !dir.path.join("f.txt").exists(),
        "nothing is written while the card waits"
    );
    holly
        .send(InMsg::Approve {
            session: sid.clone(),
            request_id,
            scope: Default::default(),
            mode: None,
            run_all: false,
        })
        .await
        .unwrap();

    let events = collect(sub, &sid).await;
    let out = script_output(&events).expect("expected script output");
    assert_eq!(out, "=> \"carded\\n\"", "{out}");
    assert_eq!(
        std::fs::read_to_string(dir.path.join("f.txt")).unwrap(),
        "carded\n"
    );
}

/// `process::Command` quotes each argument (a quote in one stays data) and
/// resolves to an `Output` whatever the exit code, with bash's streams
/// apart as `stdout`/`stderr`.
#[tokio::test]
async fn process_command_runs_through_bash() {
    let dir = TempDir::new("process-command");
    let holly = spawn_with_script_exec(
        r#"let c = process::Command::new("echo");
           c.args(["it's", "$HOME"]);
           let ok = c.output().await?;
           let bad = process::Command::new("false").status().await?;
           let sh = process::Command::new("sh");
           sh.args(["-c", "echo out; echo err >&2; exit 3"]);
           let mixed = sh.output().await?;
           `${ok.status.success()}|${ok.stdout}|${bad.success()}|${mixed.status.code().unwrap_or(-9)}|${mixed.stdout}|${mixed.stderr}`"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
        true,
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let out = script_output(&collect(sub, &sid).await).expect("expected script output");
    assert!(
        out.contains(r#"true|it's $HOME\n|false|3|out\n|err\n"#),
        "{out}"
    );
}

/// #1019: `stdout` is the command's whole stdout — not bash's 30-line tail
/// with its banner — and a stdout line reading `[stderr]` stays in it: the
/// streams come apart from bash itself, never split back out of its text.
#[tokio::test]
async fn process_output_is_untailed_and_never_split_from_text() {
    let dir = TempDir::new("process-command-streams");
    let holly = spawn_with_script_exec(
        r#"let sh = process::Command::new("sh");
           sh.args(["-c", "seq 1 40; echo '[stderr]'; echo tail; echo e >&2"]);
           let o = sh.output().await?;
           [o.stdout.split("
").collect::<Vec>().len(), o.stdout.ends_with("[stderr]
tail
"), o.stderr]"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
        true,
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let out = script_output(&collect(sub, &sid).await).expect("expected script output");
    assert!(out.contains(r#"[43,true,"e\n"]"#), "{out}");
}

/// A `bash(...)` rule grades the command line `process::Command` builds,
/// exactly as it grades the model's own `bash` call.
#[tokio::test]
async fn a_bash_rule_grades_a_process_command() {
    let dir = TempDir::new("process-command-deny");
    let base = PermissionProfile::new(Permission::Allow).with("bash(rm *)", Permission::Deny);
    let holly = spawn_with_script_exec_and_base(
        r#"let c = process::Command::new("rm"); c.arg("x");
           match c.output().await { Ok(_) => "ran", Err(e) => `refused: ${e}` }"#,
        &dir.path,
        one_profile("build", PermissionProfile::new(Permission::Allow)),
        true,
        base,
    );
    let sid = SessionId::new("s1");
    let sub = holly.subscribe();
    prompt(&holly, &sid, "build").await;
    let out = script_output(&collect(sub, &sid).await).expect("expected script output");
    assert!(out.contains("refused:") && out.contains("denied"), "{out}");
}
