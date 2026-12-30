use super::*;
use crate::tui::app::App;
use crate::tui::theme::hash_profile_color;
use entanglement_core::{ApprovalKind, CardReason, OutEvent, SessionId};

fn line_text(line: &Line) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

fn feed_reasoning(app: &mut App, sid: &SessionId, body: &str) {
    for (i, chunk) in body.split_inclusive('\n').enumerate() {
        app.handle_out_event(OutEvent::ReasoningDelta {
            session: sid.clone(),
            seq: i as u64 + 1,
            text: chunk.to_string(),
        });
    }
}

/// Index of the first rendered line whose text contains `needle`.
fn line_index_of(body: &RenderedBody, needle: &str) -> usize {
    body.lines
        .iter()
        .position(|l| line_text(l).contains(needle))
        .unwrap_or_else(|| panic!("no rendered line contains {needle:?}"))
}

#[test]
fn text_then_reasoning_renders_in_arrival_order() {
    // A turn that streams assistant text and *then* a thinking block must
    // render the thinking header after the text, not before it (#88).
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    app.handle_out_event(OutEvent::TextDelta {
        session: sid.clone(),
        seq: 1,
        text: "ANSWERTEXT\n".to_string(),
    });
    app.handle_out_event(OutEvent::ReasoningDelta {
        session: sid.clone(),
        seq: 2,
        text: "afterthought\n".to_string(),
    });

    let body = render_body_lines(&mut app, 80);
    let text_at = line_index_of(&body, "ANSWERTEXT");
    let thinking_at = line_index_of(&body, "▸ Thinking");
    assert!(
        text_at < thinking_at,
        "text (line {text_at}) must render before the trailing thinking block (line {thinking_at})"
    );
}

#[test]
fn reasoning_then_text_renders_thinking_first() {
    // The common case — model thinks, then answers. The thinking block must
    // render before the assistant text, not after it (the #88 regression).
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    app.handle_out_event(OutEvent::ReasoningDelta {
        session: sid.clone(),
        seq: 1,
        text: "forethought\n".to_string(),
    });
    app.handle_out_event(OutEvent::TextDelta {
        session: sid.clone(),
        seq: 2,
        text: "ANSWERTEXT\n".to_string(),
    });

    let body = render_body_lines(&mut app, 80);
    let thinking_at = line_index_of(&body, "▸ Thinking");
    let text_at = line_index_of(&body, "ANSWERTEXT");
    assert!(
        thinking_at < text_at,
        "leading thinking block (line {thinking_at}) must render before the text (line {text_at})"
    );
}

#[test]
fn interleaved_runs_stay_ordered_and_distinct() {
    // text → reasoning → text produces two text runs bracketing one thinking
    // block, each a separately-toggleable run keyed by its own block id.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    app.handle_out_event(OutEvent::TextDelta {
        session: sid.clone(),
        seq: 1,
        text: "FIRSTTEXT\n".to_string(),
    });
    app.handle_out_event(OutEvent::ReasoningDelta {
        session: sid.clone(),
        seq: 2,
        text: "mid think\n".to_string(),
    });
    app.handle_out_event(OutEvent::TextDelta {
        session: sid.clone(),
        seq: 3,
        text: "SECONDTEXT\n".to_string(),
    });

    let body = render_body_lines(&mut app, 80);
    let first = line_index_of(&body, "FIRSTTEXT");
    let thinking = line_index_of(&body, "▸ Thinking");
    let second = line_index_of(&body, "SECONDTEXT");
    assert!(
        first < thinking && thinking < second,
        "expected FIRSTTEXT ({first}) < Thinking ({thinking}) < SECONDTEXT ({second})"
    );
    // The reasoning run's block id is the transcript index of its first
    // `ReasoningDelta` (entry 1), tagged on its rendered header.
    assert_eq!(body.line_blocks[thinking], Some(1));
}

#[test]
fn reasoning_collapsed_by_default_shows_only_header() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_reasoning(&mut app, &sid, "alpha\nbeta\nSECRETBODY\n");

    let body = render_body_lines(&mut app, 80);
    assert!(
        body.lines
            .iter()
            .any(|l| line_text(l).contains("▸ Thinking")),
        "collapsed run should show a ▸ header"
    );
    assert!(
        !body
            .lines
            .iter()
            .any(|l| line_text(l).contains("SECRETBODY")),
        "collapsed run must hide the reasoning body"
    );
    // The header line is tagged with the run's block id (transcript index 0).
    let header_idx = body
        .lines
        .iter()
        .position(|l| line_text(l).contains("▸ Thinking"))
        .unwrap();
    assert_eq!(body.line_blocks[header_idx], Some(0));
}

#[test]
fn reasoning_expands_on_toggle() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_reasoning(&mut app, &sid, "alpha\nbeta\nSECRETBODY\n");

    app.toggle_block(0);
    let body = render_body_lines(&mut app, 80);
    assert!(
        body.lines
            .iter()
            .any(|l| line_text(l).contains("▾ Thinking")),
        "expanded run should show a ▾ header"
    );
    assert!(
        body.lines
            .iter()
            .any(|l| line_text(l).contains("SECRETBODY")),
        "expanded run must show the reasoning body"
    );

    // Toggle round-trip collapses it again.
    app.toggle_block(0);
    let body = render_body_lines(&mut app, 80);
    assert!(!body
        .lines
        .iter()
        .any(|l| line_text(l).contains("SECRETBODY")));
}

fn feed_tool_call(app: &mut App, sid: &SessionId, seq: u64, tool: &str, input: &str) {
    app.handle_out_event(OutEvent::ToolCall {
        session: sid.clone(),
        seq,
        request_id: format!("c{seq}"),
        tool: tool.to_string(),
        input: input.to_string(),
        provider_meta: None,
        envelope: None,
    });
}

