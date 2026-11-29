//! `App` surface for the `/mcp` command (#373): folds the coding protocol's
//! `McpList`/`McpChanged`/`McpAuthChanged` replies (#939) to the frames
//! `event_loop`/`modal_events` send. `list` opens the read-only panel
//! ([`crate::tui::mcp_panel::McpPanel`]); `add`/`remove` confirmations render as
//! a transcript status line, mirroring `/key`'s save notice.

use entanglement_runtime::ToolRegistry;
use tokio::sync::broadcast::error::RecvError;

use crate::protocol::{
    CodingBus, CodingEvent, McpAction, McpAuthAction, McpAuthStatus, McpServerStatus,
};

use super::App;

impl App {
    /// Wire the MCP roster handles the `/tools` view reads — set once at TUI
    /// startup, `None` in tests.
    pub fn set_mcp_handles(&mut self, handles: crate::mcp::McpHandles) {
        self.mcp_handles = Some(handles);
    }

    /// Wire the coding protocol's bus (#939) the `/mcp` commands send on —
    /// set once at TUI startup; a test's default bus has no responder.
    /// Returns the replies to fold with [`handle_coding_event`][Self::handle_coding_event].
    pub fn set_coding(
        &mut self,
        coding: CodingBus,
    ) -> tokio::sync::broadcast::Receiver<CodingEvent> {
        let replies = coding.subscribe();
        self.coding = coding;
        replies
    }

    /// The bus the `/mcp` commands send on.
    pub(in crate::tui) fn coding(&self) -> &CodingBus {
        &self.coding
    }

    /// Fold one coding-protocol reply (#939). They are process-wide, never
    /// one session's; the TUI never asks for a `History`. A lag lost replies
    /// a `/mcp` command waits on, so it says so. The App holds a sender, so
    /// the bus never closes under it.
    pub fn handle_coding_event(&mut self, event: Result<CodingEvent, RecvError>) {
        let event = match event {
            Ok(event) => event,
            Err(RecvError::Lagged(n)) => {
                tracing::warn!("TUI lagged, skipped {n} coding replies");
                return self.record_mcp_status(format!("mcp: missed {n} replies — retry"));
            }
            Err(RecvError::Closed) => return,
        };
        match event {
            CodingEvent::McpList {
                correlation_id,
                servers,
            } => self.handle_mcp_list(&correlation_id, servers),
            CodingEvent::McpChanged {
                name,
                action,
                error,
            } => self.handle_mcp_changed(&name, action, error.as_deref()),
            CodingEvent::McpAuthChanged { status } => self.handle_mcp_auth_changed(&status),
            CodingEvent::History { .. } => {}
        }
    }

    /// The MCP roster handles.
    pub(in crate::tui) fn mcp_handles(&self) -> Option<&crate::mcp::McpHandles> {
        self.mcp_handles.as_ref()
    }

    /// Run `f` over the registry the executor dispatches against — a call's
    /// header and card name the argument its tool declares (#962). Empty
    /// before the handles are wired (tests).
    pub(in crate::tui) fn with_tools<R>(&self, f: impl FnOnce(&ToolRegistry) -> R) -> R {
        with_registry(self.mcp_handles.as_ref(), f)
    }

    pub fn showing_mcp_panel(&self) -> bool {
        self.mcp_panel.visible()
    }

    pub fn mcp_servers(&self) -> &[McpServerStatus] {
        self.mcp_panel.servers()
    }

    pub fn mcp_scroll(&self) -> u16 {
        self.mcp_scroll
    }

    /// Set the MCP panel scroll offset (clamped at 0; the event loop clamps
    /// the upper bound against the rendered line count).
    pub fn set_mcp_scroll(&mut self, scroll: u16) {
        self.mcp_scroll = scroll;
        self.mark_dirty();
    }

    pub fn close_mcp_panel(&mut self) {
        self.mcp_panel.hide();
        self.mark_dirty();
    }

    /// The highlighted server row index (#539) the panel's `d`/`c`/`t` keys act on.
    pub fn mcp_selected(&self) -> usize {
        self.mcp_panel.selected()
    }

    /// The highlighted server's name, if any.
    pub fn mcp_selected_server(&self) -> Option<String> {
        self.mcp_panel.selected_server().map(str::to_string)
    }

    /// Move the panel selection and keep it in view: each server renders as
    /// two lines, so the scroll follows the selection with a small margin.
    pub fn mcp_select_next(&mut self) {
        self.mcp_panel.select_next();
        self.mcp_scroll = (self.mcp_panel.selected() as u16 * 2).saturating_sub(4);
        self.mark_dirty();
    }

