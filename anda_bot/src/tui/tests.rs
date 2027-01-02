use std::path::PathBuf;

use anda_core::{ContentPart, Message};
use anda_engine::memory::{Conversation, ConversationStatus};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Color, Modifier},
    text::{Line, Span},
};
use tokio::sync::oneshot;

use crate::{auto_update::AutoUpdateState, config::Config, gateway};

use super::{
    action::{
        TuiActionAnswer, TuiActionResponseRequest, action_state_snapshot, action_transcript_text,
        active_pending_action, apply_action_response_to_messages,
    },
    app::App,
    input::{
        INPUT_DIVIDER_LABEL, INPUT_DIVIDER_PADDED_HEIGHT, INPUT_DIVIDER_PREFIX,
        InputCursorDirection, InputLayout, THINKING_FRAMES, THINKING_LABEL, build_input_viewport,
        input_height, input_newline_key, input_placeholder, input_prompt_prefix_width,
        input_scroll_top, input_separator_line, input_separator_lines, split_input_area,
    },
    layout::{
        centered_area, dynamic_layout_heights, dynamic_viewport_height, static_panel_height,
        status_footer_height, status_footer_panel,
    },
    render::render,
    status::{panel_header_line, status_footer_lines, status_line},
    terminal::{cleanup_inline_viewport, clear_for_reanchor},
    text::{display_width, normalize_newlines, truncate_visual},
    theme,
    transcript::{
        NOTICE_ROLE, SECONDARY_PART_MAX_LINES, chat_message_lines_for_message,
        chat_message_lines_for_messages_with_skills,
    },
    widgets::PackedLines,
};

fn chat_message_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    chat_message_lines_for_messages_with_skills(
        &app.chat.messages,
        width,
        app.prompt_skills.as_ref(),
    )
}

fn build_prompt_lines(app: &App, placeholder: &str, width: usize) -> Vec<Line<'static>> {
    build_input_viewport(app, placeholder, width as u16, u16::MAX).lines
}

fn move_cursor_vertically(
    text: &str,
    cursor: usize,
    width: u16,
    direction: InputCursorDirection,
    preferred_col: Option<u16>,
) -> (usize, u16) {
    InputLayout::new(text, width, None).move_cursor(cursor, direction, preferred_col)
}

fn test_client() -> gateway::Client {
    gateway::Client::new("http://127.0.0.1:8042".to_string(), String::new())
}

fn ready_app() -> App {
    let mut app = App::new(PathBuf::from("."), Config::default(), test_client(), false);
    app.daemon_running = true;
    app
}

#[tokio::test]
async fn memory_guide_stays_local_and_status_returns_without_blocking_chat() {
    let mut app = ready_app();
    app.client = gateway::Client::new("http://127.0.0.1:0".into(), String::new());
    app.input_buf = "/memory help".into();
    app.submit_input();
    assert_eq!(app.chat.messages.len(), 1);
    assert_eq!(app.chat.messages[0].role, NOTICE_ROLE);
    assert!(!app.chat.sending);
    app.input_buf = "/memory".into();
    app.submit_input();
    assert!(app.pending_memory.is_some());
    assert!(!app.chat.sending);
}

fn push_text_message(app: &mut App, role: &str, text: &str) {
    app.chat.messages.push(anda_core::Message {
        role: role.to_string(),
        content: vec![ContentPart::Text {
            text: text.to_string(),
        }],
        ..Default::default()
    });
}

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

#[test]
fn clear_message_view_requests_terminal_purge() {
    let mut app = ready_app();
    app.static_panel_flushed = true;
    app.flushed_message_count = 7;
    app.input_focused = false;

    app.clear_message_view();

    assert_eq!(app.flushed_message_count, 0);
    assert!(app.input_focused);
    assert!(!app.static_panel_flushed);
    assert!(app.pending_scrollback_purge);
}

#[test]
fn normalize_newlines_converts_crlf_and_cr() {
    assert_eq!(normalize_newlines("a\r\nb\rc\n"), "a\nb\nc\n");
}

#[test]
fn insert_input_text_respects_cursor_position() {
    let mut app = ready_app();
    app.input_buf = "abef".to_string();
    app.input_cursor = 2;

    app.insert_input_text("cd");

    assert_eq!(app.input_buf, "abcdef");
    assert_eq!(app.input_cursor, 4);
}

#[test]
fn insert_input_text_preserves_cjk_and_english_spaces() {
    let mut app = ready_app();

    app.insert_input_text("你 好 hello world 再 见");

    assert_eq!(app.input_buf, "你 好 hello world 再 见");
    assert_eq!(app.input_cursor, "你 好 hello world 再 见".chars().count());
}

#[test]
fn handle_paste_inserts_normalized_multiline_text() {
    let mut app = ready_app();

    app.handle_paste("first\r\nsecond\rthird".to_string());

    assert_eq!(app.input_buf, "first\nsecond\nthird");
    assert_eq!(app.input_cursor, "first\nsecond\nthird".chars().count());
}

#[test]
fn input_newline_key_accepts_shift_enter_and_ctrl_j() {
    assert!(input_newline_key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::SHIFT,
    )));
    assert!(input_newline_key(KeyEvent::new(
        KeyCode::Char('j'),
        KeyModifiers::CONTROL,
    )));
    assert!(!input_newline_key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
}

#[test]
fn move_cursor_vertically_preserves_visual_column() {
    let text = "one\ntwo\nthree";

    let (cursor, preferred_col) =
        move_cursor_vertically(text, 2, 20, InputCursorDirection::Down, None);
    assert_eq!(cursor, 6);
    assert_eq!(preferred_col, 2);

    let (cursor, preferred_col) = move_cursor_vertically(
        text,
        cursor,
        20,
        InputCursorDirection::Down,
        Some(preferred_col),
    );
    assert_eq!(cursor, 10);
    assert_eq!(preferred_col, 2);

    let (cursor, _) = move_cursor_vertically(
        text,
        cursor,
        20,
        InputCursorDirection::Up,
        Some(preferred_col),
    );
    assert_eq!(cursor, 6);
}

#[test]
fn move_cursor_vertically_handles_wrapped_lines() {
    let (cursor, preferred_col) =
        move_cursor_vertically("abcdef", 6, 3, InputCursorDirection::Up, None);

    assert_eq!(cursor, 3);
    assert_eq!(preferred_col, 0);
}

#[test]
fn build_prompt_lines_uses_continuation_prefix_for_multiline_input() {
    let mut app = ready_app();
    app.input_buf = "alpha\nbeta".to_string();
    app.input_cursor = app.input_buf.chars().count();

    let lines = build_prompt_lines(&app, "", 24);

    assert_eq!(lines.len(), 2);
    assert_eq!(line_text(&lines[0]), "❯ alpha");
    assert_eq!(line_text(&lines[1]), "  beta");
}

#[test]
fn build_prompt_lines_hides_placeholder_while_input_is_focused() {
    let app = ready_app();

    let lines = build_prompt_lines(&app, input_placeholder(&app), 24);

    assert_eq!(lines.len(), 1);
    assert_eq!(line_text(&lines[0]), "❯ ");
}

#[test]
fn input_viewport_follows_cursor_to_bottom_of_long_paste() {
    let mut app = ready_app();
    app.input_buf = "one\ntwo\nthree\nfour\nfive\nsix".to_string();
    app.input_cursor = app.input_buf.chars().count();

    let viewport = build_input_viewport(&app, "", 24, 4);
    let visible: Vec<_> = viewport.lines.iter().map(line_text).collect();

    assert_eq!(viewport.total_lines, 6);
    assert_eq!(viewport.scroll_top, 2);
    assert_eq!(visible, vec!["  three", "  four", "  five", "  six"]);
}

