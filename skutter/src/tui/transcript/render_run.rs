use crate::tui::wrap;
use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
use std::borrow::Cow;
use unicode_width::UnicodeWidthStr;

use crate::run::summary;
use crate::tui::markdown::MarkdownRenderer;
use crate::tui::theme::{RoleColors, Slot, Theme};
use crate::tui::tool_render;
use entanglement_runtime::ToolRegistry;

/// Reforge a `Line` whose spans the markdown renderer produced under `&self`'s
/// lifetime into an owned `Line<'static>`. Every span's content is already an
/// owned `String` behind the `Cow` (see [`MarkdownRenderer::render`]), so
/// `into_owned()` is a move, not a copy — this only relabels the lifetime so the
/// assembled line can live in the render cache ([`super::cache`]).
pub(super) fn to_static(line: Line<'_>) -> Line<'static> {
    let spans: Vec<Span<'static>> = line
        .spans
        .into_iter()
        .map(|s| Span {
            style: s.style,
            content: Cow::Owned(s.content.into_owned()),
        })
        .collect();
    let mut out = Line::from(spans);
    out.style = line.style;
    out.alignment = line.alignment;
    out
}

/// Whether a markdown-rendered line is output from a fenced code block (and so
/// must not be word-wrapped). Heuristic: syntect styles *every* span it emits
/// with a foreground color, while prose — even prose containing inline `code`,
/// which adds one styled span — leaves most spans unstyled (`Span::raw`). A line
/// counts as code only when all of its non-empty spans carry an `fg`. Empty
/// spans (the raw spaces between words) are ignored so padding doesn't mislabel
/// a prose line. Tables are detected separately by their leading `|`.
fn is_code_block_line(line: &Line<'_>) -> bool {
    if line.spans.len() < 2 {
        return false;
    }
    line.spans
        .iter()
        .filter(|s| !s.content.is_empty())
        .all(|s| s.style.fg.is_some())
}

fn render_text_run(
    md: &MarkdownRenderer,
    run: &str,
    theme: Theme,
    colors: RoleColors,
    available_width: u16,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if run.trim().is_empty() {
        return out;
    }
    let rendered = md.render(run);
    for line in rendered.lines {
        let line = to_static(line);
        // Everything wraps to the panel width — tables, fenced code blocks,
        // and prose alike (#wrap). No horizontal scroll survives.
        for wline in wrap::wrap_line(line, available_width.saturating_sub(4)) {
            out.push(theme.decorate(wline, colors, available_width));
        }
    }
    out
}

fn render_reasoning_run(
    md: &MarkdownRenderer,
    run: &str,
    theme: Theme,
    colors: RoleColors,
    available_width: u16,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if run.trim().is_empty() {
        return out;
    }
    let rendered = md.render(run);
    for line in rendered.lines {
        let line = to_static(line);
        let is_table = line
            .spans
            .first()
            .map(|s| s.content.as_ref().starts_with('|'))
            .unwrap_or(false);

        let is_code = is_code_block_line(&line);

        // Italicize prose spans; code/table lines keep the syntect styling the
        // renderer already applied.
        let styled_line = if is_table || is_code {
            line
        } else {
            let styled_spans: Vec<Span<'static>> = line
                .spans
                .iter()
                .map(|s| {
                    Span::styled(
                        s.content.clone().into_owned(),
                        Style::default().fg(colors.fg).italic(),
                    )
                })
                .collect();
            Line::from(styled_spans)
        };

        // Everything wraps to the panel width — tables, fenced code blocks,
        // and prose alike (#wrap). No horizontal scroll survives.
        for wline in wrap::wrap_line(styled_line, available_width.saturating_sub(4)) {
            out.push(theme.decorate(wline, colors, available_width));
        }
    }
    out
}

/// The owned colored left-bar padding row that brackets a message block.
pub(super) fn padding_line(colors: RoleColors, available_width: u16) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            "▌".to_string(),
            Style::default().fg(colors.fg).bg(colors.bg),
        ),
        Span::raw(" ".repeat(available_width.saturating_sub(1) as usize)),
    ])
}

