mod app;
mod attention;
mod aux_command;
mod cd_command;
mod clipboard;
mod command_args;
mod command_palette;
mod command_specs;
mod commands;
mod cost_command;
mod diff;
mod editor;
mod event;
mod event_loop;
mod export;
mod fork_command;
mod format;
mod hit_test;
mod init_command;
mod input;
mod input_panel;
mod key_dialog;
mod keybindings;
mod markdown;
mod mcp_command;
mod mcp_panel;
mod mention;
mod modal_events;
mod modals;
pub(crate) mod onboarding;
mod progress;
mod selection;
mod session_tree;
mod session_view;
mod sessions;
mod set_command;
mod settings_dialog;
mod settings_events;
mod slash_popup;
mod statusline;
mod stop_command;
mod theme;
mod tool_render;
mod tools_view;
mod transcript;
mod ui;
mod undo_command;
mod wrap;

use anyhow::Result;
use entanglement_core::{AgentCatalog, Holly, SessionId};
use ratatui::{
    backend::CrosstermBackend,
    crossterm::{
        event::{
            DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
            EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags,
            PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
        },
        execute,
        terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
    },
    Terminal,
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::ModelInfo;
use app::App;
use attention::Attention;
use entanglement_provider::{Catalog, HttpClient};
use event::Event;
use event_loop::handle_event;

#[allow(clippy::too_many_arguments)]
pub async fn tui(
    holly: &Holly,
    mut holly_sub: tokio::sync::broadcast::Receiver<entanglement_core::OutEvent>, // subscribed pre-bootstrap-`Spawn` by the caller (#598)
    initial_session: SessionId,
    model_info: ModelInfo,
    provider_name: String,
    catalog: Catalog,
    agents: std::sync::Arc<std::sync::RwLock<AgentCatalog>>,
    agent_models: std::sync::Arc<std::sync::Mutex<crate::config::agent_models::AgentModelStore>>,
    agent_generation: std::sync::Arc<
        std::sync::Mutex<crate::config::agent_generation::AgentGenerationStore>,
    >,
    aux_models: std::sync::Arc<std::sync::Mutex<crate::aux_llm::AuxModelStore>>,
    mut reload_rx: tokio::sync::mpsc::UnboundedReceiver<crate::watch::ReloadNotice>,
    root: std::path::PathBuf,
    http_client: HttpClient,
    configured_editor: Option<String>,
    tui_config: crate::config::TuiConfig,
    mcp_handles: crate::mcp::McpHandles,
    coding: crate::protocol::CodingBus, // `/mcp`'s frames + replies (#939)
    // The shared ADR-0196 §2-3 pinned-mode/discovered-tool-set handle (#560
    // P9, ADR-0199 part 3) — the same `Arc` the tool executor and the
    // resolver closures in `boot.rs` read/write. `/tools`' status column
    // reads it; nothing else in the TUI does.
    advertising_state: std::sync::Arc<crate::tool_advertising::AdvertisingState>,
    launch_mode: crate::session_store::LaunchMode,
    user_commands: crate::slash_commands::LiveCommands,
) -> Result<()> {
    setup_panic_handler();

    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    enable_raw_mode()?;
    let _ = execute!(
        stdout,
        PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
        )
    );
    // Mouse capture lets the wheel scroll the chat and blocks become clickable.
    // The trade-off is losing native text selection (use Shift+drag), so
    // `tui.mouse: false` opts out. Starts captured — the flag's default — and
    // `apply_tui_config` below releases it on an opt-out.
    let _ = execute!(stdout, EnableMouseCapture);
    let mut attention = Attention::new(false);
    editor::apply_tui_config(&mut stdout, &mut attention, &tui_config);
    // Focus reporting lets attention signals mute while the terminal is focused
    // (issue #14). Best-effort: many terminals never report it, and we default to
    // signalling in that case.
    let _ = execute!(stdout, EnableFocusChange);
    // Bracketed paste (#A2): without it, a terminal paste is indistinguishable
    // from very fast typing, so each embedded newline fires the Enter-to-send
    // binding — one paste submits N times. With it, crossterm delivers the
    // whole paste as one `Event::Paste` instead of a flood of key events.
    let _ = execute!(stdout, EnableBracketedPaste);
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let (event_tx, mut event_rx) = mpsc::channel(128);
    let crossterm_handle = event::spawn_crossterm_task(event_tx.clone());
    // External SIGINT safety net (ADR-0087): in raw mode Ctrl+C is delivered
    // as a key event (ISIG suppressed), so this only fires for an out-of-band
    // `kill -INT` — routing it through the same two-stage quit path so the
    // terminal is always restored instead of left "half killed". The handle is
    // aborted (and SIGINT reset to default) after `restore_terminal` so the
    // post-TUI shutdown in `main` stays interruptible by a second Ctrl+C.
    let sigint_handle = event::spawn_sigint_task(event_tx.clone());

    // Registry-driven entry-agent roster (#119): the `/agent` picker lists every
    // entry agent (`mode ∈ {primary, all}`) — a `subagent` leaf like `explore` is
    // a spawn target, never a manual entry agent. The mode is carried through so
    // the Tab cycle can narrow to `primary` only (#322). Ordered by the
    // registry's stable `iter` (name-sorted).
    let secret_env = catalog.key_envs(); // scrubbed from the status command (#164)
    let entry_profiles = entry_profiles_from(&agents.read().unwrap());
    let mut app = App::new(initial_session, catalog, entry_profiles);
    app.set_model_info(model_info);
    app.set_active_provider(provider_name);
    app.set_agent_models(agent_models);
    app.set_agent_generation(agent_generation);
    app.set_aux_models(
        aux_models,
        crate::config::aux_models::AuxModelsPath::managed(),
    );
    app.set_http_client(http_client);
    app.set_configured_editor(configured_editor);
    app.set_launch_mode(launch_mode);
    app.set_mcp_handles(mcp_handles);
    let mut coding_sub = app.set_coding(coding);
    app.set_advertising_state(advertising_state);
    app.slash_mut().set_user_commands(user_commands.clone());
    app.init_head_context(root.clone());
    let config_root = root.clone();
    app.set_session_store(crate::user_dirs::session_store(&root));
    app.set_user_layers(crate::inspect::UserLayers::from_env());
    app.set_statusline_config(tui_config.statusline.clone());
    app.apply_appearance(&tui_config, app::appearance::no_color_env(), true);
    app.set_status_refresh(statusline::spawn_probe(root.clone(), event_tx.clone()));
    app.set_status_command_runner(statusline::command::spawn_runner(
        event_tx.clone(),
        secret_env,
    ));
    mention::spawn_index_build(root, event_tx.clone()); // off the critical path, #678

    const FRAME_INTERVAL: Duration = Duration::from_millis(33);
    let mut last_draw = Instant::now();
    let mut first_frame_drawn = false;

    loop {
        app.tick_thinking();
        // Disarm a pending two-stage quit once its window elapses (ADR-0087) so
        // the "press again" hint disappears promptly, not only on the next key.
        if app.quit_pending_expired() {
            app.clear_quit_pending();
            app.mark_dirty();
        }
        // Same eager expiry for the transient info-line toast.
        if app.toast_expired() {
            app.clear_toast();
        }
        if app.is_dirty() {
            let wait = FRAME_INTERVAL.saturating_sub(last_draw.elapsed());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            app.sync_status_command(); // a no-op unless the payload changed
            terminal.draw(|f| ui::draw(f, &mut app))?;
            if !first_frame_drawn {
                first_frame_drawn = true;
                crate::logging::startup_mark("tui first frame");
            }
            last_draw = Instant::now();
        }

        if app.leader_handler().check_timeout() {
            app.mark_dirty();
        }

        tokio::select! {
            biased;
            Some(ev) = event_rx.recv() => {
                if handle_event(&mut app, holly, &mut attention, ev).await? {
                    break;
                }
            }
            recv = tokio::time::timeout(Duration::from_millis(50), holly_sub.recv()) => match recv {
                Ok(Ok(event)) => dispatch_engine_event(&mut app, &mut attention, holly, event),
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                    tracing::warn!("TUI lagged, skipped {n} engine events");
                    app.engine_events_lagged();
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_) => {}
            },
            Ok(event) = coding_sub.recv() => app.handle_coding_event(event),
            // The definitions watcher (#329) reloaded: refresh the `/agent`
            // picker + Tab-cycle roster from the fresh registry and surface a
            // status line, matching the `/key`/`/model` status pattern.
            // The `tui:` block re-applies on every content change, even when
            // the definitions reload failed (#785).
            msg = reload_rx.recv() => {
                if let Some(notice) = msg {
                    let reloaded = crate::slash_commands::reload_on(&user_commands, notice, || {
                        crate::slash_commands::load_registry(&config_root)
                    });
                    if editor::apply_reload(&mut terminal, &mut attention, &mut app, &config_root, reloaded) {
                        let fresh = entry_profiles_from(&agents.read().unwrap());
                        app.refresh_profiles(fresh);
                    }
                    app.mark_dirty();
                }
            }
        }

        if drain_terminal_events(&mut event_rx, &mut app, holly, &mut attention).await? {
            break;
        }
        drain_engine_events(&mut holly_sub, &mut app, &mut attention, holly);

        // A command/action may have requested a terminal-owning effect (open
        // `$EDITOR`, export). Run it here — the loop owns the `Terminal` — and
        // keep the session alive on failure rather than propagating.
        if let Some(effect) = app.take_pending_effect() {
            if let Err(e) = editor::run_effect(&mut terminal, &mut app, effect) {
                tracing::error!("external editor / export failed: {e:#}");
            }
            app.mark_dirty();
        }
    }

    restore_terminal(&mut terminal)?;

    // Abort the crossterm reader (#545 — it would otherwise keep consuming
    // stdin after the terminal is handed back) and the external-SIGINT task,
    // then reset SIGINT to its default disposition (terminate):
    // `tokio::signal::ctrl_c()`'s handler is process-global and outlives the
    // future it's dropped from, so without this a Ctrl+C during `main`'s
    // post-TUI shutdown would be swallowed — leaving only `kill -9`.
    crossterm_handle.abort();
    sigint_handle.abort();
    reset_sigint_to_default();

    Ok(())
}