#[test]
fn input_viewport_keeps_cursor_line_visible_when_moved_up() {
    let mut app = ready_app();
    app.input_buf = "one\ntwo\nthree\nfour\nfive\nsix".to_string();
    app.input_cursor = 0;

    let viewport = build_input_viewport(&app, "", 24, 4);
    let visible: Vec<_> = viewport.lines.iter().map(line_text).collect();

    assert_eq!(viewport.scroll_top, 0);
    assert_eq!(visible, vec!["❯ one", "  two", "  three", "  four"]);
}

#[test]
fn input_viewport_adds_virtual_line_when_cursor_wraps_past_full_row() {
    let mut app = ready_app();
    app.input_buf = "abcd".to_string();
    app.input_cursor = app.input_buf.chars().count();

    let viewport = build_input_viewport(&app, "", input_prompt_prefix_width() + 4, 4);
    let visible: Vec<_> = viewport.lines.iter().map(line_text).collect();

    assert_eq!(viewport.cursor_row, 1);
    assert_eq!(viewport.total_lines, 2);
    assert_eq!(visible, vec!["❯ abcd", "  "]);
}

#[test]
fn input_scroll_top_tracks_cursor_without_exceeding_content() {
    assert_eq!(input_scroll_top(0, 4, 6), 0);
    assert_eq!(input_scroll_top(3, 4, 6), 0);
    assert_eq!(input_scroll_top(4, 4, 6), 1);
    assert_eq!(input_scroll_top(9, 4, 6), 2);
    assert_eq!(input_scroll_top(9, 0, 6), 0);
}

#[test]
fn input_height_reserves_space_for_separator() {
    let app = ready_app();

    assert_eq!(
        input_height(
            &app,
            Rect {
                x: 0,
                y: 0,
                width: 40,
                height: 8,
            }
        ),
        4
    );
}

#[test]
fn cleanup_inline_viewport_clears_from_viewport_top_and_moves_below_it() {
    let mut output = Vec::new();

    cleanup_inline_viewport(
        &mut output,
        Rect {
            x: 2,
            y: 4,
            width: 40,
            height: 3,
        },
    )
    .expect("cleanup succeeds");

    assert_eq!(
        String::from_utf8(output).expect("valid ansi"),
        "\u{1b}[5;3H\u{1b}[J\u{1b}[3E"
    );
}

#[test]
fn split_input_area_preserves_prompt_when_only_one_line_fits() {
    let area = Rect {
        x: 0,
        y: 0,
        width: 40,
        height: 1,
    };

    let (separator, prompt) = split_input_area(area);

    assert!(separator.is_none());
    assert_eq!(prompt, area);
}

#[test]
fn split_input_area_reserves_padding_when_room_allows() {
    let area = Rect {
        x: 2,
        y: 3,
        width: 40,
        height: 6,
    };

    let (separator, prompt) = split_input_area(area);

    assert_eq!(separator.unwrap().height, INPUT_DIVIDER_PADDED_HEIGHT);
    assert_eq!(prompt.y, area.y + INPUT_DIVIDER_PADDED_HEIGHT);
    assert_eq!(prompt.height, area.height - INPUT_DIVIDER_PADDED_HEIGHT);
}

#[test]
fn input_separator_lines_add_blank_padding_when_room_allows() {
    let app = ready_app();
    let lines = input_separator_lines(
        &app,
        Rect {
            x: 0,
            y: 0,
            width: 24,
            height: INPUT_DIVIDER_PADDED_HEIGHT,
        },
    );

    assert_eq!(line_text(&lines[0]), "");
    assert!(line_text(&lines[1]).starts_with("── compose "));
    assert_eq!(line_text(&lines[2]), "");
}

#[test]
fn input_separator_line_labels_compose_section() {
    let app = ready_app();
    let line = input_separator_line(&app, 24);

    assert!(line_text(&line).starts_with("── compose "));
}

#[test]
fn input_separator_line_shows_fixed_width_thinking_status() {
    let mut app = ready_app();
    app.chat.conversation = Some(Conversation {
        status: ConversationStatus::Submitted,
        ..Default::default()
    });

    app.animation_tick = 0;
    let first = line_text(&input_separator_line(&app, 32));
    app.animation_tick = 2;
    let second = line_text(&input_separator_line(&app, 32));
    let frame_widths: Vec<_> = THINKING_FRAMES
        .iter()
        .map(|frame| display_width(&format!("{THINKING_LABEL} {frame}")))
        .collect();

    assert!(first.starts_with("── thinking ⠋ "));
    assert!(second.starts_with("── thinking ⠙ "));
    assert_ne!(first, second);
    assert_eq!(display_width(&first), 32);
    assert_eq!(display_width(&second), 32);
    assert!(
        THINKING_FRAMES
            .iter()
            .all(|frame| display_width(frame) == 1)
    );
    assert!(frame_widths.windows(2).all(|pair| pair[0] == pair[1]));
}

#[test]
fn input_separator_title_has_no_background() {
    let app = ready_app();
    let line = input_separator_line(&app, 24);
    let label_start = INPUT_DIVIDER_PREFIX.chars().count();
    let label_end = label_start + INPUT_DIVIDER_LABEL.chars().count();

    assert!(
        line.spans[label_start..label_end]
            .iter()
            .all(|span| span.style.bg.is_none())
    );
    assert!(
        line.spans[..label_start]
            .iter()
            .any(|span| matches!(span.style.bg, Some(Color::Rgb(..))))
    );
}

#[test]
fn input_separator_line_animates_truecolor_glow() {
    let mut app = ready_app();
    app.animation_tick = 0;
    let before = input_separator_line(&app, 24);

    app.animation_tick = 8;
    let after = input_separator_line(&app, 24);

    let before_colors: Vec<_> = before.spans.iter().map(|span| span.style.fg).collect();
    let after_colors: Vec<_> = after.spans.iter().map(|span| span.style.fg).collect();
    let before_backgrounds: Vec<_> = before.spans.iter().map(|span| span.style.bg).collect();
    let after_backgrounds: Vec<_> = after.spans.iter().map(|span| span.style.bg).collect();

    assert_eq!(line_text(&before), line_text(&after));
    assert!(
        before_colors
            .iter()
            .any(|color| matches!(color, Some(Color::Rgb(..))))
    );
    assert!(
        before_backgrounds
            .iter()
            .any(|color| matches!(color, Some(Color::Rgb(..))))
    );
    assert_ne!(before_colors, after_colors);
    assert_ne!(before_backgrounds, after_backgrounds);
}

#[test]
fn chat_message_lines_render_thoughts_as_limited_dim_excerpt() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "assistant".to_string(),
        content: vec![
            ContentPart::Text {
                text: "Answer ready".to_string(),
            },
            ContentPart::Reasoning {
                text: "first line of reasoning\nsecond line that is long enough to truncate"
                    .to_string(),
            },
        ],
        ..Default::default()
    });

    let lines = chat_message_lines(&app, 28);

    assert_eq!(line_text(&lines[0]), "🐼 ❯ Answer ready");
    assert_eq!(line_text(&lines[1]), "");
    let secondary = &lines[2..lines.len() - 1];
    assert!(secondary.len() <= SECONDARY_PART_MAX_LINES);
    assert_eq!(secondary[0].spans[0].style, theme::dim_style());
    assert_eq!(secondary[0].spans[1].style, theme::dim_style());
    assert!(line_text(&secondary[0]).contains("thinking:"));
    assert!(line_text(secondary.last().expect("secondary line")).ends_with("..."));
    assert_eq!(line_text(lines.last().expect("blank line")), "");
}

#[test]
fn chat_message_lines_insert_gap_before_limited_parts() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "assistant".to_string(),
        content: vec![
            ContentPart::Text {
                text: "正文内容".to_string(),
            },
            ContentPart::ToolCall {
                name: "search".to_string(),
                args: serde_json::json!({"q": "anda"}),
                call_id: None,
            },
        ],
        ..Default::default()
    });

    let lines = chat_message_lines(&app, 80);

    assert_eq!(line_text(&lines[0]), "🐼 ❯ 正文内容");
    assert_eq!(line_text(&lines[1]), "");
    assert!(line_text(&lines[2]).starts_with("     → search("));
}