/// Renders a coalesced assistant text run, optionally wrapped in the
/// colored left-bar padding. Streaming (uncommitted) trailing text renders
/// without padding; a run committed by a following entry gets the bar.
pub(super) fn flush_text(
    md: &MarkdownRenderer,
    run: &str,
    theme: Theme,
    colors: RoleColors,
    available_width: u16,
    with_padding: bool,
) -> Vec<Line<'static>> {
    let body = render_text_run(md, run, theme, colors, available_width);
    if with_padding {
        let padding = padding_line(colors, available_width);
        let mut out = Vec::with_capacity(body.len() + 2);
        out.push(padding.clone());
        out.extend(body);
        out.push(padding);
        out
    } else {
        body
    }
}

/// Renders a coalesced reasoning run as a collapsible block: a one-line
/// `▸ Thinking (N lines)` header (collapsed, the default) or `▾ …` plus the
/// italic body (expanded). The whole block maps to one clickable region; its
/// stable id is resolved by the caller ([`super::segment`]).
pub(super) fn flush_reasoning(
    md: &MarkdownRenderer,
    run: &str,
    theme: Theme,
    colors: RoleColors,
    available_width: u16,
    expanded: bool,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if run.trim().is_empty() {
        return out;
    }
    let source_lines = run.lines().filter(|l| !l.trim().is_empty()).count().max(1);
    let padding = padding_line(colors, available_width);
    out.push(padding.clone());

    let arrow = if expanded { "▾" } else { "▸" };
    let header = Line::from(vec![Span::styled(
        format!("{arrow} Thinking ({source_lines} lines)"),
        Style::default().fg(colors.fg).italic(),
    )]);
    out.push(theme.decorate(header, colors, available_width));

    if expanded {
        out.extend(render_reasoning_run(
            md,
            run,
            theme,
            colors,
            available_width,
        ));
    }

    out.push(padding);
    out
}

/// The primary argument shown on a tool op's collapsed header — the shared
/// [`summary::primary_arg`] the `run` text head prints too (ADR-0204 §6): the
/// permission argument the registered tool declares, a readable hint for the
/// orchestration and discovery tools, else a `pattern` or the first scalar
/// argument. `None` when nothing informative is available.
pub(crate) fn tool_primary_arg(tools: &ToolRegistry, tool: &str, input: &str) -> Option<String> {
    summary::primary_arg(tools, tool, input)
}

/// The shared collapsed-header spans for one tool op: `{arrow} {tool}
/// {primary_arg}{status}` — arg-budgeted to fit `available_width` so the header
/// never wraps. Shared by the block header ([`flush_tool_call`]), the approval
/// tail (`transcript.rs`), and the standalone tool-output header (`block.rs`),
/// so the same idiom shows up wherever a tool call renders (#487).
#[allow(clippy::too_many_arguments)]
pub(super) fn tool_header_spans(
    theme: &Theme,
    tools: &ToolRegistry,
    tool: &str,
    input: &str,
    arrow: char,
    fg: Color,
    available_width: u16,
    status_suffix: Option<(&str, Color)>,
) -> Vec<Span<'static>> {
    // A frame still carrying an `mcp` envelope (a streamed call before its
    // `ToolCall` lands, or an old log's `invoke`) is named by its inner tool,
    // like core's unwrapped events (ADR-0226); MCP/skill/endpoint names read
    // `owner › tool`.
    let (tool, input) = summary::unwrap_envelope(tool, input);
    let name = summary::display_name(&tool);
    let mut header = vec![
        Span::styled(format!("{arrow} "), Style::default().fg(fg)),
        Span::styled(name.to_string(), theme.fg(Slot::Accent).bold()),
    ];
    if let Some(arg) = tool_primary_arg(tools, &tool, &input) {
        // Budget the arg so the header stays on one line: strip the bar (2),
        // arrow (2), tool name, the two-space gaps, and the trailing status.
        let status_w = status_suffix
            .map(|(text, _)| UnicodeWidthStr::width(text))
            .unwrap_or(0);
        let fixed = 2 + 2 + UnicodeWidthStr::width(name.as_ref()) + 2 + status_w;
        let budget = (available_width as usize).saturating_sub(fixed);
        header.push(Span::raw("  "));
        header.push(Span::styled(
            truncate_to_width(&arg, budget),
            Style::default().fg(fg),
        ));
    }
    if let Some((text, color)) = status_suffix {
        header.push(Span::styled(text.to_string(), Style::default().fg(color)));
    }
    header
}

