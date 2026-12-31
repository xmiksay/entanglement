//! Session listing: one [`SessionMeta`] row per conversation, the
//! first-prompt snippet, and parent/child navigation over a listing.

use std::time::SystemTime;

use anyhow::Result;
use entanglement_core::{content_text, InMsg, OutEvent, SessionId};

use super::index::Index;
use super::layout::{session_files, Layout};
use super::line::read_file;
use super::{LogPayload, SessionStore};

/// Session metadata derived from the log file.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct SessionMeta {
    /// Session ID.
    pub id: SessionId,
    /// Agent profile name.
    pub agent: String,
    /// Model name (if specified).
    pub model: Option<String>,
    /// Creation timestamp (from SessionStarted event).
    pub created: u64,
    /// Last active timestamp (from file mtime).
    pub last_active: u64,
    /// Parent session ID (None for root sessions).
    pub parent: Option<SessionId>,
    /// The session this one succeeds as a compaction successor (ADR-0205).
    /// A session some listed one names here was compacted away, and is not
    /// resumable (ADR-0243).
    pub predecessor: Option<SessionId>,
    /// Whether this is a root session.
    pub root: bool,
    /// Truncated snippet of the first user prompt, for human-readable listings
    /// (#327). `None` when the log carries no `Prompt` (e.g. a session that only
    /// ever received tool results). See [`first_prompt_snippet`].
    pub first_prompt: Option<String>,
    /// Display name set via `SetSessionMeta`, from the log's last
    /// `SessionMetaChanged` record (last write wins — unlike `first_prompt`'s
    /// first-write scan). Preferred over `first_prompt` in listings when set.
    pub name: Option<String>,
}

/// Maximum length (in chars) of a [`SessionMeta::first_prompt`] snippet before
/// the trailing `…` ellipsis (#327).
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
    /// One row per conversation in this store (#1108), keyed by its **head**
    /// — the id `--resume` takes. A conversation whose journal or head file
    /// does not read is skipped with a warning; one with no started main
    /// session (a process that died before its start landed, #1027) is not
    /// offered.
    pub fn list_sessions(&self) -> Result<Vec<SessionMeta>> {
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

/// `conv`'s listing row: the head's agent and model, the first root's
/// start time and first prompt, the conversation's name, and the newest
/// mtime of its session files.
fn conversation_row(layout: &Layout, conv: &SessionId) -> Result<Option<SessionMeta>> {
    let index = Index::load(layout, conv)?;
    let Some(head) = index.head() else {
        return Ok(None);
    };
    let head_records = read_records(&layout.session_file(conv, &head)?)?;
    let Some((agent, model)) = head_records.iter().find_map(|r| match &r.payload {
        LogPayload::Out(OutEvent::SessionStarted {
            session,
            agent,
            model,
            ..
        }) if *session == head => Some((agent.clone(), model.clone())),
        _ => None,
    }) else {
        return Ok(None);
    };
    // The opening prompt is the first root's, whatever compactions followed.
    let first = index.sessions().into_iter().find(|s| index.is_root(s));
    let first = first.unwrap_or_else(|| head.clone());
    let first_records = if first == head {
        head_records
    } else {
        read_records(&layout.session_file(conv, &first)?).unwrap_or_default()
    };
    let first_prompt = first_records.iter().find_map(|r| match &r.payload {
        LogPayload::In(InMsg::Prompt { content, .. }) => {
            let text = content_text(content);
            (!text.trim().is_empty()).then(|| first_prompt_snippet(&text))
        }
        _ => None,
    });
    let dir = layout.conv_dir(conv)?;
    let last_active = session_files(&dir)?
        .iter()
        .filter_map(|(_, p)| std::fs::metadata(p).and_then(|m| m.modified()).ok())
        .max()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64);
    Ok(Some(SessionMeta {
        created: index.started_ts(&first).unwrap_or(0),
        id: head,
        agent,
        model,
        last_active,
        parent: None,
        predecessor: None,
        root: true,
        first_prompt,
        name: index.name().map(str::to_string),
    }))
}

fn read_records(path: &std::path::Path) -> Result<Vec<super::LogRecord>> {
    Ok(read_file(path)?.into_iter().map(|l| l.record).collect())
}

/// Returns all child sessions of the given parent session ID.
#[allow(dead_code)]
pub fn children_of<'a>(sessions: &'a [SessionMeta], parent_id: &SessionId) -> Vec<&'a SessionMeta> {
    sessions
        .iter()
        .filter(|s| s.parent.as_ref() == Some(parent_id))
        .collect()
}

/// Returns the root session ID for the given session ID by walking up the parent chain.
/// Returns the session ID itself if it has no parent (is already a root).
#[allow(dead_code)]
pub fn root_of(sessions: &[SessionMeta], session_id: &SessionId) -> SessionId {
    let mut current_id = session_id.clone();
    let mut visited = std::collections::HashSet::new();

    loop {
        if !visited.insert(current_id.clone()) {
            tracing::warn!("Cycle detected in session parent chain for {}", current_id);
            return session_id.clone();
        }

        let session = sessions.iter().find(|s| s.id == current_id);
        match session.and_then(|s| s.parent.as_ref()) {
            Some(parent_id) => current_id = parent_id.clone(),
            None => return current_id,
        }
    }
}