#[test]
fn chat_message_lines_expand_multiline_text() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "assistant".to_string(),
        content: vec![ContentPart::Text {
            text: "line one\nline two\nline three".to_string(),
        }],
        ..Default::default()
    });

    let lines = chat_message_lines(&app, 40);

    assert_eq!(line_text(&lines[0]), "🐼 ❯ line one");
    assert_eq!(line_text(&lines[1]), "     line two");
    assert_eq!(line_text(&lines[2]), "     line three");
    assert_eq!(line_text(&lines[3]), "");
}

#[test]
fn chat_message_lines_render_markdown_source_styles() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "assistant".to_string(),
        content: vec![ContentPart::Text {
            text: "## Title\n\nHello **bold** and `code`.".to_string(),
        }],
        ..Default::default()
    });

    let lines = chat_message_lines(&app, 80);

    assert_eq!(line_text(&lines[0]), "🐼 ❯ ## Title");
    assert!(
        lines[0].spans[1]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );
    assert_eq!(lines[0].spans[1].style.fg, Some(theme::BAMBOO_LIGHT));

    let paragraph = lines
        .iter()
        .find(|line| line_text(line).contains("Hello"))
        .expect("paragraph line");
    let bold = paragraph
        .spans
        .iter()
        .find(|span| span.content.contains("**bold**"))
        .expect("bold span");
    let code = paragraph
        .spans
        .iter()
        .find(|span| span.content.contains("`code`"))
        .expect("code span");

    assert!(bold.style.add_modifier.contains(Modifier::BOLD));
    assert_eq!(line_text(paragraph), "     Hello **bold** and `code`.");
    assert_eq!(code.style.fg, Some(theme::ACCENT_TEAL));
    assert_eq!(code.style.bg, Some(theme::FOOTER_BG));
    assert_eq!(line_text(lines.last().expect("blank line")), "");
}

#[test]
fn chat_message_lines_render_markdown_tables() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "assistant".to_string(),
        content: vec![ContentPart::Text {
            text: "| Name | Count |\n| :--- | ---: |\n| alpha | 2 |\n| beta | 10 |".to_string(),
        }],
        ..Default::default()
    });

    let lines = chat_message_lines(&app, 80);

    assert_eq!(line_text(&lines[0]), "🐼 ❯ | Name  | Count |");
    assert_eq!(line_text(&lines[1]), "     | :---- | ----: |");
    assert_eq!(line_text(&lines[2]), "     | alpha |     2 |");
    assert_eq!(line_text(&lines[3]), "     | beta  |    10 |");
    assert_eq!(line_text(lines.last().expect("blank line")), "");
}

#[test]
fn chat_message_lines_render_tool_calls_as_dim_summary() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "assistant".to_string(),
        content: vec![
            ContentPart::ToolCall {
                name: "search".to_string(),
                args: serde_json::json!({"q": "anda"}),
                call_id: None,
            },
            ContentPart::ToolCall {
                name: "tools_call".into(),
                args: serde_json::json!({"name": "read_file", "arguments": {"path": "notes.md"}}),
                call_id: None,
            },
        ],
        ..Default::default()
    });

    let lines = chat_message_lines(&app, 80);

    assert!(line_text(&lines[0]).starts_with("🐼 ❯ → search("));
    assert!(
        lines
            .iter()
            .any(|line| line_text(line).contains(r#"→ read_file({"path":"notes.md"})"#))
    );
    assert_eq!(lines[0].spans[1].style, theme::dim_style());
}

#[test]
fn chat_message_lines_render_action_card_details() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "assistant".to_string(),
        name: Some("$action".to_string()),
        content: vec![ContentPart::Action {
            name: "anda.tool_approval".to_string(),
            payload: serde_json::json!({
                "id": "act_1",
                "kind": "tool_approval",
                "tool": {"name": "shell", "label": "Shell command"},
                "title": "Approve shell command",
                "message": "The agent wants to run a local shell command.",
                "details": [
                    {"label": "Command", "value": "cargo test -p anda_bot", "format": "code"},
                    {"label": "Mode", "value": "foreground", "format": "text"}
                ],
                "approval": {"approve_label": "Approve", "deny_label": "Deny"},
                "status": "pending"
            }),
            recipients: None,
            signature: None,
        }],
        ..Default::default()
    });

    let lines = chat_message_lines(&app, 100);
    let rendered = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");

    assert!(rendered.contains("Approve shell command · pending"));
    assert!(rendered.contains("Command: cargo test -p anda_bot"));
    assert!(rendered.contains("[y] Approve  [n] Deny"));
}

#[test]
fn action_helpers_find_pending_choice_and_update_response() {
    let mut messages = vec![anda_core::Message {
        role: "assistant".to_string(),
        name: Some("$action".to_string()),
        content: vec![ContentPart::Action {
            name: "anda.user_choice".to_string(),
            payload: serde_json::json!({
                "id": "act_choice",
                "kind": "choice",
                "title": "Choose next step",
                "status": "pending",
                "choices": [
                    {"id": "ship", "label": "Ship it", "value": null, "description": "Use the current result", "input": null},
                    {"id": "custom", "label": "Custom", "value": null, "description": null, "input": {"placeholder": "Type details", "required": true, "multiline": true}}
                ]
            }),
            recipients: None,
            signature: None,
        }],
        ..Default::default()
    }];

    let action = active_pending_action(&messages).expect("pending action");
    assert_eq!(action.id, "act_choice");
    assert_eq!(action.choice_for_key('2').unwrap().id, "custom");
    assert!(action_transcript_text(&action).contains("[2] Custom (text)"));
    let before = action_state_snapshot(&messages);

    assert!(apply_action_response_to_messages(
        &mut messages,
        &super::action::ActionApiOutput {
            action_id: "act_choice".to_string(),
            conversation: 7,
            status: "selected".to_string(),
            response: serde_json::json!({"choice_id": "ship"}),
            responded_at: 123,
        },
    ));
    assert!(active_pending_action(&messages).is_none());
    let snapshot = action_state_snapshot(&messages);
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].id, "act_choice");
    assert_eq!(snapshot[0].status, "selected");
    assert_eq!(snapshot[0].response, "{\"choice_id\":\"ship\"}");
    assert_ne!(before, snapshot);
}

#[test]
fn chat_message_lines_show_tool_preview_text_without_the_envelope() {
    let message = Message {
        role: "tool".into(),
        content: vec![ContentPart::ToolOutput {
            name: "search_content".into(),
            output: anda_core::ToolPresentation {
                text: "lib.rs:2: fn run()".into(),
                ..Default::default()
            }
            .into_output(),
            is_error: None,
            call_id: None,
            remote_id: None,
        }],
        ..Default::default()
    };
    let lines = chat_message_lines_for_message(&message, 80);
    assert!(line_text(&lines[0]).contains("← search_content: lib.rs:2: fn run()"));
}

#[test]
fn chat_message_lines_limit_tool_output_to_three_lines() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "tool".to_string(),
        content: vec![ContentPart::ToolOutput {
            name: "shell".to_string(),
            output: serde_json::json!({"stdout": "a very long output line that should wrap and be truncated before it can take over the transcript area"}),
            is_error: None,
            call_id: None,
            remote_id: None,
        }],
        ..Default::default()
    });

    let lines = chat_message_lines(&app, 28);
    let secondary = &lines[..lines.len() - 1];

    assert_eq!(secondary.len(), SECONDARY_PART_MAX_LINES);
    assert!(
        secondary
            .iter()
            .all(|line| line.spans[1].style == theme::dim_style())
    );
    assert!(line_text(secondary.last().expect("secondary line")).ends_with("..."));
}

