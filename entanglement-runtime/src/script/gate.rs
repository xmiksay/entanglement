//! `script`'s own launch (ADR-0228), graded like any other tool call — the
//! resolver's grade (a `path` script graded on its canonical root-relative
//! path, so `script(scripts/deploy/*)` matches; an inline one only by a bare
//! `script` rule), the ceiling and grants:
//!
//! - **Deny** refuses it, a trusted path included;
//! - a `path` inside a `script.trusted` folder (not suppressed for this mode)
//!   runs with **no card**, every nested call force-allowed
//!   ([`Posture::Trusted`]);
//! - **Allow** runs it with no card, **Ask per command**;
//! - **Ask** parks **one card** showing the source: **Run all**, **Ask per
//!   command** or **Reject**, with the usual scope — a wider scope records a
//!   grant for the exact path (never for an inline script, never `run_all`),
//!   so the next launch grades Allow. With nobody to answer (the mode's
//!   `question_timeout` elapses) it runs Ask per command — unless the
//!   resolver gave a reason for asking (#968: `skutter`'s escape-root check
//!   for a script outside the project root), which the card shows and which
//!   silence never approves.
//!
//! In a mode with a rule denying the write or exec class (`research`,
//! `plan`) the launch is **read-graded** (#1048, [`read_graded`]): graded
//! on its read capability alone and always run Ask per command — a trusted
//! folder and **Run all** grant nothing there (a mid-run switch into such a
//! mode drops them too, `follow_session`). Every nested call is graded by
//! the mode's rules: a write tool is a catchable `Err(denied)`, and an exec
//! the mode's own allow list admits runs as it would directly.
//!
//! The grade needs only the raw input, so it runs before the file is
//! touched: a denied launch never opens it. A `path` script is then read
//! *before* the card so the user approves the very source that runs: the
//! text read here is what the engine evaluates, and trust is judged on the
//! canonical path of the file that text came from ([`read_script`]) — which
//! must be the file the grade was computed on. A read failure still goes
//! through the card, so a path's existence is not disclosed before approval.

use std::path::{Path, PathBuf};

use entanglement_core::{AgentState, ApprovalKind, ApprovalScope, CardReason};

use crate::capability::Capability;
use crate::policy::{deny_text, AskReason, Grade};
use crate::seam::ApprovalDecision;
use crate::tool_names::SCRIPT_TOOL;
use crate::tool_runner::{grant_key, Dispatcher, Posture};

use super::input::{read_script, ScriptInput, Source};
use super::Launch;

/// The first line of an inline script's launch card.
const INLINE_CARD_HEADER: &str = "// inline script";

/// What the gate decided.
pub(super) enum Verdict {
    /// Run this source under `posture`.
    Run { script: String, posture: Posture },
    /// Reply with this error text; nothing runs.
    Refuse(String),
    /// A `Stop` unwound the approval park: no reply is owed.
    Stopped,
}

