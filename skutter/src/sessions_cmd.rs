//! `skutter sessions` (#1108): this directory's past conversations, one row
//! each, keyed by the head id `--resume` takes, most recently active first;
//! plus one notice on stderr when pre-0.9 logs sit in the store.

use std::fmt::Write as _;

use anyhow::Result;

use crate::session_store::{ConversationMeta, SessionStore};

/// Print the listing for `store` (stdout) and its old-layout notice, if any
/// (stderr).
pub(crate) fn print_sessions(store: &SessionStore) -> Result<()> {
    let rows = store.list_conversations()?;
    print!("{}", render_sessions(rows, now_ms()));
    if let Some(notice) = store.legacy_notice()? {
        eprintln!("skutter: {notice}");
    }
    Ok(())
}

/// The listing text for `rows`, relative to `now` (Unix ms).
fn render_sessions(mut rows: Vec<ConversationMeta>, now: u64) -> String {
    let mut out = String::new();
    if rows.is_empty() {
        out.push_str("No sessions found for this directory.\n");
        out.push_str("Start one with:  skutter run --session <id> \"<prompt>\"\n");
        out.push_str("Then resume it:  skutter run --resume <id> \"<prompt>\"\n");
        return out;
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.last_active));
    let _ = writeln!(
        out,
        "{:<28}  {:<10}  {:<16}  {:<8}  {:<8}  {:>4}  {:>4}  DESCRIPTION",
        "ID", "AGENT", "MODEL", "CREATED", "ACTIVE", "SESS", "COMP"
    );
    for r in &rows {
        let _ = writeln!(
            out,
            "{:<28}  {:<10}  {:<16}  {:<8}  {:<8}  {:>4}  {:>4}  {}",
            r.id.0,
            r.agent,
            r.model.as_deref().unwrap_or("default"),
            format_relative(r.created, now),
            format_relative(r.last_active, now),
            r.sessions,
            r.compactions,
            description(r)
        );
    }
    out
}

/// The set name, then the opening prompt, then the fork source — whichever
/// the conversation has.
pub(crate) fn description(r: &ConversationMeta) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.extend(r.name.clone());
    parts.extend(
        r.first_prompt
            .clone()
            .filter(|p| Some(p) != r.name.as_ref()),
    );
    let mut text = parts.join(" — ");
    if let Some(from) = &r.forked_from {
        if !text.is_empty() {
            text.push(' ');
        }
        let _ = write!(text, "(forked from {})", from.0);
    }
    text
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// A Unix-ms timestamp as a compact "time ago" relative to `now` (clamped to
/// `0s ago` if it is ahead of the clock).
fn format_relative(ts_ms: u64, now: u64) -> String {
    let secs = now.saturating_sub(ts_ms) / 1000;
    match secs {
        0..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use entanglement_core::SessionId;

    const NOW: u64 = 10 * 86_400_000;

    fn row(id: &str, last_active: u64) -> ConversationMeta {
        ConversationMeta {
            id: SessionId::new(id),
            conv: SessionId::new(id),
            agent: "build".into(),
            model: None,
            created: NOW - 3 * 86_400_000,
            last_active,
            first_prompt: Some("fix the login bug".into()),
            name: None,
            forked_from: None,
            sessions: 1,
            compactions: 0,
        }
    }

    #[test]
    fn rows_are_most_recent_first_with_counts_and_ages() {
        let mut busy = row("busy-head", NOW - 120_000);
        busy.sessions = 4;
        busy.compactions = 1;
        busy.model = Some("glm-5.3".into());
        let out = render_sessions(vec![row("old", NOW - 7_200_000), busy], NOW);
        let lines: Vec<_> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{out}");
        assert!(lines[0].starts_with("ID "), "{out}");
        assert!(
            lines[0].contains("CREATED") && lines[0].contains("SESS"),
            "{out}"
        );
        assert!(lines[1].starts_with("busy-head "), "{out}");
        for cell in [
            "glm-5.3",
            "3d ago",
            "2m ago",
            "   4     1",
            "fix the login bug",
        ] {
            assert!(lines[1].contains(cell), "{cell}: {out}");
        }
        assert!(
            lines[2].starts_with("old ") && lines[2].contains("2h ago"),
            "{out}"
        );
    }

    #[test]
    fn description_joins_name_prompt_and_fork_source() {
        let mut r = row("a", 0);
        assert_eq!(description(&r), "fix the login bug");
        r.name = Some("login".into());
        r.forked_from = Some(SessionId::new("src"));
        assert_eq!(
            description(&r),
            "login — fix the login bug (forked from src)"
        );
        r.first_prompt = None;
        r.name = None;
        assert_eq!(description(&r), "(forked from src)");
    }

    #[test]
    fn no_rows_explains_how_to_start() {
        let out = render_sessions(Vec::new(), NOW);
        assert!(out.starts_with("No sessions found"), "{out}");
    }
}
