//! `skutter sessions`, `run --resume` and `inspect session` through the
//! binary (#1108): conversation rows, and the pre-0.9 layout reported —
//! never read, modified or pruned.

use std::path::{Path, PathBuf};
use std::process::Output;

use crate::skutter_cmd::isolated_skutter_in;

fn skutter(sandbox: &Path, cwd: &Path, args: &[&str]) -> Output {
    isolated_skutter_in(sandbox)
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("failed to spawn skutter")
}

/// The one per-cwd session store under the sandbox's data dir.
fn store_dir(sandbox: &Path) -> PathBuf {
    let base = sandbox.join("data/entanglement/sessions");
    let mut dirs: Vec<_> = std::fs::read_dir(&base)
        .expect("a session store after a run")
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    dirs.remove(0)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn sessions_lists_conversations_and_reports_pre_09_logs() {
    let sandbox = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (sb, cwd) = (sandbox.path(), project.path());

    let run = skutter(sb, cwd, &["run", "--session", "conv-a", "hello there"]);
    assert!(run.status.success(), "{}", text(&run.stderr));

    let out = skutter(sb, cwd, &["sessions"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.starts_with("ID "), "{stdout}");
    let row = stdout
        .lines()
        .find(|l| l.starts_with("conv-a "))
        .unwrap_or_else(|| panic!("a row for conv-a: {stdout}"));
    assert!(row.contains("hello there"), "{row}");
    assert!(!text(&out.stderr).contains("pre-0.9"), "no old logs yet");

    // A pre-0.9 root log beside the new layout.
    let store = store_dir(sb);
    let old = store.join("old-root.jsonl");
    std::fs::write(&old, "{\"ts\":1}\n").unwrap();

    let out = skutter(sb, cwd, &["sessions"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stderr = text(&out.stderr);
    let notice = format!(
        "1 log at {} uses the pre-0.9 layout this release cannot read; left untouched, \
         delete it by hand",
        store.display()
    );
    assert_eq!(stderr.matches(&notice).count(), 1, "{stderr}");
    assert!(!text(&out.stdout).contains("old-root"), "never listed");

    for args in [
        &["run", "--resume", "old-root", "hi"][..],
        &["inspect", "session", "old-root"][..],
    ] {
        let out = skutter(sb, cwd, args);
        assert!(!out.status.success(), "{args:?}");
        let stderr = text(&out.stderr);
        assert!(
            stderr.contains("session `old-root` is a pre-0.9 log at")
                && stderr.contains("left untouched, delete it by hand"),
            "{args:?}: {stderr}"
        );
    }
    // Every run above also ran the startup prune: the old file is as written.
    assert_eq!(std::fs::read_to_string(&old).unwrap(), "{\"ts\":1}\n");
}
