//! Conversation listing (#1108): one [`ConversationMeta`] row per
//! conversation directory, for `skutter sessions` and the TUI resume modal,
//! plus the first-prompt snippet both render.
//!
//! The structure (head, session and compaction counts, name, fork source)
//! comes from the journal's index ([`Index::load`]): the journal, then each
//! session file read backwards down to its last entry, decoding only the
//! lines that can be structural — so a closed conversation costs each
//! file's last line, and an open or crashed one what was written since its
//! last structural entry. Beyond that only the head file is read from the
//! top (up to its `SessionStarted`) and the first root's (up to its first
//! prompt); `last_active` is stat-only.

use std::io::{BufRead, BufReader};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::SystemTime;

use anyhow::{Context, Result};
use entanglement_core::{content_text, InMsg, OutEvent, SessionId};

use super::index::Index;
use super::layout::{session_files, Layout};
use super::line::decode;
use super::{LogPayload, LogRecord, SessionStore};

/// One conversation's listing row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationMeta {
    /// The head — the current main session, the id `--resume` takes.
    pub id: SessionId,
    /// The conversation's own id (its directory, its first root's id).
    pub conv: SessionId,
    /// The head's agent profile, from its `SessionStarted`.
    pub agent: String,
    /// The head's model, from its `SessionStarted` (`None`: provider default).
    pub model: Option<String>,
    /// The first root's start time (Unix ms).
    pub created: u64,
    /// The newest mtime of the conversation's session files (Unix ms).
    pub last_active: u64,
    /// Truncated snippet of the first root's first prompt (#327); `None`
    /// when it has none. See [`first_prompt_snippet`].
    pub first_prompt: Option<String>,
    /// Display name: the latest one set on a root (`SetSessionMeta`).
    pub name: Option<String>,
    /// The session this conversation was forked from (`/fork`).
    pub forked_from: Option<SessionId>,
    /// Every session the conversation holds: roots and sub-agents.
    pub sessions: usize,
    /// How many times the main session was compacted into a successor.
    pub compactions: usize,
}

/// Maximum length (in chars) of a [`ConversationMeta::first_prompt`] snippet
/// before the trailing `…` ellipsis (#327).
pub(super) const FIRST_PROMPT_MAX: usize = 60;