#[test]
fn chat_message_lines_render_errors_with_system_prefix() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "system".to_string(),
        content: vec![ContentPart::Text {
            text: "request failed badly".to_string(),
        }],
        ..Default::default()
    });

    let lines = chat_message_lines(&app, 40);

    assert_eq!(line_text(&lines[0]), "⚠️ ❯ request failed badly");
    assert_eq!(lines[0].spans[0].style, theme::danger_style());
    assert_eq!(lines[0].spans[1].style, theme::danger_style());
    assert_eq!(line_text(&lines[1]), "");
}

#[test]
fn chat_message_lines_keep_cjk_text_contiguous() {
    let mut app = ready_app();
    push_text_message(&mut app, "user", "前面出错了，再试试。");

    let lines = chat_message_lines(&app, 80);

    assert_eq!(line_text(&lines[0]), "❯ 前面出错了，再试试。");
    assert_eq!(display_width("前面出错了，再试试。"), 20);
}

#[test]
fn chat_message_lines_preserve_ascii_spaces_between_cjk() {
    let mut app = ready_app();
    push_text_message(&mut app, "assistant", "已 提 交，依 赖 版 本 升 级。");

    let lines = chat_message_lines(&app, 80);

    assert_eq!(line_text(&lines[0]), "🐼 ❯ 已 提 交，依 赖 版 本 升 级。");
}

#[test]
fn wrap_visual_splits_cjk_by_display_width_without_spaces() {
    let mut app = ready_app();
    app.insert_input_text("前面出错");
    let lines = build_prompt_lines(&app, "", 6);
    assert_eq!(line_text(&lines[0]), "❯ 前面");
    assert_eq!(line_text(&lines[1]), "  出错");
    assert_eq!(truncate_visual("前面出错", 7), "前面...");
}

#[test]
fn dynamic_viewport_height_excludes_static_messages() {
    let mut app = ready_app();
    let before = dynamic_viewport_height(&app, 80, 30);
    for idx in 0..6 {
        push_text_message(&mut app, "user", &format!("message {idx}"));
    }

    assert_eq!(dynamic_viewport_height(&app, 80, 30), before);
}

#[test]
fn status_footer_switches_between_help_and_status() {
    let mut app = ready_app();

    let help = status_footer_lines(&app, 80);
    assert!(line_text(&help[0]).starts_with("? "));

    app.input_focused = false;
    let status = status_footer_lines(&app, 80);
    assert!(line_text(&status[0]).starts_with("READY "));
}

#[test]
fn status_footer_shows_pending_action_shortcuts() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "assistant".to_string(),
        name: Some("$action".to_string()),
        content: vec![ContentPart::Action {
            name: "anda.tool_approval".to_string(),
            payload: serde_json::json!({
                "id": "act_1",
                "kind": "tool_approval",
                "tool": {"name": "shell"},
                "title": "Approve shell command",
                "approval": {"approve_label": "Approve", "deny_label": "Deny"},
                "status": "pending"
            }),
            recipients: None,
            signature: None,
        }],
        ..Default::default()
    });

    let lines = status_footer_lines(&app, 80);

    assert_eq!(
        line_text(lines.first().expect("action footer")),
        "ACTION Approve shell command · y Approve · n Deny"
    );
}

fn push_pending_shell_approval(app: &mut App) {
    app.chat.messages.push(anda_core::Message {
        role: "assistant".to_string(),
        name: Some("$action".to_string()),
        content: vec![ContentPart::Action {
            name: "anda.tool_approval".to_string(),
            payload: serde_json::json!({
                "id": "act_1",
                "kind": "tool_approval",
                "tool": {"name": "shell"},
                "title": "Approve shell command",
                "approval": {"approve_label": "Approve", "deny_label": "Deny"},
                "status": "pending"
            }),
            recipients: None,
            signature: None,
        }],
        ..Default::default()
    });
}

#[tokio::test]
async fn stray_keystroke_keeps_a_pending_approval_answerable() {
    let mut app = ready_app();
    push_pending_shell_approval(&mut app);

    // A mistyped character lands in the composer, which routes y/n there too.
    app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE), 40);
    assert_eq!(app.input_buf, "h");
    assert!(app.notice.contains("type y or n"));

    // The footer must stop advertising the now-inert shortcuts.
    assert_eq!(
        line_text(
            status_footer_lines(&app, 80)
                .first()
                .expect("action footer")
        ),
        "ACTION Approve shell command · type y/n + Enter · Ctrl+U clears input"
    );

    // Pressing y appends instead of approving, and the action is still pending.
    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), 40);
    assert_eq!(app.input_buf, "hy");
    assert!(!app.action_response_pending());
    assert!(app.active_pending_action().is_some());

    // Submitting the typed answer resolves it without waiting for expiry, and
    // without sending "yes" to the agent as a chat message.
    app.input_buf = "yes".to_string();
    app.input_cursor = 3;
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 40);
    assert!(app.input_buf.is_empty());
    assert!(app.action_response_pending());
    assert!(!app.chat.sending);
}

#[tokio::test]
async fn a_card_that_can_be_remembered_answers_a_with_always_allow() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "assistant".to_string(),
        name: Some("$action".to_string()),
        content: vec![ContentPart::Action {
            name: "anda.tool_approval".to_string(),
            payload: serde_json::json!({
                "id": "act_2",
                "kind": "tool_approval",
                "tool": {"name": "mcp_docs_search", "label": "MCP tool"},
                "title": "Run MCP tool: docs · search",
                "approval": {
                    "approve_label": "Approve",
                    "deny_label": "Deny",
                    "remember_label": "Always allow"
                },
                "status": "pending"
            }),
            recipients: None,
            signature: None,
        }],
        ..Default::default()
    });
    assert_eq!(
        line_text(
            status_footer_lines(&app, 100)
                .first()
                .expect("action footer")
        ),
        "ACTION Run MCP tool: docs · search · y Approve · a Always allow · n Deny"
    );
    let action = app.active_pending_action().unwrap();
    assert_eq!(
        action.answer_from_text("always"),
        Some(TuiActionAnswer::AlwaysAllow)
    );
    let request = TuiActionResponseRequest::always_allow(action.id.clone());
    assert_eq!(
        (request.approve, request.remember),
        (Some(true), Some(true))
    );

    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), 40);
    assert!(app.action_response_pending());
    assert!(app.input_buf.is_empty());
}

#[tokio::test]
async fn clearing_the_composer_restores_approval_shortcuts() {
    let mut app = ready_app();
    push_pending_shell_approval(&mut app);

    app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE), 40);
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), 40);
    assert!(app.input_buf.is_empty());
    assert_eq!(
        line_text(
            status_footer_lines(&app, 80)
                .first()
                .expect("action footer")
        ),
        "ACTION Approve shell command · y Approve · n Deny"
    );

    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), 40);
    assert!(app.input_buf.is_empty());
    assert!(app.action_response_pending());
}

#[tokio::test]
async fn typed_choice_digit_answers_a_pending_choice() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "assistant".to_string(),
        name: Some("$action".to_string()),
        content: vec![ContentPart::Action {
            name: "anda.user_choice".to_string(),
            payload: serde_json::json!({
                "id": "act_choice",
                "kind": "choice",
                "title": "Pick one",
                "choices": [
                    {"id": "keep", "label": "Keep"},
                    {"id": "custom", "label": "Custom", "input": {"required": true}},
                ],
                "status": "pending"
            }),
            recipients: None,
            signature: None,
        }],
        ..Default::default()
    });

    app.input_buf = "2".to_string();
    app.input_cursor = 1;
    app.submit_input();

    // Choice 2 needs text, so the composer switches to its draft rather than
    // sending "2" as a chat message.
    assert_eq!(
        app.choice_input
            .as_ref()
            .map(|draft| draft.choice_id.clone()),
        Some("custom".to_string())
    );
    assert!(app.input_buf.is_empty());
    assert!(!app.chat.sending);
}