/// Gate one launch. `input` is the raw call input — the grade reads it,
/// exactly as for any tool.
pub(super) async fn gate(
    dispatcher: &Dispatcher,
    launch: &Launch,
    request_id: &str,
    input: &str,
    parsed: &ScriptInput,
) -> Verdict {
    let d = dispatcher;
    let root = launch_root(d, launch);
    let graded = graded_input(root, input);
    let read_graded = read_graded(&d.mode_table, &d.mode);
    let caps: Option<&[Capability]> = read_graded.then_some(&[Capability::Read]);
    let (grade, arg) = d.grade_as(&d.tools, SCRIPT_TOOL, &graded, caps).await;
    let why = match grade {
        Grade::Deny(reason) => return Verdict::Refuse(deny_text(SCRIPT_TOOL, &d.mode, reason)),
        Grade::Allow => None,
        Grade::Ask(why) => Some(why),
    };
    let (source, trusted) = match &parsed.source {
        Source::Inline(script) => (Ok(script.clone()), false),
        Source::Path(path) => match read(d, launch, path, arg.as_deref()).await {
            Ok((text, canon)) => {
                let trusted = !read_graded && d.trust.folders.runs_trusted(&canon, &d.mode);
                (Ok(text), trusted)
            }
            Err(e) => (Err(e), false),
        },
    };
    let run = |posture| match &source {
        Ok(script) => Verdict::Run {
            script: script.clone(),
            posture,
        },
        Err(e) => Verdict::Refuse(e.clone()),
    };
    if trusted {
        return run(Posture::Trusted);
    }
    // Allow: no card. Ask: the resolver's reason, if it gave one.
    let Some(why) = why else {
        return run(Posture::AskPerCommand);
    };
    let reason = why.as_ref().map_or_else(
        || format!("mode `{}` grades `{SCRIPT_TOOL}` Ask", d.mode),
        |w| w.text.clone(),
    );
    let card_reason = match (&parsed.source, &why) {
        (Source::Inline(_), _) => CardReason::InlineLaunch,
        (Source::Path(_), Some(w)) => w.card,
        (Source::Path(_), None) => CardReason::ScriptLaunch,
    };
    let card = card(parsed, &source, why.as_ref());
    // A script that could not be read never runs, so no grant is recorded
    // for it (`record` below): its card offers `Once` alone.
    let once_only = source.is_err();
    let grantable = matches!(parsed.source, Source::Path(_)) && !once_only;
    let choices = choices(grantable, read_graded, &d.mode);
    let reason = format!("{reason} — {choices}");
    match ask(d, request_id, &card, reason, card_reason, once_only).await {
        // Nobody answered within the mode's `question_timeout`: silence
        // never approves a reasoned ask, and otherwise costs only the
        // force-allow — each nested call is still graded on its own.
        None => match &why {
            Some(w) => Verdict::Refuse(format!(
                "tool `{SCRIPT_TOOL}` refused: no response within {}s — {} (mode `{}`)",
                d.limits.question_timeout, w.text, d.mode
            )),
            None => run(Posture::AskPerCommand),
        },
        Some(ApprovalDecision::Approve { scope, run_all, .. }) => {
            // A script that could not be read never ran: nothing to grant.
            if source.is_ok() {
                let (tool, arg) = grant_key(why.as_ref(), SCRIPT_TOOL, arg.as_deref());
                record(d, tool, arg, scope).await;
            }
            run(if run_all && !read_graded {
                Posture::RunAll
            } else {
                Posture::AskPerCommand
            })
        }
        Some(ApprovalDecision::Reject { reason }) => Verdict::Refuse(format!(
            "tool `{SCRIPT_TOOL}` rejected: {}",
            reason.as_deref().unwrap_or("user")
        )),
        Some(ApprovalDecision::Stop) => Verdict::Stopped,
    }
}

/// Whether the session's mode read-grades the launch
/// ([`crate::mode::Mode::read_grades_scripts`], #1048: a rule of the mode
/// denies the write or the exec class — the built-in `research`, `plan`):
/// it is then graded on its read capability alone, runs Ask per command
/// and is never force-allowed. The mode's own class rules decide, so an
/// agent's `disallowed_tools` or the ceiling denying `write` still refuses
/// a launch in a mode that lets scripts write (a script carries write).
fn read_graded(mode_table: &crate::mode::ModeTable, mode: &str) -> bool {
    mode_table
        .get(mode)
        .is_some_and(crate::mode::Mode::read_grades_scripts)
}

/// What a wider approval earns: the launch grant for the exact script path,
/// so the next launch grades Allow (Ask per command). An inline script has
/// no path to key a grant on, so its approval is once only; `run_all` is
/// never recorded.
async fn record(d: &Dispatcher, tool: &str, arg: Option<&str>, scope: ApprovalScope) {
    if scope == ApprovalScope::Once {
        return;
    }
    if let Some(arg) = arg {
        d.grants
            .record(&d.session, tool, Some(arg), scope, &d.mode)
            .await;
    }
}