/// Renders one tool op as a collapsible block, mirroring [`flush_reasoning`]:
/// a one-line `{arrow} {tool}  {primary_arg}  {status}` header (collapsed, the
/// default) plus — when expanded — the call args and its output. The whole block
/// maps to one clickable region so a click toggles it (#340).
#[allow(clippy::too_many_arguments)]
pub(super) fn flush_tool_call(
    md: &MarkdownRenderer,
    tools: &ToolRegistry,
    tool: &str,
    input: &str,
    output: Option<&str>,
    is_error: bool,
    theme: Theme,
    colors: RoleColors,
    available_width: u16,
    expanded: bool,
    nested_calls: u64,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let padding = padding_line(colors, available_width);
    out.push(padding.clone());

    let arrow = if expanded { '▾' } else { '▸' };
    let status_suffix = output.is_some().then_some(if is_error {
        (" ✗", theme.error_colors().fg)
    } else {
        (" ✓", theme.c(Slot::Success))
    });
    // A `script` op's nested-call count (ADR-0233) sits before the status,
    // its width taken off the arg budget so the header stays one line.
    let count = (nested_calls > 0).then(|| {
        let noun = if nested_calls == 1 { "call" } else { "calls" };
        format!("  · {nested_calls} {noun}")
    });
    let count_w = count.as_deref().map_or(0, UnicodeWidthStr::width);
    let mut header = tool_header_spans(
        &theme,
        tools,
        tool,
        input,
        arrow,
        colors.fg,
        available_width.saturating_sub(count_w as u16),
        status_suffix,
    );
    if let Some(count) = count {
        let at = header.len() - usize::from(status_suffix.is_some());
        header.insert(
            at,
            Span::styled(count, Style::default().fg(colors.fg).dim()),
        );
    }
    out.push(theme.decorate(Line::from(header), colors, available_width));

    if expanded {
        // The expanded body means something per tool (#341): `read` → the file
        // body, `edit` → a `+`/`-` diff, `write` → the new content, `bash`
        // → the command output, everything else → readable `key: value` args +
        // output, a failed call's output marked as an error (ADR-0204 §6).
        let rendered = tool_render::render_expansion(
            Some(tool),
            input,
            output,
            is_error,
            theme,
            available_width,
            md,
        );
        for line in rendered.lines {
            out.push(theme.decorate(line, colors, available_width));
        }
    }

    out.push(padding);
    out
}