#[test]
fn status_footer_height_reserves_separator_row() {
    let app = ready_app();

    assert_eq!(status_footer_height(status_footer_lines(&app, 80).len()), 3);
}

#[test]
fn status_footer_panel_starts_below_divider() {
    assert_eq!(
        status_footer_panel(Rect {
            x: 2,
            y: 4,
            width: 30,
            height: 3,
        }),
        Rect {
            x: 2,
            y: 5,
            width: 30,
            height: 2,
        }
    );
}

#[test]
fn status_footer_notice_preserves_spaces() {
    let mut app = ready_app();
    app.notice = "连 接 失 败，请 重 试。".to_string();

    let lines = status_footer_lines(&app, 80);

    assert_eq!(
        line_text(lines.first().expect("notice line")),
        "! 连 接 失 败，请 重 试。"
    );
}

#[test]
fn packed_lines_writes_each_grapheme_to_its_own_cell() {
    use ratatui::widgets::Widget;

    let area = Rect {
        x: 0,
        y: 0,
        width: 20,
        height: 1,
    };
    let mut buf = Buffer::empty(area);
    PackedLines::new(vec![Line::from(vec![
        Span::styled("❯ ", theme::accent_style()),
        Span::styled("中文", theme::body_style()),
    ])])
    .render(area, &mut buf);

    // Prefix grapheme-by-grapheme: "❯" at col 0, " " at col 1.
    assert_eq!(buf[(0, 0)].symbol(), "❯");
    assert_eq!(buf[(1, 0)].symbol(), " ");
    // CJK graphemes occupy width-2 cells: cell at col 2 holds "中"
    // and ratatui implicitly skips col 3; "文" lands at col 4.
    assert_eq!(buf[(2, 0)].symbol(), "中");
    assert_eq!(buf[(4, 0)].symbol(), "文");
    // Style preserved on the body cells.
    assert_eq!(buf[(2, 0)].fg, theme::body_style().fg.unwrap());
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::CONTROL)
}

#[test]
fn app_accessors_report_paths_and_state() {
    let app = ready_app();
    assert_eq!(app.config_file_path(), PathBuf::from("./config.yaml"));
    assert!(app.log_file_path().to_string_lossy().contains("logs"));
    assert!(!app.setup_required());
    assert!(app.chat_enabled());
    let daemon = app.runtime_daemon();
    assert_eq!(daemon.home, PathBuf::from("."));
}

#[test]
fn insert_input_text_tracks_cursor() {
    let mut app = ready_app();
    app.insert_input_text("hello");
    assert_eq!(app.input_buf, "hello");
    assert_eq!(app.input_cursor, 5);
    app.input_cursor = 0;
    app.insert_input_text("X");
    assert_eq!(app.input_buf, "Xhello");
    // Empty insert is a no-op.
    app.insert_input_text("");
    assert_eq!(app.input_buf, "Xhello");
}

#[test]
fn handle_paste_inserts_only_when_enabled() {
    let mut app = ready_app();
    app.handle_paste("pasted\r\ntext".to_string());
    assert!(app.input_buf.contains("pasted"));

    // While sending, paste is ignored.
    let mut busy = ready_app();
    busy.chat.sending = true;
    busy.handle_paste("ignored".to_string());
    assert!(busy.input_buf.is_empty());
}

#[test]
fn apply_update_state_sets_notice_once() {
    let mut app = ready_app();
    let state = AutoUpdateState {
        status: crate::auto_update::AutoUpdateStatus::Downloaded,
        latest_tag: Some("v9.9.9".to_string()),
        downloaded_path: Some("/tmp/anda".to_string()),
        ..Default::default()
    };
    assert!(app.apply_update_state(state.clone()));
    assert!(app.notice.contains("v9.9.9"));
    // Applying the same notice again is a no-op.
    assert!(!app.apply_update_state(state));

    // A state without a CLI notice does not set anything.
    let mut clean = ready_app();
    assert!(!clean.apply_update_state(AutoUpdateState::default()));
}

#[test]
fn finish_pending_update_check_handles_closed_and_empty_channels() {
    let mut app = ready_app();
    // No pending check.
    assert!(!app.finish_pending_update_check());

    // A dropped sender closes the channel.
    let (tx, rx) = oneshot::channel::<Result<AutoUpdateState, String>>();
    drop(tx);
    app.pending_update_check = Some(rx);
    assert!(!app.finish_pending_update_check());
    assert!(app.pending_update_check.is_none());

    // A delivered Ok update applies its notice.
    let (tx, rx) = oneshot::channel();
    tx.send(Ok(AutoUpdateState {
        status: crate::auto_update::AutoUpdateStatus::Downloaded,
        latest_tag: Some("v8.0.0".to_string()),
        downloaded_path: Some("/tmp/anda".to_string()),
        ..Default::default()
    }))
    .unwrap();
    app.pending_update_check = Some(rx);
    assert!(app.finish_pending_update_check());
    assert!(app.notice.contains("v8.0.0"));
}

#[tokio::test]
async fn handle_key_edits_input_buffer() {
    let mut app = ready_app();
    let w = 40;

    app.handle_key(key(KeyCode::Char('a')), w);
    app.handle_key(key(KeyCode::Char('b')), w);
    app.handle_key(key(KeyCode::Char('c')), w);
    assert_eq!(app.input_buf, "abc");

    app.handle_key(key(KeyCode::Left), w);
    assert_eq!(app.input_cursor, 2);
    app.handle_key(key(KeyCode::Backspace), w);
    assert_eq!(app.input_buf, "ac");
    app.handle_key(key(KeyCode::Delete), w);
    assert_eq!(app.input_buf, "a");

    app.handle_key(key(KeyCode::Right), w);
    app.handle_key(key(KeyCode::Home), w);
    assert_eq!(app.input_cursor, 0);
    app.handle_key(key(KeyCode::End), w);
    assert_eq!(app.input_cursor, 1);

    // Up/Down cursor movement does not panic.
    app.handle_key(key(KeyCode::Up), w);
    app.handle_key(key(KeyCode::Down), w);

    // Shift+Enter inserts a newline.
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), w);
    assert!(app.input_buf.contains('\n'));
}

#[tokio::test]
async fn handle_key_control_shortcuts() {
    let mut app = ready_app();
    app.insert_input_text("hello world");

    app.handle_key(ctrl(KeyCode::Char('a')), 40);
    assert_eq!(app.input_cursor, 0);
    app.handle_key(ctrl(KeyCode::Char('e')), 40);
    assert_eq!(app.input_cursor, app.input_buf.chars().count());
    app.handle_key(ctrl(KeyCode::Char('u')), 40);
    assert!(app.input_buf.is_empty());

    app.handle_key(ctrl(KeyCode::Char('c')), 40);
    assert!(app.should_quit);
}

#[tokio::test]
async fn handle_key_escape_toggles_input_focus() {
    let mut app = ready_app();
    app.notice = "something".to_string();
    app.handle_key(key(KeyCode::Esc), 40);
    assert!(app.notice.is_empty());
    assert!(!app.input_focused);

    // With input unfocused, a non-esc key refocuses.
    app.handle_key(key(KeyCode::Char('x')), 40);
    assert!(app.input_focused);
}

#[tokio::test]
async fn handle_key_ignored_while_sending() {
    let mut app = ready_app();
    app.chat.sending = true;
    app.handle_key(key(KeyCode::Char('z')), 40);
    assert!(app.input_buf.is_empty());
}

#[tokio::test]
async fn submit_input_handles_empty_and_text() {
    let mut app = ready_app();
    // Empty input does nothing.
    app.submit_input();
    assert!(!app.chat.sending);

    app.insert_input_text("hello there");
    app.submit_input();
    // The input buffer is cleared after submission.
    assert!(app.input_buf.is_empty());
}