/// Read a `path` script: its text and canonical file. The file must be the
/// one the grade was computed on (`arg`, the canonical root-relative path) —
/// a swap between the two would otherwise run a script graded as another.
async fn read(
    d: &Dispatcher,
    launch: &Launch,
    path: &str,
    arg: Option<&str>,
) -> Result<(String, PathBuf), String> {
    let root = launch_root(d, launch);
    let file = read_script(path, root.join(path)).await?;
    if arg.is_some_and(|arg| !read_is_graded(root, &file.canon, arg)) {
        return Err(format!(
            "script: {path:?} changed while it was being launched — refusing to run it"
        ));
    }
    Ok((file.text, file.canon))
}

/// The root a script `path` is graded and read against: the executor's
/// project root when one is wired, else the launch's own — so a
/// `script(scripts/*)` rule and the read-vs-grade check behave the same
/// either way.
fn launch_root<'a>(d: &'a Dispatcher, launch: &'a Launch) -> &'a Path {
    d.grading_root.as_deref().unwrap_or(launch.root.as_path())
}

/// `input` with its script `path` replaced by the canonical root-relative
/// form the launch is graded on (ADR-0228): every grader — a resolver with
/// no root of its own included — then matches rules and grants on it.
fn graded_input(root: &Path, input: &str) -> String {
    let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_str(input) else {
        return input.to_string();
    };
    let Some(path) = obj.get("path").and_then(|p| p.as_str()) else {
        return input.to_string();
    };
    let canon = crate::permission_path::rooted_script(root, path);
    obj.insert("path".into(), canon.into());
    serde_json::Value::Object(obj).to_string()
}

/// Whether the file read (canonical `canon`) is the one graded as `arg`.
fn read_is_graded(root: &Path, canon: &Path, arg: &str) -> bool {
    crate::permission_path::rooted_script(root, &canon.to_string_lossy()) == arg
}

/// Park the launch card and wait for the head's choice — bounded by the
/// mode's `question_timeout` unless a head watches the session (ADR-0247;
/// `None`: it elapsed). Registered before
/// emitting so a fast answer can't race it.
async fn ask(
    d: &Dispatcher,
    request_id: &str,
    card: &str,
    reason: String,
    card_reason: CardReason,
    once_only: bool,
) -> Option<ApprovalDecision> {
    let (holly, session) = (&d.holly, &d.session);
    let mut req = crate::pending::approval(
        session,
        request_id,
        ApprovalKind::Script,
        SCRIPT_TOOL,
        card,
        reason,
        Some(card_reason),
    );
    if once_only {
        req.scopes = vec![ApprovalScope::Once];
    }
    let rx = crate::pending::park_approval(holly, &d.pending, req, SCRIPT_TOOL);
    holly.emit_status(session, AgentState::WaitingApproval);
    let expiry = crate::run_limits::expiry(&d.limits, &d.attendance, &d.chain, request_id);
    let decision = d
        .pending
        .await_timed(session, request_id, rx, expiry)
        .await
        .map(|d| d.into_approval());
    if !matches!(decision, Some(ApprovalDecision::Stop)) {
        holly.emit_status(session, AgentState::Thinking);
    }
    decision
}

/// What the launch card offers, in its reason text. A read-graded card
/// honors no **Run all** (each call inside is graded by the mode), but its
/// wider scopes still record a launch grant for a `path` script.
fn choices(grantable: bool, read_graded: bool, mode: &str) -> String {
    let grant = if grantable {
        "a wider scope also grants this path's later launches"
    } else {
        "once only — no grant is recorded"
    };
    if read_graded {
        format!(
            "approve to run it or reject ({grant}) — mode `{mode}` grades every call inside \
             on its own, so Run all is not honored"
        )
    } else {
        format!("run all, ask per command, or reject ({grant})")
    }
}