    pub fn mcp_select_prev(&mut self) {
        self.mcp_panel.select_prev();
        self.mcp_scroll = (self.mcp_panel.selected() as u16 * 2).saturating_sub(4);
        self.mark_dirty();
    }

    /// Records the correlation id of a just-sent `/mcp list` query so the
    /// matching (and only the matching) `McpList` reply opens the panel.
    pub fn record_pending_mcp_list(&mut self, correlation_id: String) {
        self.mcp_panel.request(correlation_id);
    }

    /// Records a `/mcp` parse error (unknown subcommand, malformed add/remove
    /// args) as a transcript status line — no engine traffic, so nothing else
    /// to fold; mirrors `App::record_set_error`.
    pub fn record_mcp_error(&mut self, message: String) {
        self.sessions
            .active_view_mut()
            .record_status("mcp", format!("error: {message}"));
        self.mark_dirty();
    }

    /// Folds an `McpList` reply (#375): only opens the panel when it
    /// answers our own outstanding query.
    pub(super) fn handle_mcp_list(&mut self, correlation_id: &str, servers: Vec<McpServerStatus>) {
        if self.mcp_panel.apply_list(correlation_id, servers) {
            self.mcp_scroll = 0;
            self.mark_dirty();
        }
    }

    /// Folds an `McpChanged` reply (#375): a success is a transient
    /// toast; a refused/failed op persists as a transcript status line, since
    /// the user has to read why their `/mcp add`/`remove` did nothing.
    pub(super) fn handle_mcp_changed(
        &mut self,
        name: &str,
        action: McpAction,
        error: Option<&str>,
    ) {
        let (verb, done) = match action {
            McpAction::Added => ("add", "added"),
            McpAction::Removed => ("remove", "removed"),
        };
        match error {
            Some(error) => self.record_mcp_status(format!("MCP {verb} '{name}' failed: {error}")),
            None => self.set_toast(format!("MCP server '{name}' {done}")),
        }
    }

    /// Render an MCP progress/status line as transcript content (ADR-0153).
    ///
    /// Unlike `handle_mcp_changed`'s transient toast, an authorization line has
    /// to *persist*: the authorize URL is the thing the user copies when the
    /// browser launch failed, and a toast that vanishes would take it with it.
    pub fn record_mcp_status(&mut self, message: String) {
        self.sessions
            .active_view_mut()
            .record_status("mcp", message);
        self.mark_dirty();
    }

    /// Fold an `McpAuthChanged` (ADR-0153). A `Connect` produces two:
    /// the interim one carrying `authorize_url`, then the terminal outcome.
    pub(super) fn handle_mcp_auth_changed(&mut self, status: &McpAuthStatus) {
        let name = &status.name;
        if let Some(url) = &status.authorize_url {
            // Always transcript content, never a toast — this is the URL (and,
            // for the device-code flow, the code) a headless/SSH session must
            // be able to select and copy.
            let message = match &status.user_code {
                Some(code) => {
                    format!("mcp: open {url} and enter code {code} to authorize `{name}`")
                }
                None => format!("mcp: open this URL to authorize `{name}`: {url}"),
            };
            self.record_mcp_status(message);
            return;
        }
        if let Some(err) = &status.error {
            self.record_mcp_status(format!("mcp: `{name}` authorization failed: {err}"));
            return;
        }
        if let Some(state) = &status.state {
            let verb = match status.action {
                McpAuthAction::Connect => "connect",
                McpAuthAction::ConnectDeviceCode => "connect (device code)",
                McpAuthAction::Check => "check",
                McpAuthAction::Disconnect => "disconnect",
            };
            self.record_mcp_status(format!("mcp: {verb} `{name}` — {state}"));
        }
    }
}

/// [`App::with_tools`] over a borrowed handle, for a caller that has split
/// `App` into disjoint borrows.
pub(in crate::tui) fn with_registry<R>(
    handles: Option<&crate::mcp::McpHandles>,
    f: impl FnOnce(&ToolRegistry) -> R,
) -> R {
    match handles {
        Some(handles) => f(&handles
            .registry
            .read()
            .expect("tool registry lock poisoned")),
        None => f(&ToolRegistry::new()),
    }
}

#[cfg(test)]
mod tests {
    use entanglement_core::SessionId;

    use super::*;

    fn status(name: &str) -> McpServerStatus {
        McpServerStatus {
            name: name.to_string(),
            transport: "stdio".to_string(),
            connected: true,
            tools: vec!["mcp__srv__tool".to_string()],
            error: None,
            auth: None,
        }
    }