/// The `/agent` picker + Tab-cycle roster derived from a [`AgentCatalog`]
/// snapshot: every registered agent (ADR-0207 §4 retires the primary/
/// subagent/all `mode` distinction — any agent may be a session root, so
/// there is no more leaf-only profile to exclude here). Shared by the
/// startup build and the definitions-watcher reload arm (#329) so both derive
/// the roster identically.
fn entry_profiles_from(registry: &AgentCatalog) -> Vec<app::AgentInfo> {
    registry
        .iter()
        .map(|p| app::AgentInfo {
            name: p.name.clone(),
            description: p.description.clone(),
        })
        .collect()
}

/// Reset the `SIGINT` disposition to its OS default (terminate the process).
///
/// `tokio::signal::ctrl_c()` registers a process-global signal handler (via
/// `signal-hook-registry`) that persists for the lifetime of the program — it is
/// **not** removed when the `ctrl_c()` future is dropped or its task aborted.
/// After the TUI loop exits and the terminal is restored, `main` tears down the
/// engine + persistence; if that stalls, the user's Ctrl+C must terminate the
/// process. Without this reset tokio's lingering handler swallows the signal,
/// leaving `kill -9` as the only escape.
///
/// Direct `libc::signal` is the lean, dependency-clean way to undo the tokio
/// registration (`signal_hook::cleanup` would re-add a dependency). Best-effort:
/// a failure is logged, not fatal — the worst case is the pre-ADR-0087 state
/// where a stall needs `kill -9`.
fn reset_sigint_to_default() {
    // SAFETY: `SIG_DFL`/`signal` are async-signal-safe; restoring the default
    // SIGINT disposition has no preconditions. This runs single-threaded at the
    // tail of the TUI shutdown, outside any signal handler.
    #[cfg(unix)]
    unsafe {
        const SIGINT: libc::c_int = 2;
        if libc::signal(SIGINT, libc::SIG_DFL) == libc::SIG_ERR {
            tracing::warn!("failed to reset SIGINT to default disposition");
        }
    }
}