#[test]
fn tool_op_header_shows_primary_arg_and_collapses_by_default() {
    // One collapsible line per op: the `read` header carries the filename and
    // the call args (the body) stay hidden until expanded (#340).
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_call(&mut app, &sid, 1, "read", r#"{"path":"src/main.rs"}"#);

    let body = render_body_lines(&mut app, 80);
    let header_idx = line_index_of(&body, "▸ read");
    let header = line_text(&body.lines[header_idx]);
    assert!(
        header.contains("src/main.rs"),
        "collapsed read header must show the filename: {header:?}"
    );
    // Collapsed: the header line is tagged with the op's block id (index 0).
    assert_eq!(body.line_blocks[header_idx], Some(0));
}

#[test]
fn tool_op_expands_to_show_body_and_check_when_done() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_call(&mut app, &sid, 1, "bash", r#"{"command":"echo hi"}"#);
    app.handle_out_event(OutEvent::ToolOutput {
        session: sid.clone(),
        seq: 2,
        request_id: "c1".to_string(),
        tool: "bash".to_string(),
        output: "SECRETBODY".to_string(),
        content: vec![],
        is_error: false,
        duration_ms: None,
        exit_code: None,
        envelope: None,
    });

    // Folded but collapsed: a ✓ header, no body.
    let body = render_body_lines(&mut app, 80);
    let header_idx = line_index_of(&body, "▸ bash");
    assert!(line_text(&body.lines[header_idx]).contains("✓"));
    assert!(
        !body
            .lines
            .iter()
            .any(|l| line_text(l).contains("SECRETBODY")),
        "collapsed op must hide the output body"
    );

    // Expanding the block (its transcript index is 0) reveals the body.
    app.toggle_block(0);
    let body = render_body_lines(&mut app, 80);
    assert!(body.lines.iter().any(|l| line_text(l).contains("▾ bash")));
    assert!(
        body.lines
            .iter()
            .any(|l| line_text(l).contains("SECRETBODY")),
        "expanded op must show the output body"
    );
}

#[test]
fn failed_tool_call_shows_red_cross_not_green_check() {
    // #672: `is_error` must reach the collapsed header badge instead of the
    // indiscriminate green ✓ every completed call used to get.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_call(&mut app, &sid, 1, "bash", r#"{"command":"false"}"#);
    app.handle_out_event(OutEvent::ToolOutput {
        session: sid.clone(),
        seq: 2,
        request_id: "c1".to_string(),
        tool: "bash".to_string(),
        output: "denied by permission profile".to_string(),
        content: vec![],
        is_error: true,
        duration_ms: None,
        exit_code: None,
        envelope: None,
    });

    let body = render_body_lines(&mut app, 80);
    let header_idx = line_index_of(&body, "▸ bash");
    let header = &body.lines[header_idx];
    assert!(
        line_text(header).contains('✗'),
        "failed call header must show ✗, got: {:?}",
        line_text(header)
    );
    assert!(
        !line_text(header).contains('✓'),
        "failed call header must not show ✓: {:?}",
        line_text(header)
    );
    let badge_span = header
        .spans
        .iter()
        .find(|s| s.content.contains('✗'))
        .expect("badge span present");
    assert_eq!(
        badge_span.style.fg,
        Some(ratatui::style::Color::Red),
        "badge must render in the theme's error color"
    );
}

#[test]
fn edit_op_expands_to_a_diff_not_raw_json() {
    // The epic's payoff (#341 wired through #340): an expanded `edit` shows a
    // real `+`/`-` diff of oldString→newString, never the raw JSON args.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_call(
        &mut app,
        &sid,
        1,
        "edit",
        r#"{"path":"a.rs","oldString":"foo","newString":"bar"}"#,
    );

    app.toggle_block(0);
    let body = render_body_lines(&mut app, 80);
    let has_delete = body
        .lines
        .iter()
        .any(|l| l.spans.iter().any(|s| s.content == "- "));
    let has_insert = body
        .lines
        .iter()
        .any(|l| l.spans.iter().any(|s| s.content == "+ "));
    assert!(
        has_delete && has_insert,
        "expanded edit must render a `-`/`+` diff pair"
    );
    assert!(
        !body
            .lines
            .iter()
            .any(|l| line_text(l).contains("oldString")),
        "expanded edit must not dump the raw JSON args"
    );
}

fn feed_tool_request(
    app: &mut App,
    sid: &SessionId,
    seq: u64,
    request_id: &str,
    tool: &str,
    input: &str,
) {
    feed_card(app, sid, (seq, request_id), tool, input, None);
}

/// A card carrying `reason`, its scopes the runtime's own
/// (`pending::scopes_for`) — what a real park emits.
fn feed_card(
    app: &mut App,
    sid: &SessionId,
    (seq, request_id): (u64, &str),
    tool: &str,
    input: &str,
    reason: Option<CardReason>,
) {
    let kind = match tool {
        crate::tool_names::PROPOSE_PLAN_TOOL => ApprovalKind::Plan,
        crate::tool_names::SCRIPT_TOOL => ApprovalKind::Script,
        _ => ApprovalKind::Tool,
    };
    app.handle_out_event(OutEvent::ToolRequest {
        session: sid.clone(),
        seq,
        request_id: request_id.to_string(),
        tool: tool.to_string(),
        input: input.to_string(),
        reason,
        scopes: entanglement_runtime::pending::scopes_for(kind, tool, reason),
        detached: false,
    });
}

/// The footer's concatenated text.
fn footer_text(app: &mut App) -> String {
    render_body_lines(app, 100)
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.to_string())
        .collect()
}

/// #846, ADR-0230: the footer reads the card's `scopes` — a floored write
/// and an inline launch offer no `[s]`/`[a]`, which they would not honor.
#[test]
fn approval_tail_footer_offers_only_the_scopes_the_card_honors() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    let floored = Some(CardReason::FlooredWrite);
    feed_card(&mut app, &sid, (1, "t1"), "write", "{}", floored);
    let text = footer_text(&mut app);
    assert!(text.contains("[y]") && text.contains("[n]"), "{text:?}");
    assert!(!text.contains("[s]") && !text.contains("[a]"), "{text:?}");

    let mut app = App::new_for_test(sid.clone());
    let inline = Some(CardReason::InlineLaunch);
    feed_card(
        &mut app,
        &sid,
        (1, "t1"),
        crate::tool_names::SCRIPT_TOOL,
        "1",
        inline,
    );
    let text = footer_text(&mut app);
    assert!(
        text.contains("[r]") && text.contains("ask per command"),
        "{text:?}"
    );
    assert!(!text.contains("[s]") && !text.contains("[a]"), "{text:?}");

    // An older producer's card (no scopes) offers `Once` alone.
    let mut app = App::new_for_test(sid.clone());
    app.handle_out_event(OutEvent::ToolRequest {
        session: sid.clone(),
        seq: 1,
        request_id: "t1".into(),
        tool: "bash".into(),
        input: "{}".into(),
        reason: None,
        scopes: Vec::new(),
        detached: false,
    });
    let text = footer_text(&mut app);
    assert!(text.contains("[y]") && !text.contains("[s]"), "{text:?}");
}