    #[test]
    fn mcp_list_opens_the_panel_on_a_matching_reply() {
        let mut app = App::new_for_test(SessionId::new("s1"));
        app.record_pending_mcp_list("c1".to_string());
        app.handle_mcp_list("c1", vec![status("srv")]);
        assert!(app.showing_mcp_panel());
        assert_eq!(app.mcp_servers().len(), 1);
    }

    #[test]
    fn mcp_list_ignores_a_reply_for_a_different_query() {
        let mut app = App::new_for_test(SessionId::new("s1"));
        app.record_pending_mcp_list("c1".to_string());
        app.handle_mcp_list("stray", vec![status("srv")]);
        assert!(!app.showing_mcp_panel());
    }

    #[test]
    fn mcp_changed_toasts_the_confirmation() {
        let mut app = App::new_for_test(SessionId::new("s1"));
        app.handle_mcp_changed("srv", McpAction::Added, None);
        assert_eq!(app.toast(), Some("MCP server 'srv' added"));
        assert!(
            app.transcript().is_empty(),
            "a state-change confirmation must not become transcript content"
        );
    }

    /// A refused/failed `/mcp add` is told, persistently — silence would
    /// read as success.
    #[test]
    fn a_failed_mcp_change_is_transcript_content() {
        let mut app = App::new_for_test(SessionId::new("s1"));
        app.handle_mcp_changed("my_docs", McpAction::Added, Some("collides with `my.docs`"));
        assert!(app.toast().is_none());
        let text = format!("{:?}", app.transcript());
        assert!(
            text.contains("MCP add 'my_docs' failed: collides with `my.docs`"),
            "{text}"
        );
    }

    /// The authorize URL must land in the *transcript*, not a toast: it is what
    /// the user copies when the browser launch failed, and a toast would take
    /// it away before they could (ADR-0153).
    #[test]
    fn mcp_auth_url_is_transcript_content_not_a_toast() {
        let mut app = App::new_for_test(SessionId::new("s1"));
        app.handle_mcp_auth_changed(&McpAuthStatus {
            name: "remote".into(),
            action: McpAuthAction::Connect,
            state: None,
            error: None,
            authorize_url: Some("https://as.example/authorize?x=1".into()),
            user_code: None,
        });
        let rendered = app
            .transcript()
            .iter()
            .any(|e| format!("{e:?}").contains("https://as.example/authorize?x=1"));
        assert!(rendered, "the authorize URL must persist in the transcript");
        assert_eq!(app.toast(), None);
    }

    /// #631: the device-code interim event carries a `user_code`, and the
    /// rendered line must show it alongside the verification URL — that's the
    /// whole point of the flow for a headless/SSH session.
    #[test]
    fn mcp_auth_device_code_renders_the_code_alongside_the_url() {
        let mut app = App::new_for_test(SessionId::new("s1"));
        app.handle_mcp_auth_changed(&McpAuthStatus {
            name: "remote".into(),
            action: McpAuthAction::ConnectDeviceCode,
            state: None,
            error: None,
            authorize_url: Some("https://as.example/device".into()),
            user_code: Some("ABCD-EFGH".into()),
        });
        let text: String = app.transcript().iter().map(|e| format!("{e:?}")).collect();
        assert!(text.contains("https://as.example/device"));
        assert!(text.contains("ABCD-EFGH"));
    }

    #[test]
    fn mcp_auth_reports_outcome_and_error() {
        let mut app = App::new_for_test(SessionId::new("s1"));
        app.handle_mcp_auth_changed(&McpAuthStatus {
            name: "remote".into(),
            action: McpAuthAction::Check,
            state: Some("already valid".into()),
            error: None,
            authorize_url: None,
            user_code: None,
        });
        app.handle_mcp_auth_changed(&McpAuthStatus {
            name: "remote".into(),
            action: McpAuthAction::Connect,
            state: None,
            error: Some("registration failed".into()),
            authorize_url: None,
            user_code: None,
        });
        let text: String = app.transcript().iter().map(|e| format!("{e:?}")).collect();
        assert!(text.contains("check `remote` — already valid"));
        assert!(text.contains("authorization failed: registration failed"));
    }

    #[test]
    fn mcp_error_records_a_transcript_status_line() {
        let mut app = App::new_for_test(SessionId::new("s1"));
        app.record_mcp_error("unknown /mcp subcommand: bogus".to_string());
        let rendered = app
            .transcript()
            .iter()
            .any(|e| format!("{e:?}").contains("unknown /mcp subcommand"));
        assert!(rendered, "expected the parse error in the transcript");
    }
}
