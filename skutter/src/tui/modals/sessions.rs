use std::fmt::Write as _;

use ratatui::{
    layout::{Alignment, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph},
    Frame,
};

use super::centered_rect;
use crate::tui::app::App;
use crate::tui::format::format_rollup;
use crate::tui::theme::Slot;

pub fn draw_profile_picker(f: &mut Frame, app: &mut App) {
    let theme = app.theme();
    let profiles = app.available_profiles().to_vec();
    let items: Vec<ListItem> = profiles
        .iter()
        .map(|p| {
            let color = app.profile_color_for(&p.name);
            ListItem::new(Line::from(vec![
                Span::styled("[", Style::default().dim()),
                Span::styled(&p.name, Style::default().fg(color).bold()),
                Span::styled("]", Style::default().dim()),
                Span::raw(" "),
                Span::styled(&p.description, Style::default().dim()),
            ]))
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Agents (read-only, fixed per session; Esc/Enter to close)"),
        )
        .highlight_style(theme.selection());

    let area = centered_rect(60, 40, f.area());
    app.set_profile_picker_rect(area);
    f.render_widget(Clear, area);
    f.render_stateful_widget(list, area, app.profile_picker_state());
}

/// `/mode` picker (#560 P12, ADR-0207 §12): the four built-in permission
/// modes, current one pre-selected, `Enter` sends a live `InMsg::SetMode` —
/// unlike the read-only `/agent` picker above.
pub fn draw_mode_picker(f: &mut Frame, app: &mut App) {
    let theme = app.theme();
    let modes = app.available_modes().to_vec();
    let current = app.mode().to_string();
    let items: Vec<ListItem> = modes
        .iter()
        .map(|m| {
            let marker = if m.name == current { "▸ " } else { "  " };
            ListItem::new(Line::from(vec![
                Span::raw(marker),
                Span::styled("[", Style::default().dim()),
                Span::styled(&m.name, Style::default().bold()),
                Span::styled("]", Style::default().dim()),
                Span::raw(" "),
                Span::styled(&m.description, Style::default().dim()),
            ]))
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Switch Permission Mode (Esc to close, Enter to switch)"),
        )
        .highlight_style(theme.selection());

    let area = centered_rect(70, 40, f.area());
    app.set_mode_picker_rect(area);
    f.render_widget(Clear, area);
    f.render_stateful_widget(list, area, app.mode_picker_state());
}

pub fn draw_sessions_modal(f: &mut Frame, app: &mut App) {
    let theme = app.theme();
    let active = app.active_session_id().clone();
    // Tree-ordered with depth (session_tree.rs): rows nest under their parent,
    // and the modal's ListState index matches this same ordering.
    let sessions_vec = app.sessions_with_depth();

    // Wall clock (ms) for the live spawn-duration of in-flight sub-agents (#89).
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let rows: Vec<ListItem> = sessions_vec
        .into_iter()
        .map(|(id, view, depth)| {
            let indent = "  ".repeat(depth);
            let marker = if *id == active { "▸ " } else { "  " };
            let color = app.profile_color_for(view.agent());
            // A set display name beats the short id as the row title (#name).
            let title = view
                .name()
                .map(str::to_string)
                .unwrap_or_else(|| crate::tui::format::short_id(id));
            let mut spans = vec![
                Span::raw(format!("{}{}", indent, marker)),
                Span::styled(title, Style::default().bold()),
                Span::raw(" "),
                Span::styled("[", Style::default().dim()),
                Span::styled(view.agent().to_string(), Style::default().fg(color).bold()),
                Span::styled("]", Style::default().dim()),
                Span::raw(format!(" {:?}", view.state())),
            ];
            if view.is_waiting_approval() {
                spans.push(Span::styled(" ⏳ approval", theme.fg(Slot::Warning)));
            }
            // A parked `ask_user` question deserves the same visibility as a
            // parked approval — they are distinct waits (#488).
            if view.is_asking() {
                spans.push(Span::styled(" ❓ question", theme.fg(Slot::Accent)));
            }
            // `/fork` lineage (#786): a fork is a root, so the tree shows no edge.
            if let Some(source) = view.forked_from() {
                spans.push(Span::styled(
                    format!(" ⑂ forked from {}", crate::tui::format::short_id(source)),
                    theme.fg(Slot::Muted),
                ));
            }
            // Inline description, dimmed (#327's resume-list idiom): the live
            // action when set, else the first-prompt snippet.
            if let Some(desc) = view.action().or_else(|| view.first_prompt()) {
                spans.push(Span::styled(format!("  {desc}"), Style::default().dim()));
            }
            // Fan-out cost rollup (#560): shown only when this session has
            // spawned descendants with their own usage, since otherwise the
            // rollup is identical to the row's own totals and would just be
            // noise on every leaf session.
            let rollup = app.usage_rollup(id);
            if rollup.input_tokens > view.input_tokens()
                || rollup.output_tokens > view.output_tokens()
            {
                spans.push(Span::styled(
                    format!(
                        "  Σ {}",
                        format_rollup(rollup.input_tokens, rollup.output_tokens, rollup.cost_usd)
                    ),
                    theme.fg(Slot::Muted),
                ));
            }
            // Sub-agents (depth > 0) show their spawn duration: live while
            // running, fixed once ended (#89, ADR-0026).
            if depth > 0 {
                if let Some(secs) = view.elapsed_secs(now_ms) {
                    let (glyph, style) = if view.has_ended() {
                        (" ✓ ", Style::default().dim())
                    } else {
                        (" ⏱ ", theme.fg(Slot::Accent))
                    };
                    spans.push(Span::styled(format!("{glyph}{secs}s"), style));
                }
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let list = List::new(rows)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Sessions (Enter: switch, n: new, Esc: close)"),
        )
        .highlight_style(theme.selection());

    let area = centered_rect(60, 40, f.area());
    app.set_sessions_modal_rect(area);
    f.render_widget(Clear, area);
    f.render_stateful_widget(list, area, app.sessions_modal_state());
}

pub fn draw_model_picker(f: &mut Frame, app: &mut App) {
    let theme = app.theme();
    let available_models = app.available_models().to_vec();
    let mut items = Vec::new();
    let mut model_list_indices = Vec::new();
    let mut global_model_index = 0;

    for (provider, model_list) in &available_models {
        items.push(ListItem::new(Line::from(vec![Span::styled(
            format!("{}:", provider),
            theme.fg(Slot::Accent).bold(),
        )])));

        for model in model_list {
            model_list_indices.push(items.len());
            let is_selected = app.model_picker_state().selected() == Some(global_model_index);
            let prefix = if is_selected { "▸ " } else { "  " };
            items.push(ListItem::new(Line::from(vec![
                Span::raw(prefix),
                Span::styled(model, Style::default()),
            ])));
            global_model_index += 1;
        }

        items.push(ListItem::new(Line::from("")));
    }

    let list_index = app
        .model_picker_state()
        .selected()
        .and_then(|i| model_list_indices.get(i).copied());

    let mut list_state = ratatui::widgets::ListState::default();
    list_state.select(list_index);

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Select Model (Esc to close, Enter: display only — restart to apply)"),
        )
        .highlight_style(theme.selection());

    let area = centered_rect(50, 50, f.area());
    app.set_model_picker_rect(area);
    f.render_widget(Clear, area);
    f.render_stateful_widget(list, area, &mut list_state);

    let hint = Paragraph::new("Runtime switching requires engine extension (see issue #12)")
        .style(theme.fg(Slot::Warning).dim())
        .alignment(Alignment::Center);
    let hint_area = Rect {
        x: area.x,
        y: area.bottom().saturating_sub(3),
        width: area.width,
        height: 3,
    };
    f.render_widget(hint, hint_area);
}

pub fn draw_resume_modal(f: &mut Frame, app: &mut App) {
    let theme = app.theme();
    let sessions = app.available_sessions().to_vec();
    let items: Vec<ListItem> = sessions
        .iter()
        .map(|meta| {
            let id_string = meta.id.to_string();
            let agent_string = meta.agent.clone();
            let model_string = meta.model.as_deref().unwrap_or("default").to_string();
            let mut spans = vec![
                Span::styled(id_string, Style::default().bold()),
                Span::raw(" "),
                Span::styled("[", Style::default().dim()),
                Span::styled(agent_string, theme.fg(Slot::Accent).bold()),
                Span::styled("]", Style::default().dim()),
                Span::raw(format!(" {}", model_string)),
            ];
            // A conversation's size (#1108): its sessions beyond the head
            // (sub-agents, compacted-away roots) and its compactions.
            if meta.sessions > 1 || meta.compactions > 0 {
                let mut size = format!(" · {} sessions", meta.sessions);
                if meta.compactions > 0 {
                    let _ = write!(size, ", {} compacted", meta.compactions);
                }
                spans.push(Span::styled(size, theme.fg(Slot::Muted)));
            }
            // Description after id/agent/model, dimmed (#327): the set name,
            // the first prompt and the fork source, as `skutter sessions`.
            let description = crate::sessions_cmd::description(meta);
            if !description.is_empty() {
                spans.push(Span::styled(
                    format!("  {description}"),
                    Style::default().dim(),
                ));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Resume Conversation (Enter: select, d: delete, Esc: close)"),
        )
        .highlight_style(theme.selection());

    let area = centered_rect(60, 40, f.area());
    app.set_resume_modal_rect(area);
    f.render_widget(Clear, area);
    f.render_stateful_widget(list, area, app.resume_state());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_store::ConversationMeta;
    use entanglement_core::SessionId;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn resume_modal_shows_first_prompt_snippet() {
        let sid = SessionId::new("abc123");
        let mut app = App::new_for_test(sid.clone());
        app.set_available_sessions_for_test(vec![ConversationMeta {
            id: sid.clone(),
            conv: sid,
            agent: "build".to_string(),
            model: Some("glm-5.2".to_string()),
            created: 0,
            last_active: 0,
            first_prompt: Some("fix the login bug".to_string()),
            name: None,
            forked_from: Some(SessionId::new("src")),
            sessions: 3,
            compactions: 1,
        }]);

        let mut terminal = Terminal::new(TestBackend::new(200, 10)).unwrap();
        terminal.draw(|f| draw_resume_modal(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let rendered: String = (0..10)
            .map(|y| {
                (0..200)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            rendered.contains("fix the login bug"),
            "resume modal should render the first-prompt snippet, got:\n{rendered}"
        );
        assert!(rendered.contains("abc123"), "id should still render");
        assert!(rendered.contains("build"), "agent should still render");
        assert!(rendered.contains("3 sessions, 1 compacted"), "{rendered}");
        assert!(rendered.contains("(forked from src)"), "{rendered}");
    }
}