#[tokio::test]
async fn bootstrap_reports_setup_or_daemon_state() {
    let home = tempfile::tempdir().unwrap();
    let mut app = App::new(
        home.path().to_path_buf(),
        Config::default(),
        test_client(),
        false,
    );
    app.bootstrap().await;
    // Either a setup notice or a daemon connection notice is produced.
    assert!(!app.notice.is_empty());
}

#[test]
fn render_draws_full_frame_without_panicking() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut app = ready_app();
    push_text_message(&mut app, "user", "hello");
    push_text_message(&mut app, "assistant", "hi there");
    app.notice = "a notice".to_string();

    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| render(frame, &app)).unwrap();

    // Render again after focusing out to exercise alternate layout.
    app.input_focused = false;
    terminal.draw(|frame| render(frame, &app)).unwrap();
}

#[test]
fn render_draws_setup_screen_when_not_ready() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut app = App::new(PathBuf::from("."), Config::default(), test_client(), false);
    app.daemon_running = false;
    app.setup.issues = vec!["model.active".to_string()];
    app.notice = "fill in config".to_string();

    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| render(frame, &app)).unwrap();
}

fn diverse_message(role: &str) -> Message {
    Message {
        role: role.to_string(),
        content: vec![
            ContentPart::Text {
                text: "# Heading\n\nbody text with `code` and a long line that should wrap across the available width nicely".to_string(),
            },
            ContentPart::Reasoning {
                text: "thinking about it".to_string(),
            },
            ContentPart::ToolCall {
                name: "shell".to_string(),
                args: serde_json::json!({"command": "ls"}),
                call_id: Some("c1".to_string()),
            },
            ContentPart::ToolOutput {
                name: "shell".to_string(),
                output: serde_json::json!({"stdout": "ok"}),
                call_id: Some("c1".to_string()),
                is_error: None,
                remote_id: None,
            },
            ContentPart::FileData {
                file_uri: "file:///tmp/a.png".to_string(),
                mime_type: Some("image/png".to_string()),
            },
            ContentPart::InlineData {
                mime_type: "image/png".to_string(),
                data: anda_core::ByteBufB64(vec![1, 2, 3]),
            },
        ],
        ..Default::default()
    }
}

#[test]
fn chat_message_lines_render_all_roles_and_parts() {
    for role in ["user", "assistant", "system", "tool", "other"] {
        let lines = chat_message_lines_for_message(&diverse_message(role), 60);
        assert!(!lines.is_empty(), "role {role} produced no lines");
    }

    let mut app = ready_app();
    app.chat.messages = vec![diverse_message("user"), diverse_message("assistant")];
    assert!(!chat_message_lines(&app, 60).is_empty());
}

#[test]
fn render_helpers_cover_state_variants() {
    let area = Rect {
        x: 0,
        y: 0,
        width: 80,
        height: 24,
    };

    // Ready app with content and a notice.
    let mut ready = ready_app();
    push_text_message(&mut ready, "user", "hi");
    ready.notice = "a notice".to_string();
    ready.input_buf = "draft input".to_string();
    ready.input_cursor = 3;

    assert!(!status_footer_lines(&ready, 80).is_empty());
    let _ = status_line(&ready, 80);
    let _ = input_placeholder(&ready);
    let _ = build_prompt_lines(&ready, input_placeholder(&ready), 80);
    let _ = panel_header_line();
    let _ = dynamic_layout_heights(&ready, area);
    let _ = dynamic_viewport_height(&ready, 80, 24);
    let _ = static_panel_height();
    let _ = input_height(&ready, area);

    // Not-ready app (setup required) exercises the alternate branches.
    let mut setup = App::new(PathBuf::from("."), Config::default(), test_client(), false);
    setup.daemon_running = false;
    setup.setup.issues = vec!["model.active".to_string()];
    let _ = status_line(&setup, 80);
    let _ = input_placeholder(&setup);
    let _ = status_footer_lines(&setup, 80);

    // Daemon down (ready setup, not running).
    let mut down = ready_app();
    down.daemon_running = false;
    let _ = status_line(&down, 80);
    let _ = input_placeholder(&down);
}

#[test]
fn centered_area_constrains_width() {
    let area = Rect {
        x: 0,
        y: 0,
        width: 100,
        height: 10,
    };
    let centered = centered_area(area, 40);
    assert!(centered.width <= 40);
    assert!(centered.x >= area.x);
    // A max wider than the area keeps the full width.
    assert_eq!(centered_area(area, 500).width, 100);
}

#[test]
fn input_layout_agrees_with_cursor_after_full_line_and_newline() {
    let mut app = ready_app();
    app.insert_input_text("abcd\nx");
    let viewport = build_input_viewport(&app, "", input_prompt_prefix_width() + 4, 4);
    assert_eq!((viewport.cursor_col, viewport.cursor_row), (1, 1));
    assert_eq!(
        viewport.lines.iter().map(line_text).collect::<Vec<_>>(),
        ["❯ abcd", "  x"]
    );
    app.move_input_cursor_vertically(InputCursorDirection::Up, 4);
    assert_eq!(app.input_cursor, 1);
    app.move_input_cursor_vertically(InputCursorDirection::Down, 4);
    assert_eq!(app.input_cursor, 6);
}

#[test]
fn input_and_transcript_preserve_commands_and_code() {
    let mut app = ready_app();
    app.handle_paste("cp 文件 备份\r\n안녕 세상\n\tprint(\"项目 备份\")".into());
    assert_eq!(
        app.input_buf,
        "cp 文件 备份\n안녕 세상\n\tprint(\"项目 备份\")"
    );
    let viewport = build_input_viewport(&app, "", 80, 4);
    assert!(line_text(&viewport.lines[2]).contains("    print(\"项目 备份\")"));
    push_text_message(
        &mut app,
        "assistant",
        "```python\n\tprint(\"项目 备份\")\n```",
    );
    let lines = chat_message_lines(&app, 80);
    assert_eq!(line_text(&lines[1]), "         print(\"项目 备份\")");
}

#[tokio::test]
async fn composer_moves_and_deletes_whole_graphemes() {
    for glyph in ["❤️", "👩‍💻", "e\u{301}", "中文"] {
        let mut app = ready_app();
        app.insert_input_text(glyph);
        if glyph == "中文" {
            app.handle_key(key(KeyCode::Backspace), 40);
            assert_eq!(app.input_buf, "中");
            continue;
        }
        app.handle_key(key(KeyCode::Left), 40);
        assert_eq!(app.input_cursor, 0, "{glyph}");
        app.handle_key(key(KeyCode::Right), 40);
        assert_eq!(app.input_cursor, glyph.chars().count());
        app.handle_key(key(KeyCode::Backspace), 40);
        assert!(app.input_buf.is_empty());
        app.insert_input_text(&format!("{glyph}X"));
        app.handle_key(key(KeyCode::Home), 40);
        app.handle_key(key(KeyCode::Delete), 40);
        assert_eq!(app.input_buf, "X");
    }
}

#[test]
fn packed_lines_and_input_use_grapheme_width() {
    use ratatui::widgets::Widget;
    for glyph in ["❤️", "👩‍💻", "⚠️", "e\u{301}"] {
        let mut app = ready_app();
        let text = format!("{glyph}X");
        app.insert_input_text(&text);
        let viewport = build_input_viewport(&app, "", 20, 4);
        assert_eq!(viewport.cursor_col as usize, display_width(&text));
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        PackedLines::new(vec![Line::from(text)]).render(area, &mut buf);
        assert_eq!(
            buf[(display_width(glyph) as u16, 0)].symbol(),
            "X",
            "{glyph}"
        );
    }
}

