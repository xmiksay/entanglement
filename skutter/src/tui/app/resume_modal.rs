//! The resume modal: listing, navigating, restoring and deleting past
//! conversations (#1108), one row each by head id.

use entanglement_core::SessionId;
use ratatui::widgets::ListState;

use crate::session_store::{ConversationMeta, SessionStore};
use entanglement_runtime::session_store::LogRecord;

use super::App;

impl App {
    /// The injected session-log store (#747).
    pub(crate) fn session_store(&self) -> &SessionStore {
        &self.session_store
    }

    pub fn showing_resume_modal(&self) -> bool {
        self.showing_resume_modal
    }

    pub fn resume_state(&mut self) -> &mut ListState {
        &mut self.resume_state
    }

    pub fn toggle_resume_modal(&mut self) {
        self.showing_resume_modal = !self.showing_resume_modal;
        if self.showing_resume_modal {
            // The same store `d` deletes from (and the startup prune sweeps),
            // so the modal lists exactly the logs a `d` press can reach.
            if let Ok(mut sessions) = self.session_store.list_conversations() {
                // One row per conversation, by head id, most-recent first.
                sessions.sort_by_key(|s| std::cmp::Reverse(s.last_active));
                self.available_sessions = sessions;
            }
            // Pre-0.9 logs are never listed or touched: one status line says
            // they are there (#1108).
            if let Ok(Some(notice)) = self.session_store.legacy_notice() {
                self.set_toast(notice);
            }
            self.resume_state
                .select(if self.available_sessions.is_empty() {
                    None
                } else {
                    Some(0)
                });
        }
        self.mark_dirty();
    }

    pub fn close_resume_modal(&mut self) {
        self.showing_resume_modal = false;
        self.mark_dirty();
    }

    /// Rebuilds and switches to a session's view from persisted records,
    /// restoring its full visible transcript.
    pub fn restore_session(&mut self, id: SessionId, records: &[LogRecord]) {
        self.sessions.restore_from_records(id, records);
        self.mark_dirty();
    }

    pub fn resume_next(&mut self) {
        if self.available_sessions.is_empty() {
            return;
        }
        if let Some(selected) = self.resume_state.selected() {
            let next = (selected + 1) % self.available_sessions.len();
            self.resume_state.select(Some(next));
        }
    }

    pub fn resume_prev(&mut self) {
        if self.available_sessions.is_empty() {
            return;
        }
        if let Some(selected) = self.resume_state.selected() {
            let prev = if selected == 0 {
                self.available_sessions.len() - 1
            } else {
                selected - 1
            };
            self.resume_state.select(Some(prev));
        }
    }

    /// Page the resume-modal selection forward by `n`, clamping at the last
    /// resumable session (no wrap).
    pub fn resume_page_down(&mut self, n: usize) {
        if self.available_sessions.is_empty() {
            return;
        }
        if let Some(selected) = self.resume_state.selected() {
            let last = self.available_sessions.len() - 1;
            self.resume_state.select(Some((selected + n).min(last)));
        }
    }

    /// Page the resume-modal selection backward by `n`, clamping at the first
    /// resumable session.
    pub fn resume_page_up(&mut self, n: usize) {
        if self.available_sessions.is_empty() {
            return;
        }
        if let Some(selected) = self.resume_state.selected() {
            self.resume_state.select(Some(selected.saturating_sub(n)));
        }
    }

    pub fn available_sessions(&self) -> &[ConversationMeta] {
        &self.available_sessions
    }

    #[cfg(test)]
    pub(crate) fn set_available_sessions_for_test(&mut self, sessions: Vec<ConversationMeta>) {
        self.available_sessions = sessions;
    }

    pub fn selected_resume_session(&self) -> Option<ConversationMeta> {
        self.resume_state
            .selected()
            .and_then(|i| self.available_sessions.get(i).cloned())
    }

    /// Delete the session highlighted in the **sessions modal** (Issue 4, Phase
    /// 4.1). The modal lists the *live* set (sessions with an in-memory view),
    /// so this refuses a live id with a status line rather than deleting its
    /// on-disk log underneath it. A past/non-live id is deleted from disk and
    /// its view (if any still hangs around) is left alone — the live set is the
    /// source of truth, not the on-disk log. The modal stays open.
    pub fn delete_session_from_modal(&mut self) {
        let Some(id) = self.modal_selected_session_id() else {
            return;
        };
        // Live-set guard: never delete a session the engine still holds. The
        // modal's `order` is the live set (`SessionRegistry::order`).
        let is_live = self.sessions().iter().any(|(sid, _)| **sid == id);
        if is_live {
            // Toast, not a transcript line: the modal covers the transcript, so
            // the info line is the only visible feedback surface.
            self.set_toast("cannot delete a live session".to_string());
            return;
        }
        match self.delete_conversation(&id) {
            Ok(()) => self.set_toast(format!("deleted conversation {}", id.0)),
            Err(e) => self.set_toast(format!("could not delete {}: {e:#}", id.0)),
        }
    }

    /// Delete the conversation `id` heads, refused while any of its sessions
    /// is in this TUI's live set (its view would be orphaned) or a writer —
    /// here or in another skutter — holds it (#1108).
    fn delete_conversation(&self, id: &SessionId) -> anyhow::Result<()> {
        let live = self.sessions();
        self.session_store
            .delete_unless_live(id, |s| live.iter().any(|(sid, _)| *sid == s))
    }

    /// Delete the conversation highlighted in the **resume modal** (Issue 4,
    /// Phase 4.1). The modal lists every conversation on disk, this TUI's own
    /// included, so the delete is refused — with a status line — for one with
    /// a live session here or one another skutter has open (#1108). A deleted
    /// entry is dropped from the modal's list and the selection clamped; the
    /// modal stays open so several can be deleted in a row.
    pub fn delete_resume_session(&mut self) {
        let Some(meta) = self.selected_resume_session() else {
            return;
        };
        let id = meta.id.clone();
        match self.delete_conversation(&id) {
            Ok(()) => {
                // Drop the deleted entry from the modal list and clamp the
                // selection so the highlight stays in range.
                self.available_sessions.retain(|s| s.id != id);
                if let Some(selected) = self.resume_state.selected() {
                    if selected >= self.available_sessions.len()
                        && !self.available_sessions.is_empty()
                    {
                        self.resume_state
                            .select(Some(self.available_sessions.len() - 1));
                    } else if self.available_sessions.is_empty() {
                        self.resume_state.select(None);
                    }
                }
                self.set_toast(format!("deleted conversation {}", id.0));
            }
            Err(e) => self.set_toast(format!("could not delete {}: {e:#}", id.0)),
        }
    }
}