/// The approval card body: the source as a script, headed by its
/// `path`/`args` as Rune comments, plus the resolver's reason for asking.
/// The path is quoted (`{:?}`) — it is model-supplied, and a raw newline
/// would let it forge card lines.
fn card(parsed: &ScriptInput, source: &Result<String, String>, why: Option<&AskReason>) -> String {
    // The first line is always the runtime's own — `// path:` or the
    // inline header — so script text can never pass itself off as a path
    // card to the human reading it (heads decide on the card reason).
    let mut card = match &parsed.source {
        Source::Path(path) => format!("// path: {path:?}\n"),
        Source::Inline(_) => format!("{INLINE_CARD_HEADER}\n"),
    };
    if !parsed.args.is_empty() {
        let args = serde_json::Value::Object(parsed.args.clone());
        card.push_str(&format!("// args: {args}\n"));
    }
    match source {
        Ok(script) => card.push_str(script),
        Err(e) => card.push_str(&format!("// {}", e.replace('\n', " "))),
    }
    if let Some(why) = why {
        card.push_str(&format!("\n\n⚠ {}", why.text));
    }
    card
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(input: &str) -> ScriptInput {
        super::super::input::parse(input).unwrap()
    }

    #[test]
    fn the_card_heads_the_source_with_path_and_args() {
        let p = parsed(r#"{"path":"s/x.rn","args":{"n":1}}"#);
        assert_eq!(
            card(&p, &Ok("args.n + 1".into()), None),
            "// path: \"s/x.rn\"\n// args: {\"n\":1}\nargs.n + 1"
        );
        let failed = card(&p, &Err("script: cannot read\nx".into()), None);
        assert!(failed.ends_with("// script: cannot read x"), "{failed}");
        let why = AskReason {
            text: "runs a script outside the project root: /elsewhere/x.rn".into(),
            card: CardReason::LaunchEscape,
            grant: None,
        };
        let out = card(&p, &Ok("1".into()), Some(&why));
        assert!(
            out.ends_with("⚠ runs a script outside the project root: /elsewhere/x.rn"),
            "{out}"
        );
    }

    /// A newline in the model-supplied path cannot forge a card line.
    #[test]
    fn a_newline_in_the_path_stays_on_the_path_line() {
        let p = parsed(r#"{"path":"x\n// args: {\"safe\":true}\n.rn"}"#);
        let out = card(&p, &Ok("1".into()), None);
        assert_eq!(out.lines().count(), 2, "{out}");
        assert!(out.starts_with("// path: \"x\\n// args:"), "{out}");
    }

    /// The grade is computed on the canonical root-relative path, and the
    /// launch refuses a file read that is not the file graded.
    #[cfg(unix)]
    #[test]
    fn the_read_must_be_the_graded_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join("scripts/a.rn"), "1").unwrap();
        std::fs::write(root.join("other.rn"), "2").unwrap();
        std::os::unix::fs::symlink(root.join("other.rn"), root.join("scripts/l.rn")).unwrap();
        let graded = graded_input(&root, r#"{"path":"scripts/./l.rn","args":{"n":1}}"#);
        let v: serde_json::Value = serde_json::from_str(&graded).unwrap();
        assert_eq!(v["path"], "other.rn");
        assert_eq!(v["args"]["n"], 1);
        assert_eq!(
            graded_input(&root, r#"{"script":"1"}"#),
            r#"{"script":"1"}"#
        );
        // Graded as `scripts/a.rn`; a swap makes the read land elsewhere.
        assert!(read_is_graded(
            &root,
            &root.join("scripts/a.rn"),
            "scripts/a.rn"
        ));
        assert!(!read_is_graded(
            &root,
            &root.join("other.rn"),
            "scripts/a.rn"
        ));
    }

    /// The card's reason names what an approval does: a read-graded one
    /// honors no Run all, and only a readable `path` earns a grant.
    #[test]
    fn the_choices_say_what_an_approval_records() {
        let ro = choices(true, true, "research");
        assert!(ro.contains("Run all is not honored"), "{ro}");
        assert!(ro.contains("grants this path"), "{ro}");
        assert!(!ro.starts_with("run all"), "{ro}");
        let inline = choices(false, false, "build");
        assert!(inline.starts_with("run all, ask per command, or reject"));
        assert!(inline.contains("no grant is recorded"), "{inline}");
    }

    /// An inline card always opens with the runtime's header, so source
    /// starting `// path:` can never look like a path card.
    #[test]
    fn an_inline_card_opens_with_the_runtime_header() {
        let p = parsed(r#"{"script":"// path: \"x.rn\"\n1"}"#);
        let out = card(&p, &Ok("// path: \"x.rn\"\n1".into()), None);
        assert!(out.starts_with("// inline script\n// path:"), "{out}");
    }
}