#[test]
fn approval_details_and_choices_remain_complete_after_wrapping() {
    let command = format!("cargo test {} -- --nocapture", "module_filter_".repeat(30));
    let approval = Message {
        role: "assistant".into(),
        content: vec![ContentPart::Action {
            name: "anda.tool_approval".into(),
            payload: serde_json::json!({
                "id": "approval", "kind": "tool_approval", "status": "pending",
                "summary": command, "command": command,
                "details": [{"label":"Workspace","value":"/tmp/项目 备份"},{"label":"Mode","value":"foreground"}]
            }),
            recipients: None,
            signature: None,
        }],
        ..Default::default()
    };
    let choice = Message {
        role: "assistant".into(),
        content: vec![ContentPart::Action {
            name: "anda.user_choice".into(),
            payload: serde_json::json!({
                "id": "choice", "kind": "choice", "status": "pending",
                "choices": (1..=6).map(|n| serde_json::json!({"id": n.to_string(),"label":format!("Option {n}"),"description":"A detailed explanation of this option. ".repeat(4)})).collect::<Vec<_>>()
            }),
            recipients: None,
            signature: None,
        }],
        ..Default::default()
    };
    for width in [60, 80, 120] {
        let body = |message| {
            chat_message_lines_for_message(message, width)
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .skip(1)
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<String>()
        };
        let text = body(&approval);
        assert!(text.contains(&command));
        assert!(text.contains("Workspace: /tmp/项目 备份"));
        assert!(text.contains("Mode: foreground"));
        assert!(text.contains("[y] Approve  [n] Deny"));
        let text = body(&choice);
        for n in 1..=6 {
            assert!(text.contains(&format!("[{n}] Option {n}")));
        }
    }
}

#[test]
fn action_errors_take_priority_over_help() {
    let mut app = ready_app();
    push_pending_shell_approval(&mut app);
    app.notice = "Action response failed: daemon unavailable".into();
    let lines = status_footer_lines(&app, 80);
    assert_eq!(lines.len(), 3);
    assert!(line_text(&lines[0]).starts_with("ACTION "));
    assert!(line_text(&lines[1]).contains("Action response failed"));
}

#[tokio::test]
async fn choice_draft_survives_failure_and_clears_only_on_success() {
    let mut app = ready_app();
    app.choice_input = Some(super::action::TuiActionChoiceDraft {
        action_id: "choice".into(),
        choice_id: "custom".into(),
        label: "Custom".into(),
        placeholder: None,
        required: true,
    });
    app.insert_input_text("Detailed response with 项目 备份");
    let original = app.input_buf.clone();
    app.client = gateway::Client::new("http://127.0.0.1:0".into(), String::new());
    app.submit_input();
    assert!(app.action_response_pending());
    assert_eq!(app.input_buf, original);
    assert!(app.choice_input.is_some());
    let (tx, rx) = oneshot::channel();
    app.pending_action_response = Some(rx);
    app.handle_key(ctrl(KeyCode::Char('u')), 40);
    app.handle_key(key(KeyCode::Esc), 40);
    assert_eq!(app.input_buf, original);
    tx.send(Err("unavailable".into())).unwrap();
    assert!(app.finish_pending_action_response());
    assert_eq!(app.input_buf, original);
    assert!(app.choice_input.is_some());
    assert!(
        status_footer_lines(&app, 80)
            .iter()
            .any(|line| line_text(line).contains("Action response failed"))
    );
    let (tx, rx) = oneshot::channel();
    app.pending_action_response = Some(rx);
    tx.send(Ok(super::action::ActionApiOutput {
        action_id: "choice".into(),
        conversation: 0,
        status: "selected".into(),
        response: serde_json::json!({"choice_id":"custom"}),
        responded_at: 1,
    }))
    .unwrap();
    assert!(app.finish_pending_action_response());
    assert!(app.input_buf.is_empty());
    assert!(app.choice_input.is_none());
}

fn restored_app() -> App {
    let mut app = ready_app();
    push_text_message(&mut app, "assistant", "restored history");
    app
}

#[test]
fn reconnect_replaces_written_history_only_with_a_restored_conversation() {
    // Nothing written yet: a restore must not purge the shell's scrollback.
    let mut app = ready_app();
    app.static_panel_flushed = true;
    app.install_connection(restored_app());
    assert!(!app.pending_scrollback_purge);
    assert!(app.static_panel_flushed);
    assert_eq!(app.chat.messages.len(), 1);

    // Nothing restored: the written transcript stays and new lines follow it.
    app.flushed_message_count = 2;
    app.install_connection(ready_app());
    assert!(!app.pending_scrollback_purge);
    assert!(app.static_panel_flushed);
    assert_eq!(app.flushed_message_count, 0);

    // A restored conversation replaces what was written.
    app.flushed_message_count = 2;
    app.install_connection(restored_app());
    assert!(app.pending_scrollback_purge);
    assert!(!app.static_panel_flushed);
    assert_eq!(app.flushed_message_count, 0);
}

#[test]
fn reanchor_keeps_scrollback_unless_the_transcript_is_purged() {
    let mut output = Vec::new();
    let cursor = clear_for_reanchor(&mut output, Position::new(0, 30), 20, false).unwrap();
    // The cursor is clamped to a screen that shrank.
    assert_eq!(cursor, Position::new(0, 19));
    assert_eq!(String::from_utf8(output).unwrap(), "\u{1b}[31;1H\u{1b}[J");

    // A purge also clears the visible tail of the old transcript, then
    // restarts the viewport at the top.
    let mut output = Vec::new();
    let cursor = clear_for_reanchor(&mut output, Position::new(0, 30), 40, true).unwrap();
    assert_eq!(cursor, Position::new(0, 0));
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "\u{1b}[1;1H\u{1b}[2J\u{1b}[3J"
    );
}

#[test]
fn local_notices_render_as_information_not_errors() {
    let mut app = ready_app();
    push_text_message(&mut app, NOTICE_ROLE, "Memory overview");

    let lines = chat_message_lines(&app, 40);

    assert_eq!(line_text(&lines[0]), "ℹ️ ❯ Memory overview");
    assert_eq!(lines[0].spans[0].style, theme::accent_style());
    assert_eq!(lines[0].spans[1].style, theme::body_style());
}

#[tokio::test]
async fn reconnect_keeps_a_draft_but_drops_a_choice_answer() {
    let home = tempfile::tempdir().unwrap();
    let mut app = App::new(home.path().into(), Config::default(), test_client(), false);
    app.insert_input_text("half-written message");
    app.start_bootstrap();
    assert_eq!(app.input_buf, "half-written message");

    let mut app = App::new(home.path().into(), Config::default(), test_client(), false);
    app.choice_input = Some(super::action::TuiActionChoiceDraft {
        action_id: "choice".into(),
        choice_id: "custom".into(),
        label: "Custom".into(),
        placeholder: None,
        required: false,
    });
    app.insert_input_text("answer for the old session");
    app.start_bootstrap();
    assert!(app.choice_input.is_none());
    assert!(app.input_buf.is_empty());
}

#[test]
fn memory_commands_keep_the_input_when_nothing_starts() {
    let mut app = ready_app();
    let command = "/memory answer 1 a long considered answer";
    app.insert_input_text(command);

    // Another memory request is still running.
    let (_tx, rx) = oneshot::channel();
    app.pending_memory = Some(rx);
    app.submit_input();
    assert_eq!(app.input_buf, command);
    assert!(app.notice.contains("already running"));

    // No inbox page is open to resolve the item number.
    app.pending_memory = None;
    app.submit_input();
    assert_eq!(app.input_buf, command);
    assert!(app.notice.contains("/memory inbox"));
    assert!(app.pending_memory.is_none());
    assert!(!app.chat.sending);
}