fn setup_panic_handler() {
    std::panic::set_hook(Box::new(|_| {
        let _ = disable_raw_mode();
        // Disable mouse capture / bracketed paste unconditionally — harmless
        // if never enabled — so a crash never leaves the terminal eating
        // mouse input or wrapping every paste in the bracket markers.
        let _ = execute!(
            std::io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            DisableFocusChange,
            LeaveAlternateScreen,
            PopKeyboardEnhancementFlags
        );
    }));
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    let _ = execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        DisableBracketedPaste,
        DisableFocusChange,
        LeaveAlternateScreen,
        PopKeyboardEnhancementFlags
    );
    terminal.show_cursor()?;
    Ok(())
}

async fn drain_terminal_events(
    event_rx: &mut mpsc::Receiver<Event>,
    app: &mut App,
    holly: &Holly,
    attention: &mut Attention,
) -> Result<bool> {
    while let Ok(ev) = event_rx.try_recv() {
        if handle_event(app, holly, attention, ev).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn drain_engine_events(
    holly_sub: &mut tokio::sync::broadcast::Receiver<entanglement_core::OutEvent>,
    app: &mut App,
    attention: &mut Attention,
    holly: &Holly,
) {
    use tokio::sync::broadcast::error::TryRecvError;
    loop {
        match holly_sub.try_recv() {
            Ok(event) => dispatch_engine_event(app, attention, holly, event),
            Err(TryRecvError::Lagged(_)) => app.engine_events_lagged(),
            Err(_) => break,
        }
    }
}

/// Routes one engine event to the UI, first letting the attention layer ring the
/// bell / raise a desktop notification on a signal-worthy `Status` transition
/// (issue #14). A card event first learns lineage its view missed (ADR-0242).
fn dispatch_engine_event(
    app: &mut App,
    attention: &mut Attention,
    holly: &Holly,
    event: entanglement_core::OutEvent,
) {
    attention.observe(&event, &mut std::io::stdout());
    app.learn_lineage(&event, |s| holly.predecessors_of(s));
    app.handle_out_event(event);
}

#[cfg(test)]
mod tests {
    use super::modal_events::handle_mouse;
    use super::*;
    use entanglement_core::{EngineConfig, Holly, SessionId};
    use ratatui::crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};

    fn wheel(kind: MouseEventKind) -> MouseEvent {
        MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::empty(),
        }
    }

    fn engine() -> Holly {
        Holly::spawn(EngineConfig::default())
    }

    #[tokio::test]
    async fn wheel_moves_modal_selection_not_chat() {
        let mut app = App::new_for_test(SessionId::new("s1"));
        let holly = engine();
        app.create_session();
        app.create_session();
        // Give the active transcript headroom so a chat scroll *would* freeze
        // auto-follow — proving the wheel didn't touch it.
        app.set_viewport_metrics(20, 5);
        app.toggle_sessions_modal();

        let before = app.sessions_modal_state().selected();
        handle_mouse(&mut app, &holly, wheel(MouseEventKind::ScrollUp)).await;
        let after = app.sessions_modal_state().selected();

        assert_ne!(before, after, "wheel should move the modal selection");
        assert!(
            app.auto_follow(),
            "chat must not scroll while a modal is open"
        );
    }

    #[tokio::test]
    async fn wheel_scrolls_chat_when_no_modal_open() {
        let mut app = App::new_for_test(SessionId::new("s1"));
        let holly = engine();
        app.set_viewport_metrics(20, 5);
        handle_mouse(&mut app, &holly, wheel(MouseEventKind::ScrollUp)).await;
        assert!(
            !app.auto_follow(),
            "wheel up should scroll (freeze) the chat when no modal is open"
        );
    }

    /// Regression for #598: a subscribe-after-send race in the TUI bootstrap
    /// let the session task's `SessionStarted`/initial `AgentChanged` race
    /// ahead of `tui()`'s `holly.subscribe()`, permanently stranding the badge
    /// on `SessionView`'s hardcoded `"build"` default. `heads.rs` now
    /// subscribes before sending the bootstrap identity-binding `Spawn` (the
    /// agent-switch message this used to race did the same lazy-create thing
    /// `SetAgent` did before ADR-0207 §9 retired it) and threads that receiver
    /// into `tui()` — proven here by subscribing first, sending `Spawn`, then
    /// sleeping past the window the bug lived in before ever draining.
    #[tokio::test]
    async fn early_subscribe_survives_the_bootstrap_spawn_race() {
        use entanglement_core::{Agent, InMsg};

        let mut cfg = EngineConfig::default();
        cfg.agents.insert(Agent {
            name: "plan".into(),
            description: String::new(),
            system_prompt: "Plan only.".into(),
            model: None,
            provider: None,
            default_mode: None,
            disallowed_tools: Vec::new(),
        });
        let holly = Holly::spawn(cfg);
        let sid = SessionId::new("s1");

        let mut holly_sub = holly.subscribe();
        holly
            .send(InMsg::Spawn {
                session: sid.clone(),
                parent: None,
                predecessor: None,
                agent: "plan".into(),
                prompt: String::new(),
                user: None,
                model: None,
                mode: None,
                workdir: None,
            })
            .await
            .unwrap();

        // Give the session task every chance to race ahead before we drain —
        // exactly the pre-`subscribe()` window the bug lived in.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let mut app = App::new_for_test(sid);
        while let Ok(event) = holly_sub.try_recv() {
            app.handle_out_event(event);
        }

        assert_eq!(
            app.agent(),
            "plan",
            "an early subscription must not lose the bootstrap Spawn's AgentChanged"
        );
    }
}