/// Truncates `s` to `max` display columns, appending `…` when it had to cut.
fn truncate_to_width(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(s) <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut width = 0;
    for ch in s.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + w > max.saturating_sub(1) {
            break;
        }
        out.push(ch);
        width += w;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::summary::test_tools;

    #[test]
    fn file_tools_keep_their_existing_primary_arg() {
        // `permission_arg` still drives these; the orchestration fallback must
        // not intercept them.
        assert_eq!(
            tool_primary_arg(&test_tools(), "read", r#"{"path":"src/main.rs"}"#).as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(
            tool_primary_arg(&test_tools(), "bash", r#"{"command":"git status"}"#).as_deref(),
            Some("git status")
        );
        assert_eq!(
            tool_primary_arg(&test_tools(), "glob", r#"{"pattern":"**/*.rs"}"#).as_deref(),
            Some("**/*.rs")
        );
    }

    #[test]
    fn agent_returns_target_and_truncated_prompt() {
        let arg = tool_primary_arg(
            &test_tools(),
            "agent",
            r#"{"agent":"explore","prompt":"find the thing"}"#,
        )
        .expect("agent should yield a primary arg");
        assert!(
            arg.contains("explore"),
            "agent header must name the target: {arg:?}"
        );
        assert!(
            arg.contains("find the thing"),
            "agent header should surface the prompt: {arg:?}"
        );
    }

    #[test]
    fn agent_long_prompt_is_truncated() {
        let long_prompt = "x".repeat(80);
        let input = format!(r#"{{"agent":"explore","prompt":"{long_prompt}"}}"#);
        let arg = tool_primary_arg(&test_tools(), "agent", &input).expect("primary arg");
        // The prompt portion is budgeted to 40 display columns + ellipsis.
        assert!(arg.contains("explore"));
        assert!(arg.contains('…'), "long prompt must be truncated: {arg:?}");
    }

    #[test]
    fn poll_returns_the_handle() {
        assert_eq!(
            tool_primary_arg(&test_tools(), "poll", r#"{"handle":"abc123"}"#).as_deref(),
            Some("abc123")
        );
    }

    #[test]
    fn ask_user_returns_truncated_question() {
        let arg = tool_primary_arg(
            &test_tools(),
            "ask_user",
            r#"{"question":"Which option do you prefer?"}"#,
        )
        .expect("ask_user should yield a primary arg");
        assert!(
            arg.contains("Which option"),
            "ask_user header should surface the question: {arg:?}"
        );
    }

    #[test]
    fn propose_plan_returns_label() {
        assert_eq!(
            tool_primary_arg(&test_tools(), "propose_plan", r##"{"content":"# Goal"}"##).as_deref(),
            Some("plan")
        );
    }

    #[test]
    fn update_tasks_returns_snapshot_label() {
        assert_eq!(
            tool_primary_arg(&test_tools(), "update_tasks", r#"{"content":"- [ ] a"}"#).as_deref(),
            Some("snapshot")
        );
    }

    #[test]
    fn load_skill_returns_the_skill_name() {
        assert_eq!(
            tool_primary_arg(&test_tools(), "load_skill", r#"{"skill_name":"arch"}"#).as_deref(),
            Some("arch")
        );
    }

    #[test]
    fn unknown_tool_surfaces_its_first_scalar() {
        assert_eq!(
            tool_primary_arg(&test_tools(), "mystery", r#"{"x":1}"#).as_deref(),
            Some("1")
        );
        assert_eq!(
            tool_primary_arg(&test_tools(), "mystery", r#"{"x":{}}"#),
            None
        );
    }

    #[test]
    fn malformed_input_yields_none() {
        assert_eq!(
            tool_primary_arg(&test_tools(), "ask_user", "not json"),
            None
        );
    }

    #[test]
    fn mcp_tool_primary_arg_returns_first_scalar() {
        // An MCP tool call's input shape is server-defined, so the header surfaces
        // the first scalar argument rather than a bare `mcp__<server>__<tool>` name.
        assert_eq!(
            tool_primary_arg(&test_tools(), "mcp__chess__makemove", r#"{"move":"e2e4"}"#)
                .as_deref(),
            Some("e2e4")
        );
    }

    #[test]
    fn mcp_tool_primary_arg_truncates_long_scalar() {
        let long = "x".repeat(80);
        let input = format!(r#"{{"move":"{long}"}}"#);
        let arg =
            tool_primary_arg(&test_tools(), "mcp__chess__makemove", &input).expect("primary arg");
        assert!(arg.contains('…'), "long MCP scalar must truncate: {arg:?}");
    }

    #[test]
    fn mcp_tool_with_no_scalar_yields_none() {
        assert_eq!(
            tool_primary_arg(&test_tools(), "mcp__chess__board", r#"{"state":{}}"#),
            None
        );
    }

    #[test]
    fn mcp_tool_fallback_does_not_intercept_known_tools() {
        // `read` must still win over the MCP arm (the MCP arm is only reached when
        // all earlier branches return None).
        assert_eq!(
            tool_primary_arg(&test_tools(), "read", r#"{"path":"src/a.rs"}"#).as_deref(),
            Some("src/a.rs")
        );
    }
}