#[test]
fn approval_tail_header_shows_primary_arg_like_a_block() {
    // #487: the approval tail's header now matches the block idiom — the
    // primary arg lives in the header, not buried in a raw JSON dump below.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_request(&mut app, &sid, 1, "t1", "bash", r#"{"command":"echo hi"}"#);

    let body = render_body_lines(&mut app, 80);
    let header_idx = line_index_of(&body, "▾ bash");
    let header = line_text(&body.lines[header_idx]);
    assert!(
        header.contains("echo hi"),
        "approval header must show the primary arg: {header:?}"
    );
}

#[test]
fn approval_tail_footer_shows_session_and_always_shortcuts() {
    // #174: the event loop accepts three approval scopes (`y`/`s`/`a`), so the
    // footer must surface `[s]` (session) and `[a]` (always) alongside `[y]`.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_request(&mut app, &sid, 1, "t1", "bash", r#"{"command":"echo hi"}"#);

    let body = render_body_lines(&mut app, 80);
    let footer_text: String = body
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        footer_text.contains("[s]"),
        "session shortcut missing: {footer_text:?}"
    );
    assert!(
        footer_text.contains("[a]"),
        "always shortcut missing: {footer_text:?}"
    );
}

/// ADR-0228: a `script` launch card offers Run all / Ask per command / Reject,
/// plus the scope letters that also grant the script's path.
#[test]
fn approval_tail_footer_shows_the_script_launch_choices() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_request(
        &mut app,
        &sid,
        1,
        "t1",
        crate::tool_names::SCRIPT_TOOL,
        "40 + 2",
    );
    let body = render_body_lines(&mut app, 100);
    let text: String = body
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    for want in [
        "[r]",
        "run all",
        "[y]",
        "ask per command",
        "[s]",
        "[a]",
        "[n]",
        "reject",
    ] {
        assert!(text.contains(want), "{want}: {text:?}");
    }
}

#[test]
fn approval_tail_footer_shows_plan_accept_keys_not_generic_scopes() {
    // #560, ADR-0207 §7 extension: `propose_plan` gets its own `[u]`/`[b]`
    // accept keys instead of the generic `y`/`s`/`a` scope letters, which
    // meant nothing for this tool.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_request(
        &mut app,
        &sid,
        1,
        "t1",
        crate::tool_names::PROPOSE_PLAN_TOOL,
        &serde_json::json!({
            "content": "# Plan",
            "path": ".entanglement/plans/s1.md",
            "suggested_mode": serde_json::Value::Null,
        })
        .to_string(),
    );

    let body = render_body_lines(&mut app, 80);
    let footer_text: String = body
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(footer_text.contains("[u]"), "{footer_text:?}");
    assert!(footer_text.contains("[b]"), "{footer_text:?}");
    assert!(
        footer_text.contains("default"),
        "the auto option must be marked the default: {footer_text:?}"
    );
    assert!(
        !footer_text.contains("[y]")
            && !footer_text.contains("[s]")
            && !footer_text.contains("[a]"),
        "generic scope letters must not leak into the plan footer: {footer_text:?}"
    );
}

#[test]
fn approval_tail_footer_marks_the_models_suggested_mode() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_request(
        &mut app,
        &sid,
        1,
        "t1",
        crate::tool_names::PROPOSE_PLAN_TOOL,
        &serde_json::json!({
            "content": "# Plan",
            "path": ".entanglement/plans/s1.md",
            "suggested_mode": "build",
        })
        .to_string(),
    );

    let body = render_body_lines(&mut app, 80);
    let footer_text: String = body
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        footer_text.contains("build (suggested)"),
        "the suggested build option must be annotated: {footer_text:?}"
    );
}

#[test]
fn approval_tail_edit_shows_a_diff_not_raw_json() {
    // #487: the approval body reuses the shared per-tool renderer instead of
    // `serde_json::to_string_pretty`, so an `edit` approval shows a real diff
    // instead of raw `oldString`/`newString` JSON.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_request(
        &mut app,
        &sid,
        1,
        "t1",
        "edit",
        r#"{"path":"a.rs","oldString":"foo","newString":"bar"}"#,
    );

    let body = render_body_lines(&mut app, 80);
    let has_delete = body
        .lines
        .iter()
        .any(|l| l.spans.iter().any(|s| s.content == "- "));
    let has_insert = body
        .lines
        .iter()
        .any(|l| l.spans.iter().any(|s| s.content == "+ "));
    assert!(
        has_delete && has_insert,
        "approval body must render a `-`/`+` diff pair"
    );
    assert!(
        !body
            .lines
            .iter()
            .any(|l| line_text(l).contains("oldString")),
        "approval body must not dump raw JSON args"
    );
}

#[test]
fn approval_tail_write_diffs_against_disk_content() {
    // #519: a `write` approval must show what an overwrite destroys, not just
    // the new content blind — read the on-disk file at render time and diff.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("a.txt"), "old content\n").expect("seed file");
    app.init_head_context(dir.path().to_path_buf());
    feed_tool_request(
        &mut app,
        &sid,
        1,
        "t1",
        "write",
        r#"{"path":"a.txt","content":"new content\n"}"#,
    );

    let body = render_body_lines(&mut app, 80);
    let has_delete = body
        .lines
        .iter()
        .any(|l| l.spans.iter().any(|s| s.content == "- "));
    let has_insert = body
        .lines
        .iter()
        .any(|l| l.spans.iter().any(|s| s.content == "+ "));
    assert!(
        has_delete && has_insert,
        "write approval body must render a `-`/`+` diff against disk content"
    );
    let text: String = body
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(text.contains("old content"), "{text:?}");
    assert!(text.contains("new content"), "{text:?}");
}

#[test]
fn approval_tail_write_new_file_shows_full_content_no_diff() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    let dir = tempfile::tempdir().expect("temp dir");
    app.init_head_context(dir.path().to_path_buf());
    feed_tool_request(
        &mut app,
        &sid,
        1,
        "t1",
        "write",
        r#"{"path":"brand-new.txt","content":"hello world"}"#,
    );

    let body = render_body_lines(&mut app, 80);
    let text: String = body
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(text.contains("new file"), "{text:?}");
    assert!(text.contains("hello world"), "{text:?}");
}