/// Renders a first-prompt snippet for session listings (#327): the leading run
/// of `text`, cut at the first newline, then truncated to ~[`FIRST_PROMPT_MAX`]
/// chars on a word boundary, with a trailing `…` when anything was dropped.
pub fn first_prompt_snippet(text: &str) -> String {
    // A prompt often opens with a whole paragraph; the first raw line is the
    // label. Keep the untrimmed line to measure how much followed it.
    let raw_first_line = text.lines().next().unwrap_or("");
    let first_line = raw_first_line.trim();
    // Anything with content after the first line counts as dropped → ellipsis.
    let has_more = !text[raw_first_line.len()..].trim().is_empty();

    if first_line.chars().count() <= FIRST_PROMPT_MAX {
        return if has_more {
            format!("{first_line}…")
        } else {
            first_line.to_string()
        };
    }

    // Over the budget: cut at the last word boundary within the window so we
    // don't slice a word in half, falling back to a hard char cut if the first
    // word alone already overflows.
    let window: String = first_line.chars().take(FIRST_PROMPT_MAX).collect();
    let cut = window
        .rfind(char::is_whitespace)
        .map(|i| window[..i].trim_end().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(window);
    format!("{cut}…")
}

impl SessionStore {
    /// One row per conversation in this store (#1108), unsorted. A
    /// conversation whose journal or needed file does not read is skipped
    /// with a warning; one with no started main session (a process that died
    /// before its start landed, #1027) is not offered.
    pub fn list_conversations(&self) -> Result<Vec<ConversationMeta>> {
        let layout = self.require_layout()?;
        let mut rows = Vec::new();
        for conv in layout.conversations()? {
            match conversation_row(&layout, &conv) {
                Ok(Some(row)) => rows.push(row),
                Ok(None) => tracing::debug!("Skipping conversation {conv} (no start)"),
                Err(e) => tracing::warn!("Skipping unreadable conversation {conv}: {e:#}"),
            }
        }
        Ok(rows)
    }
}

/// `conv`'s listing row.
fn conversation_row(layout: &Layout, conv: &SessionId) -> Result<Option<ConversationMeta>> {
    let index = Index::load(layout, conv)?;
    let Some(head) = index.head() else {
        return Ok(None);
    };
    let sessions = index.sessions();
    let roots = sessions.iter().filter(|s| index.is_root(s)).count();
    // The opening prompt is the first root's, whatever compactions followed.
    let first = sessions
        .iter()
        .find(|s| index.is_root(s))
        .cloned()
        .unwrap_or_else(|| head.clone());

    let mut start = None;
    let mut first_prompt = None;
    if first == head {
        // One pass over the one file: stop once both are found.
        scan(&layout.session_file(conv, &head)?, |r| {
            start = start.take().or_else(|| head_start(r, &head));
            first_prompt = first_prompt.take().or_else(|| prompt_snippet(r));
            if start.is_some() && first_prompt.is_some() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })?;
    } else {
        scan(&layout.session_file(conv, &head)?, |r| {
            start = head_start(r, &head);
            if start.is_some() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })?;
        // The first root's prompt is a nicety: a missing or bad file leaves
        // the row without it rather than dropping the conversation.
        let path = layout.session_file(conv, &first)?;
        let found = scan(&path, |r| {
            first_prompt = prompt_snippet(r);
            if first_prompt.is_some() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        if let Err(e) = found {
            tracing::debug!("no first prompt for conversation {conv}: {e:#}");
        }
    }
    let Some((agent, model)) = start else {
        return Ok(None);
    };
    Ok(Some(ConversationMeta {
        id: head,
        conv: conv.clone(),
        agent,
        model,
        created: index.started_ts(&first).unwrap_or(0),
        last_active: last_active(&layout.conv_dir(conv)?)?,
        first_prompt,
        name: index.name().map(str::to_string),
        forked_from: index.forked_from().cloned(),
        sessions: sessions.len(),
        compactions: roots.saturating_sub(1),
    }))
}

/// The agent and model of `head`'s start, when `r` is it.
fn head_start(r: &LogRecord, head: &SessionId) -> Option<(String, Option<String>)> {
    match &r.payload {
        LogPayload::Out(OutEvent::SessionStarted {
            session,
            agent,
            model,
            ..
        }) if session == head => Some((agent.clone(), model.clone())),
        _ => None,
    }
}

/// `r`'s snippet when it is a prompt with text.
fn prompt_snippet(r: &LogRecord) -> Option<String> {
    match &r.payload {
        LogPayload::In(InMsg::Prompt { content, .. }) => {
            let text = content_text(content);
            (!text.trim().is_empty()).then(|| first_prompt_snippet(&text))
        }
        _ => None,
    }
}

/// Feed `path`'s records to `f` from the top until it breaks — so a listing
/// reads a file only as far as it needs. A torn final line ends the scan; an
/// undecodable terminated one fails it, naming the file.
fn scan(path: &Path, mut f: impl FnMut(&LogRecord) -> ControlFlow<()>) -> Result<()> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("Failed to open session file: {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .with_context(|| format!("Failed to read session file: {}", path.display()))?;
        if n == 0 || buf.last() != Some(&b'\n') {
            return Ok(());
        }
        let corrupt = || format!("Interior corruption in session file {}", path.display());
        let text = std::str::from_utf8(&buf).with_context(corrupt)?.trim();
        if text.is_empty() {
            continue;
        }
        let line = decode(text).with_context(corrupt)?;
        if f(&line.record).is_break() {
            return Ok(());
        }
    }
}

/// The newest mtime of `dir`'s session files, in Unix ms (0 when none).
fn last_active(dir: &Path) -> Result<u64> {
    Ok(session_files(dir)?
        .iter()
        .filter_map(|(_, p)| std::fs::metadata(p).and_then(|m| m.modified()).ok())
        .max()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64))
}