#[test]
fn daemon_recovery_clears_the_connection_lost_notice() {
    let mut app = ready_app();
    let (tx, rx) = oneshot::channel();
    app.pending_status = Some(rx);
    tx.send(Ok((None, false))).unwrap();
    assert!(app.finish_pending_status());
    assert!(app.notice.contains("connection lost"));

    let (tx, rx) = oneshot::channel();
    app.pending_status = Some(rx);
    tx.send(Ok((None, true))).unwrap();
    assert!(app.finish_pending_status());
    assert!(app.notice.is_empty());
}

#[test]
fn choice_draft_ends_when_its_action_is_resolved_elsewhere() {
    let mut app = ready_app();
    app.chat.messages.push(anda_core::Message {
        role: "assistant".to_string(),
        name: Some("$action".to_string()),
        content: vec![ContentPart::Action {
            name: "anda.user_choice".to_string(),
            payload: serde_json::json!({
                "id": "act_choice",
                "kind": "choice",
                "choices": [{"id": "custom", "label": "Custom", "input": {}}],
                "status": "pending"
            }),
            recipients: None,
            signature: None,
        }],
        ..Default::default()
    });
    assert!(app.refresh_actions());
    app.choice_input = Some(super::action::TuiActionChoiceDraft {
        action_id: "act_choice".into(),
        choice_id: "custom".into(),
        label: "Custom".into(),
        placeholder: None,
        required: false,
    });
    app.insert_input_text("still typing");

    app.chat.mark_changed();
    assert!(app.refresh_actions());
    assert!(app.choice_input.is_some());

    // A poll shows the card expired before the answer was sent.
    if let ContentPart::Action { payload, .. } = &mut app.chat.messages[0].content[0] {
        payload["status"] = "expired".into();
    }
    app.chat.mark_changed();
    assert!(app.refresh_actions());
    assert!(app.choice_input.is_none());
    assert!(app.input_buf.is_empty());
}

#[test]
fn paste_refocuses_the_composer() {
    let mut app = ready_app();
    app.input_focused = false;
    app.handle_paste("pasted".to_string());
    assert!(app.input_focused);
    assert_eq!(app.input_buf, "pasted");
}

#[test]
fn action_resolution_appends_one_receipt_and_unchanged_frames_do_no_work() {
    let mut app = ready_app();
    push_pending_shell_approval(&mut app);
    assert!(app.refresh_actions());
    let count = app.chat.messages.len();
    let (tx, rx) = oneshot::channel();
    app.pending_action_response = Some(rx);
    tx.send(Ok(super::action::ActionApiOutput {
        action_id: "act_1".into(),
        conversation: 0,
        status: "approved".into(),
        response: serde_json::json!({"approve":true}),
        responded_at: 1,
    }))
    .unwrap();
    assert!(app.finish_pending_action_response());
    assert!(app.refresh_actions());
    assert_eq!(app.chat.messages.len(), count + 1);
    assert!(app.active_pending_action().is_none());
    let text = chat_message_lines(&app, 80)
        .iter()
        .map(line_text)
        .collect::<String>();
    assert!(text.contains("Action act_1 approved."));
    assert_eq!(app.chat.messages.last().unwrap().role, NOTICE_ROLE);
    assert!(!app.refresh_actions());
    app.animation_tick += 1;
    app.insert_input_text("typing");
    assert!(!app.refresh_actions());
    assert_eq!(app.chat.messages.len(), count + 1);
}

#[tokio::test]
async fn stalled_http_requests_do_not_block_editing_or_quitting() {
    use axum::{
        Router,
        routing::{get, post},
    };
    let base = crate::test_support::spawn_http_mock(
        Router::new()
            .route(
                "/daemon/status",
                get(|| async { std::future::pending::<String>().await }),
            )
            .route(
                "/engine/default",
                post(|| async { std::future::pending::<String>().await }),
            )
            .route(
                "/v1/anda_bot/runtime/status",
                get(|| async { std::future::pending::<String>().await }),
            ),
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let client = gateway::Client::new(base, String::new());
    let mut app = App::new(home.path().into(), Config::default(), client, false);
    app.daemon_running = true;
    tokio::time::timeout(std::time::Duration::from_millis(200), async {
        app.start_status_refresh();
        app.chat.start_poll(Some(7));
        app.insert_input_text("/brain status");
        app.submit_input();
        tokio::task::yield_now().await;
        assert!(!app.finish_pending_status());
        assert!(!app.chat.finish_pending_poll());
        assert!(!app.finish_pending_memory());
        app.handle_key(key(KeyCode::Char('x')), 40);
        assert_eq!(app.input_buf, "x");
        app.handle_key(ctrl(KeyCode::Char('c')), 40);
        assert!(app.should_quit);
    })
    .await
    .expect("HTTP waits must not block the TUI");
}

#[tokio::test]
async fn reconnect_starts_in_background_and_quit_remains_available() {
    let home = tempfile::tempdir().unwrap();
    let mut app = App::new(home.path().into(), Config::default(), test_client(), false);
    app.daemon_running = true;
    app.insert_input_text("/reload");
    app.submit_input();
    assert!(app.input_buf.is_empty());
    assert!(!app.chat_enabled());
    assert!(app.notice.contains("Connecting"));
    assert!(!app.pending_scrollback_purge);
    app.handle_key(ctrl(KeyCode::Char('c')), 40);
    assert!(app.should_quit);
}

#[test]
fn tui_input_and_transcript_highlight_prompt_commands_and_inline_skills() {
    let mut app = ready_app();
    app.set_prompt_skills(["review-agent".to_string(), "git-assistant".to_string()]);
    app.insert_input_text("/goal 请用 $review-agent 审查，忽略 $HOME，再用 $git-assistant 提交");

    let input_lines = build_prompt_lines(&app, "", 100);
    let spans: Vec<_> = input_lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .collect();
    let goal_span = spans
        .iter()
        .find(|span| span.content.as_ref() == "/goal")
        .expect("highlighted /goal span");
    assert_eq!(goal_span.style, theme::prompt_command_style());

    let review_span = spans
        .iter()
        .find(|span| span.content.as_ref() == "$review-agent")
        .expect("highlighted $review-agent span");
    assert_eq!(review_span.style, theme::prompt_skill_style());

    let git_span = spans
        .iter()
        .find(|span| span.content.as_ref() == "$git-assistant")
        .expect("highlighted $git-assistant span");
    assert_eq!(git_span.style, theme::prompt_skill_style());

    assert!(
        !spans
            .iter()
            .any(|span| span.content.contains("$HOME") && span.style == theme::prompt_skill_style())
    );

    app.chat.messages.push(anda_core::Message {
        role: "user".into(),
        content: vec![
            "/goal 用 $review-agent 检查，不要动 `$git-assistant` 和 $HOME"
                .to_string()
                .into(),
        ],
        ..Default::default()
    });
    app.chat.messages.push(anda_core::Message {
        role: "assistant".into(),
        content: vec!["$review-agent is an assistant mention".to_string().into()],
        ..Default::default()
    });

    let msg_lines = chat_message_lines(&app, 100);
    let user_line = &msg_lines[0];
    assert!(user_line.spans.iter().any(|span| {
        span.content.as_ref() == "/goal" && span.style == theme::prompt_command_style()
    }));
    assert!(user_line.spans.iter().any(|span| {
        span.content.as_ref() == "$review-agent" && span.style == theme::prompt_skill_style()
    }));
    assert!(!user_line.spans.iter().any(|span| {
        span.content.contains("$git-assistant") && span.style == theme::prompt_skill_style()
    }));
    assert!(!user_line.spans.iter().any(|span| {
        span.content.contains("$HOME") && span.style == theme::prompt_skill_style()
    }));

    // Assistant messages must not receive user prompt-command highlighting.
    let assistant_line = msg_lines
        .iter()
        .find(|line| line_text(line).contains("assistant mention"))
        .expect("assistant line");
    assert!(
        !assistant_line
            .spans
            .iter()
            .any(|span| span.style == theme::prompt_skill_style())
    );
}