#[test]
fn approval_tail_apply_patch_renders_a_diff_not_raw_json() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_request(
        &mut app,
        &sid,
        1,
        "t1",
        "apply_patch",
        r#"{"path":"a.rs","patch":"@@ -1,2 +1,2 @@\n-one\n+ONE\n two\n"}"#,
    );

    let body = render_body_lines(&mut app, 80);
    let has_delete = body
        .lines
        .iter()
        .any(|l| l.spans.iter().any(|s| s.content == "- "));
    let has_insert = body
        .lines
        .iter()
        .any(|l| l.spans.iter().any(|s| s.content == "+ "));
    assert!(
        has_delete && has_insert,
        "apply_patch approval body must render a `-`/`+` diff pair"
    );
    assert!(
        !body
            .lines
            .iter()
            .any(|l| line_text(l).contains("\"patch\"")),
        "apply_patch approval body must not dump raw JSON"
    );
}

#[test]
fn approval_tail_bash_shows_full_multiline_command() {
    // #519: the command must be fully visible in the body, not left to the
    // truncated one-line header.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_request(
        &mut app,
        &sid,
        1,
        "t1",
        "bash",
        r#"{"command":"echo one\necho two","workdir":"sub"}"#,
    );

    let body = render_body_lines(&mut app, 80);
    let text: String = body
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(text.contains("echo one"), "{text:?}");
    assert!(text.contains("echo two"), "{text:?}");
    assert!(text.contains("workdir: sub"), "{text:?}");
}

/// Wire the host tools a head registers: the card asks them whether an
/// argument is a path (#962).
fn with_host_tools(app: &mut App) {
    app.set_mcp_handles(crate::mcp::McpHandles {
        registry: crate::run::summary::test_tools().shared(),
        mcp: crate::mcp::LocalMcp::new(
            Default::default(),
            std::sync::Arc::new(entanglement_runtime::mcp::InMemoryTokenStore::default()),
            entanglement_core::HttpClient::with_shared_state(
                entanglement_core::SharedStateLocation::Disabled,
                entanglement_core::RetryConfig::default(),
            )
            .unwrap(),
            Vec::new(),
        ),
    });
}

#[test]
fn approval_tail_read_shows_structured_path_not_empty() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    app.init_head_context(std::path::PathBuf::from("/work/proj"));
    with_host_tools(&mut app);
    feed_tool_request(&mut app, &sid, 1, "t1", "read", r#"{"path":"src/main.rs"}"#);

    let body = render_body_lines(&mut app, 80);
    let text: String = body
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(text.contains("path: src/main.rs"), "{text:?}");
    // #762: a relative path is only meaningful against the root it resolves in.
    assert!(text.contains("root: /work/proj"), "{text:?}");
}

#[test]
fn approval_tail_names_the_root_only_for_path_tools() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    app.init_head_context(std::path::PathBuf::from("/work/proj"));
    with_host_tools(&mut app);
    feed_tool_request(&mut app, &sid, 1, "t1", "bash", r#"{"command":"ls"}"#);
    let body = render_body_lines(&mut app, 80);
    assert!(
        !body.lines.iter().any(|l| line_text(l).contains("root:")),
        "a shell command carries its own workdir, not a path root"
    );
}

#[test]
fn approval_tail_grep_shows_structured_pattern_and_path() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_request(
        &mut app,
        &sid,
        1,
        "t1",
        "grep",
        r#"{"pattern":"TODO","path":"src/*.rs"}"#,
    );

    let body = render_body_lines(&mut app, 80);
    let text: String = body
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(text.contains("pattern: TODO"), "{text:?}");
    assert!(text.contains("path: src/*.rs"), "{text:?}");
}

#[test]
fn approval_tail_lines_carry_the_left_bar_decoration() {
    // #487: the tail now goes through `Theme::decorate`, so its header/body
    // lines get the same left-bar treatment as any other transcript block,
    // instead of the old bare, undecorated `Line::from(...)`.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_request(&mut app, &sid, 1, "t1", "bash", r#"{"command":"echo hi"}"#);

    let body = render_body_lines(&mut app, 80);
    let header_idx = line_index_of(&body, "▾ bash");
    let header = &body.lines[header_idx];
    assert_eq!(
        header.spans.first().map(|s| s.content.as_ref()),
        Some("▌"),
        "approval header should carry the decorate left bar"
    );
}

#[test]
fn approval_tail_shows_queued_count() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_request(&mut app, &sid, 1, "t1", "bash", r#"{"command":"echo one"}"#);
    feed_tool_request(&mut app, &sid, 2, "t2", "bash", r#"{"command":"echo two"}"#);

    let body = render_body_lines(&mut app, 80);
    assert!(
        body.lines
            .iter()
            .any(|l| line_text(l).contains("more queued")),
        "a second parked approval should show a queued count"
    );
}

#[test]
fn standalone_tool_output_uses_the_shared_header_idiom() {
    // #487: a `record_status`/stray-output notice now renders `▸ label`
    // instead of the old "Tool Output (label):" sentence.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    app.record_status("compact", "did the thing".to_string());

    let body = render_body_lines(&mut app, 80);
    assert!(
        body.lines
            .iter()
            .any(|l| line_text(l).contains("▸ compact")),
        "standalone output header should use the shared ▸ tool idiom"
    );
    assert!(
        !body
            .lines
            .iter()
            .any(|l| line_text(l).contains("Tool Output")),
        "old 'Tool Output (...)' sentence should be gone"
    );
}

#[test]
fn streamed_table_renders_as_grid_after_all_deltas() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    // A table streamed token-by-token, exactly as the engine emits it.
    let deltas = [
        "| name | role |\n",
        "| --- | --- |\n",
        "| holly | engine |\n",
        "| tui | head |\n",
    ];
    for (i, d) in deltas.iter().enumerate() {
        app.handle_out_event(OutEvent::TextDelta {
            session: sid.clone(),
            seq: i as u64 + 1,
            text: (*d).to_string(),
        });
    }

    let lines = render_body_lines(&mut app, 80).lines;
    let joined: String = lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect::<String>()
        .replace('\n', "\\n");
    println!("STREAMED TABLE LINES:");
    for l in &lines {
        let s: String = l.spans.iter().map(|sp| sp.content.as_ref()).collect();
        println!("  {s:?}");
    }
    let has_grid = lines.iter().any(|l| {
        let s: String = l.spans.iter().map(|sp| sp.content.as_ref()).collect();
        s.contains("---")
    });
    assert!(
        has_grid,
        "streamed table did not render as a grid: {joined}"
    );
}

#[test]
fn narrow_widths_do_not_panic() {
    // The padding rows compute `" ".repeat(width - 1)`; at width 0 or 1 a
    // raw `u16` subtraction underflows (panic in debug, 65535 in release).
    // Feed one of every padded entry kind and render at the degenerate
    // widths — this must not panic and must produce lines.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    app.record_user_message("hello".to_string());
    app.handle_out_event(OutEvent::TextDelta {
        session: sid.clone(),
        seq: 1,
        text: "assistant reply\n".to_string(),
    });
    app.handle_out_event(OutEvent::ToolCall {
        session: sid.clone(),
        seq: 2,
        request_id: "c1".to_string(),
        tool: "read".to_string(),
        input: "{\"path\":\"x\"}".to_string(),
        provider_meta: None,
        envelope: None,
    });
    app.handle_out_event(OutEvent::ToolOutput {
        session: sid.clone(),
        seq: 3,
        request_id: "c1".to_string(),
        tool: "read".to_string(),
        output: "file body".to_string(),
        content: vec![],
        is_error: false,
        duration_ms: None,
        exit_code: None,
        envelope: None,
    });
    app.handle_out_event(OutEvent::Error {
        session: sid.clone(),
        seq: 4,
        message: "boom".to_string(),
    });
    feed_reasoning(&mut app, &sid, "thinking hard\n");

    for width in [0u16, 1, 2] {
        let body = render_body_lines(&mut app, width);
        assert!(
            !body.lines.is_empty(),
            "width {width} should still render lines"
        );
    }
}

#[test]
fn user_messages_use_profile_colors() {
    let sid = SessionId::new("test");
    let mut app = App::new_for_test(sid.clone());
    app.record_user_message("Hello world".to_string());

    let lines = render_body_lines(&mut app, 80).lines;
    let user_color = hash_profile_color("build");
    let theme = app.theme();
    let expected_user_bg = theme.user_colors(user_color).bg;

    let user_lines: Vec<_> = lines
        .iter()
        .filter(|l| {
            l.spans
                .iter()
                .any(|s| s.content.contains("Hello") || s.content.contains("world"))
        })
        .collect();

    assert!(!user_lines.is_empty(), "Should have user message lines");
    for line in user_lines {
        if let Some(bg) = line.style.bg {
            assert_eq!(
                bg, expected_user_bg,
                "User message should have message background"
            );
        }
    }
}

#[test]
fn assistant_lines_use_theme_colors() {
    let sid = SessionId::new("test");
    let mut app = App::new_for_test(sid.clone());
    app.handle_out_event(OutEvent::TextDelta {
        session: sid.clone(),
        seq: 1,
        text: "Response".to_string(),
    });

    let lines = render_body_lines(&mut app, 80).lines;
    let theme = app.theme();
    let expected_bg = theme.assistant_colors().bg;

    let assistant_lines: Vec<_> = lines
        .iter()
        .filter(|l| l.spans.iter().any(|s| s.content.contains("Response")))
        .collect();

    assert!(!assistant_lines.is_empty(), "Should have assistant lines");
    for line in assistant_lines {
        if let Some(bg) = line.style.bg {
            assert_eq!(
                bg, expected_bg,
                "Assistant lines should use theme message background"
            );
        }
    }
}

/// Compares two rendered bodies span-for-span (content + style), so cache reuse
/// can't silently swap in a different-but-equal-looking line.
fn assert_same_lines(a: &RenderedBody, b: &RenderedBody) {
    assert_eq!(a.lines.len(), b.lines.len(), "line count differs");
    for (i, (la, lb)) in a.lines.iter().zip(b.lines.iter()).enumerate() {
        assert_eq!(la.style, lb.style, "line {i} style differs");
        assert_eq!(
            la.spans.len(),
            lb.spans.len(),
            "line {i} span count differs"
        );
        for (sa, sb) in la.spans.iter().zip(lb.spans.iter()) {
            assert_eq!(sa.content, sb.content, "line {i} content differs");
            assert_eq!(sa.style, sb.style, "line {i} span style differs");
        }
    }
    assert_eq!(a.line_blocks, b.line_blocks, "line_blocks differ");
}

#[test]
fn identical_renders_produce_identical_lines_and_reuse_cache() {
    // #342: a redraw with no content change must reuse every cached block —
    // zero markdown re-parse — and yield byte-identical lines.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    app.record_user_message("hello there".to_string());
    app.handle_out_event(OutEvent::TextDelta {
        session: sid.clone(),
        seq: 1,
        text: "**bold** reply with `code`\n".to_string(),
    });
    feed_tool_call(&mut app, &sid, 2, "read", r#"{"path":"src/main.rs"}"#);
    feed_reasoning(&mut app, &sid, "thinking\nmore thinking\n");

    let first = render_body_lines(&mut app, 80);
    // First pass renders every block fresh.
    assert!(app.last_render_rebuilt() > 0);

    let second = render_body_lines(&mut app, 80);
    assert_eq!(
        app.last_render_rebuilt(),
        0,
        "an unchanged redraw must rebuild no blocks"
    );
    assert_same_lines(&first, &second);
}

#[test]
fn mutating_one_entry_rebuilds_only_its_block() {
    // #342: appending a new tool call must re-render only the trailing block,
    // reusing every earlier block's cached lines.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    app.record_user_message("first".to_string());
    feed_tool_call(&mut app, &sid, 1, "read", r#"{"path":"a.rs"}"#);
    let _ = render_body_lines(&mut app, 80);

    // A brand-new tool call is one new block; the user + first tool block stay.
    feed_tool_call(&mut app, &sid, 2, "read", r#"{"path":"b.rs"}"#);
    let _ = render_body_lines(&mut app, 80);
    assert_eq!(
        app.last_render_rebuilt(),
        1,
        "only the newly-appended block should rebuild"
    );
}

#[test]
fn toggling_one_block_rebuilds_only_it() {
    // #342: expanding a reasoning block flips only that block's key, so only it
    // re-renders.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_call(&mut app, &sid, 1, "read", r#"{"path":"a.rs"}"#);
    feed_reasoning(&mut app, &sid, "alpha\nbeta\n");
    let _ = render_body_lines(&mut app, 80);

    app.toggle_block(1); // reasoning run's block id is its first delta index (1)
    let _ = render_body_lines(&mut app, 80);
    assert_eq!(
        app.last_render_rebuilt(),
        1,
        "only the toggled block should rebuild"
    );
}

#[test]
fn width_change_rebuilds_every_block() {
    // #342: a resize invalidates the whole memo (wrap width baked into lines).
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    app.record_user_message("hello".to_string());
    app.handle_out_event(OutEvent::TextDelta {
        session: sid.clone(),
        seq: 1,
        text: "some reply\n".to_string(),
    });
    let _ = render_body_lines(&mut app, 80);
    let _ = render_body_lines(&mut app, 80);
    assert_eq!(app.last_render_rebuilt(), 0, "warm cache at width 80");

    let _ = render_body_lines(&mut app, 40);
    assert!(
        app.last_render_rebuilt() >= 2,
        "a width change must rebuild every block"
    );
}

#[test]
fn prose_with_inline_code_still_wraps() {
    // Regression: the old code/non-code heuristic flagged ANY line containing
    // inline `code` as a code block (because that one span carried an fg color),
    // disabling wrapping and forcing a horizontal scroll for plain prose. A
    // prose paragraph must wrap to the panel width even when it mentions `code`.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    let long = "This is a fairly long prose paragraph that mentions an `inline_code` \
                token somewhere in the middle and should still wrap to the panel \
                width rather than force a horizontal scroll.";
    app.handle_out_event(OutEvent::TextDelta {
        session: sid.clone(),
        seq: 1,
        text: format!("{long}\n"),
    });

    let body = render_body_lines(&mut app, 40);
    let content_lines = body.lines.iter().filter(|l| !l.spans.is_empty()).count();
    assert!(
        content_lines > 1,
        "prose with inline code must wrap across multiple lines, got {content_lines}"
    );
}

/// Width in display columns of a rendered line, summing span contents.
fn line_display_width(line: &Line) -> usize {
    use unicode_width::UnicodeWidthStr;
    let s: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    UnicodeWidthStr::width(s.as_str())
}

#[test]
fn fenced_code_block_with_wide_line_wraps() {
    // A fenced code block whose line is wider than the panel must now wrap
    // (previously it bypassed wrapping and overflowed horizontally).
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    let wide = "x".repeat(120);
    let md = format!("```rust\n{wide}\n```\n");
    app.handle_out_event(OutEvent::TextDelta {
        session: sid.clone(),
        seq: 1,
        text: md,
    });

    let body = render_body_lines(&mut app, 30);
    // The wrapped code content lines must each fit within the panel width
    // (minus the bar indent). The padding rows (single ▌) are excluded.
    for line in &body.lines {
        let w = line_display_width(line);
        // Decorate adds a 1-col bar + bg padding to the full width, so a
        // content line's *text* width must stay under the panel width.
        assert!(w <= 30, "wrapped code line exceeds panel width: {w} cols");
    }
    // And the wide token actually wrapped into multiple content lines.
    let content_lines = body
        .lines
        .iter()
        .filter(|l| {
            let s: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
            s.contains('x')
        })
        .count();
    assert!(
        content_lines > 1,
        "wide code line should wrap into multiple lines, got {content_lines}"
    );
}

#[test]
fn markdown_table_wraps_within_panel() {
    // A markdown table row wider than the panel must wrap, not overflow.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    let cell = "a-very-long-cell-value-that-overflows-the-narrow-panel";
    let md = format!("| col |\n| --- |\n| {cell} |\n");
    app.handle_out_event(OutEvent::TextDelta {
        session: sid.clone(),
        seq: 1,
        text: md,
    });

    let body = render_body_lines(&mut app, 25);
    for line in &body.lines {
        let w = line_display_width(line);
        assert!(w <= 25, "wrapped table line exceeds panel width: {w} cols");
    }
}

#[test]
fn render_question_wraps_long_text_and_sized_rule() {
    use entanglement_core::{Question, QuestionOption, Questions};
    use unicode_width::UnicodeWidthStr;

    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    let long_question = "Which of these excessively verbose and long-winded options do you prefer?";
    let long_label = "A particularly verbose and lengthy option label that cannot fit on one line";
    // Park the question on the view directly via the reducer path.
    app.handle_out_event(OutEvent::UserQuestion {
        session: sid.clone(),
        seq: 1,
        request_id: "q1".into(),
        questions: Questions(vec![Question {
            question: long_question.into(),
            options: vec![
                QuestionOption {
                    label: long_label.into(),
                    description: None,
                },
                QuestionOption {
                    label: "short".into(),
                    description: Some(
                        "a description that is also fairly long and should wrap nicely".into(),
                    ),
                },
            ],
            multi_select: false,
        }]),
    });

    let width = 30u16;
    let body = render_body_lines(&mut app, width);

    // Rule lines must equal the available width.
    let rules: Vec<_> = body
        .lines
        .iter()
        .filter(|l| {
            let s: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
            s.chars().all(|c| c == '─') && !s.is_empty()
        })
        .collect();
    assert!(!rules.is_empty(), "question box should have rule lines");
    for rule in &rules {
        let s: String = rule.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(
            UnicodeWidthStr::width(s.as_str()),
            width as usize,
            "rule line must equal available_width"
        );
    }

    // No content line may exceed the panel width.
    for line in &body.lines {
        let s: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        let w = UnicodeWidthStr::width(s.as_str());
        assert!(
            w <= width as usize,
            "question line exceeds panel width: {w} cols: {s:?}"
        );
    }
}

fn render_expanded_text(app: &mut App, block: usize) -> Vec<String> {
    app.toggle_block(block);
    render_body_lines(app, 100)
        .lines
        .iter()
        .map(line_text)
        .collect()
}

#[test]
fn invoke_call_renders_exactly_like_a_direct_edit() {
    // ADR-0204 §3/§6: core names the inner tool and keeps the emitted call in
    // `envelope`; the transcript must show the edit, not the envelope.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    let args = r#"{"path":"a.rs","oldString":"foo","newString":"bar"}"#;
    app.handle_out_event(OutEvent::ToolCall {
        session: sid.clone(),
        seq: 1,
        request_id: "c1".to_string(),
        tool: "edit".to_string(),
        input: args.to_string(),
        envelope: Some(entanglement_core::ToolEnvelope {
            tool: "invoke".to_string(),
            input: format!(r#"{{"name":"edit","args":{args}}}"#),
        }),
        provider_meta: None,
    });
    let enveloped = render_expanded_text(&mut app, 0);

    let mut direct_app = App::new_for_test(sid.clone());
    feed_tool_call(&mut direct_app, &sid, 1, "edit", args);
    let direct = render_expanded_text(&mut direct_app, 0);

    assert_eq!(
        enveloped, direct,
        "an invoke call must render like a direct call"
    );
    let joined = enveloped.join("\n");
    assert!(
        joined.contains("▾ edit") && joined.contains("a.rs"),
        "{joined}"
    );
    assert!(
        joined.contains("- ") && joined.contains("+ "),
        "edit diff expected: {joined}"
    );
    assert!(
        !joined.contains("invoke") && !joined.contains("oldString"),
        "{joined}"
    );
}

#[test]
fn streamed_invoke_envelope_is_named_by_its_inner_tool() {
    // Before the finalizing `ToolCall` lands, the streamed entry still holds
    // the envelope core has not unwrapped yet.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    app.handle_out_event(OutEvent::ToolCallDelta {
        session: sid.clone(),
        seq: 1,
        request_id: "c1".to_string(),
        tool: "invoke".to_string(),
        delta: r#"{"name":"read","args":{"path":"src/lib.rs"}}"#.to_string(),
    });
    let body = render_body_lines(&mut app, 80);
    let header = line_text(&body.lines[line_index_of(&body, "▸ read")]);
    assert!(
        header.contains("src/lib.rs") && !header.contains("invoke"),
        "{header:?}"
    );
}

#[test]
fn discovery_calls_are_visible_with_readable_bodies() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_call(&mut app, &sid, 1, "list_mcp", "{}");
    feed_tool_call(&mut app, &sid, 2, "mcp_tools", r#"{"name":"gh"}"#);
    for (seq, id, tool, output) in [
        (
            3,
            "c1",
            "list_mcp",
            "MCP servers — call through mcp\n  gh — GitHub [available]\n",
        ),
        (
            4,
            "c2",
            "mcp_tools",
            "MCP server `gh` — tools:\n\n- search: Search\n{\"type\":\"object\",\"properties\":{\"pattern\":{\"type\":\"string\"}},\"required\":[\"pattern\"]}\ncall as: mcp {\"server\": \"gh\", \"tool\": \"search\", \"args\": {\"pattern\":\"example\"}}",
        ),
    ] {
        app.handle_out_event(OutEvent::ToolOutput {
            session: sid.clone(),
            seq,
            request_id: id.to_string(),
            tool: tool.to_string(),
            output: output.to_string(),
            content: vec![],
            is_error: false,
            duration_ms: None,
            exit_code: None,
            envelope: None,
        });
    }

    let collapsed: Vec<String> = render_body_lines(&mut app, 100)
        .lines
        .iter()
        .map(line_text)
        .collect();
    assert!(
        collapsed.iter().any(|l| l.contains("▸ list_mcp")),
        "{collapsed:#?}"
    );
    assert!(
        collapsed.iter().any(|l| l.contains("▸ mcp_tools")),
        "{collapsed:#?}"
    );

    app.toggle_block(0);
    let expanded = render_expanded_text(&mut app, 1).join("\n");
    for expected in [
        "gh — GitHub [available]",
        "server: gh",
        "search — Search",
        "pattern: string, required",
        "call as: mcp",
    ] {
        assert!(
            expanded.contains(expected),
            "missing {expected:?} in {expanded}"
        );
    }
    assert!(!expanded.contains("\"properties\""), "{expanded}");
}

#[test]
fn mcp_call_header_reads_server_then_tool() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_call(
        &mut app,
        &sid,
        1,
        "mcp__github__create_issue",
        r#"{"title":"Bug"}"#,
    );
    let body = render_body_lines(&mut app, 80);
    let header = line_text(&body.lines[line_index_of(&body, "github › create_issue")]);
    assert!(
        header.contains("Bug") && !header.contains("mcp__"),
        "{header:?}"
    );
}

fn feed_bash_with_output(app: &mut App, sid: &SessionId, output: &str, is_error: bool) {
    feed_tool_call(app, sid, 1, "bash", r#"{"command":"run it"}"#);
    app.handle_out_event(OutEvent::ToolOutput {
        session: sid.clone(),
        seq: 2,
        request_id: "c1".to_string(),
        tool: "bash".to_string(),
        output: output.to_string(),
        content: vec![],
        is_error,
        duration_ms: None,
        exit_code: None,
        envelope: None,
    });
    app.toggle_block(0);
}

#[test]
fn bash_output_wraps_instead_of_overflowing() {
    // The real-use bug: a `bash` output body used to skip wrapping
    // entirely (`render_plain_output` formatted each raw line untouched), so
    // a long line ran off the right edge of the panel (#wrap).
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    let long = "a".repeat(200);
    feed_bash_with_output(&mut app, &sid, &long, false);

    let body = render_body_lines(&mut app, 40);
    for line in &body.lines {
        assert!(
            line_display_width(line) <= 40,
            "bash output line exceeds panel width: {}",
            line_display_width(line)
        );
    }
    let a_lines = body
        .lines
        .iter()
        .filter(|l| line_text(l).contains('a'))
        .count();
    assert!(
        a_lines > 1,
        "the 200-char unbroken line must hard-break across multiple lines, got {a_lines}"
    );
}

#[test]
fn bash_json_output_is_pretty_printed_and_highlighted() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_bash_with_output(&mut app, &sid, r#"{"ok":true,"items":[1,2,3]}"#, false);

    let body = render_body_lines(&mut app, 80);
    let text = body
        .lines
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("\"ok\": true"),
        "JSON output should be pretty-printed, not left as one line: {text:?}"
    );
    assert!(text.contains("\"items\": ["), "{text:?}");
    // Highlighted: at least one span in the body carries a syntect fg color.
    assert!(
        body.lines
            .iter()
            .any(|l| l.spans.iter().any(|s| s.style.fg.is_some())),
        "expected the pretty-printed JSON to be syntax-highlighted"
    );
}

#[test]
fn bash_prose_output_with_a_brace_is_not_reformatted() {
    // A shell one-liner or log line containing `{` must render untouched, not
    // be misdetected as JSON (only a body that parses as JSON *as a whole*
    // gets reformatted).
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    let output = "for f in *.rs { echo $f }  # not actually valid JSON";
    feed_bash_with_output(&mut app, &sid, output, false);

    let body = render_body_lines(&mut app, 80);
    let text = body
        .lines
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("");
    assert!(
        text.contains(output),
        "prose must render verbatim: {text:?}"
    );
}

#[test]
fn bash_output_rewraps_after_width_change() {
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    let long = "word ".repeat(30);
    feed_bash_with_output(&mut app, &sid, &long, false);

    let wide = render_body_lines(&mut app, 80);
    let narrow = render_body_lines(&mut app, 30);
    for line in &narrow.lines {
        assert!(
            line_display_width(line) <= 30,
            "re-wrapped line exceeds the new width: {}",
            line_display_width(line)
        );
    }
    assert!(
        narrow.lines.len() > wide.lines.len(),
        "the narrower width must produce more wrapped lines: {} vs {}",
        narrow.lines.len(),
        wide.lines.len()
    );
}

fn nested(app: &mut App, sid: &SessionId, parent: &str, index: u64, is_error: bool) {
    app.handle_out_event(OutEvent::NestedCall {
        session: sid.clone(),
        parent_request_id: parent.into(),
        index,
        tool: "read".into(),
        args: format!("{parent}-{index}.txt"),
        duration_ms: 7,
        is_error,
    });
}

/// Whether `needle` is on any rendered line.
fn shows(body: &RenderedBody, needle: &str) -> bool {
    body.lines.iter().any(|l| line_text(l).contains(needle))
}

#[test]
fn nested_script_calls_fold_under_their_own_script_op_latest_line_when_collapsed() {
    // ADR-0233: two scripts at once (`c1`, `c2`) interleave their reports;
    // each line lands under its own op — the latest one while collapsed,
    // every one while expanded.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_call(&mut app, &sid, 1, "script", r#"{"script":"a"}"#);
    feed_tool_call(&mut app, &sid, 2, "script", r#"{"script":"b"}"#);
    nested(&mut app, &sid, "c1", 1, false);
    nested(&mut app, &sid, "c2", 1, false);
    nested(&mut app, &sid, "c1", 2, true);
    app.handle_out_event(OutEvent::NestedCallSummary {
        session: sid.clone(),
        parent_request_id: "c1".into(),
        suppressed: 10,
        errors: 1,
    });

    // Collapsed (the default): each op shows only its latest line, and its
    // header counts the lines.
    let collapsed = render_body_lines(&mut app, 80);
    // The count is calls, not lines: two reported plus ten held back.
    let c1 = line_index_of(&collapsed, "· 12 calls");
    let c2 = line_index_of(&collapsed, "· 1 call");
    assert!(line_text(&collapsed.lines[c1]).contains("▸ script"));
    let c1_latest = line_index_of(&collapsed, "+10 more calls, 1 error");
    let c2_latest = line_index_of(&collapsed, "c2-1.txt");
    assert!(c1 < c1_latest && c1_latest < c2 && c2 < c2_latest);
    assert!(!shows(&collapsed, "c1-1.txt") && !shows(&collapsed, "c1-2.txt"));

    // Expanded: every line, in order, under the op's header.
    app.toggle_block(0);
    let body = render_body_lines(&mut app, 80);
    let header = line_index_of(&body, "▾ script");
    let first = line_index_of(&body, "#1 read  c1-1.txt  7ms");
    let second = line_index_of(&body, "#2 read  c1-2.txt  7ms");
    let summary = line_index_of(&body, "+10 more calls, 1 error");
    let other_op = line_index_of(&body, "▸ script");
    assert!(header < first && first < second && second < summary && summary < other_op);
    assert!(line_text(&body.lines[first]).contains('↳'));
    assert!(
        line_text(&body.lines[second]).contains('✗'),
        "a failed call is marked"
    );
    assert!(
        line_index_of(&body, "c2-1.txt") > other_op,
        "c2's line stays under c2"
    );
    // Every nested line belongs to its op's clickable block.
    assert_eq!(body.line_blocks[first], Some(0));
}

#[test]
fn a_background_scripts_late_reports_still_attach_to_its_op() {
    // A background script replies at once; its reports arrive after later
    // turns, and must still fold under the op that launched it.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_call(
        &mut app,
        &sid,
        1,
        "script",
        r#"{"script":"a","background":true}"#,
    );
    app.handle_out_event(OutEvent::ToolOutput {
        session: sid.clone(),
        seq: 2,
        request_id: "c1".into(),
        tool: "script".into(),
        output: "[background script x-1 started]".into(),
        content: vec![],
        is_error: false,
        duration_ms: None,
        exit_code: None,
        envelope: None,
    });
    app.handle_out_event(OutEvent::TextDelta {
        session: sid.clone(),
        seq: 3,
        text: "LATER TURN\n".into(),
    });
    nested(&mut app, &sid, "c1", 1, false);
    // An unknown parent is kept standalone, not dropped.
    nested(&mut app, &sid, "gone", 1, false);

    app.toggle_block(0);
    let body = render_body_lines(&mut app, 80);
    let late = line_index_of(&body, "c1-1.txt");
    assert!(
        late < line_index_of(&body, "LATER TURN"),
        "folded under its op"
    );
    assert!(line_index_of(&body, "gone-1.txt") > line_index_of(&body, "LATER TURN"));
}

#[test]
fn a_running_script_under_the_cap_counts_its_calls() {
    // Three calls, no summary yet: the collapsed header says three.
    let sid = SessionId::new("s1");
    let mut app = App::new_for_test(sid.clone());
    feed_tool_call(&mut app, &sid, 1, "script", r#"{"script":"a"}"#);
    for index in 1..=3 {
        nested(&mut app, &sid, "c1", index, false);
    }
    let body = render_body_lines(&mut app, 80);
    assert!(line_text(&body.lines[line_index_of(&body, "· 3 calls")]).contains("▸ script"));
    assert!(shows(&body, "c1-3.txt") && !shows(&body, "c1-2.txt"));
}
