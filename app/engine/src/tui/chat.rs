//! Screen 0 — the conversation (`src/tui/screens/Chat.tsx`), R8.
//!
//! The default view: header, the transcript (or the empty-state hint), the
//! frameless prompt strip with its two rules, the slash-command type-ahead,
//! the `^k` raw key inspector, and the footer legend. Everything is laid out
//! inside the body the bare frame returns; the rows are fixed by the frames
//! recorded from Ink (`app/tui-frames/chat-*.txt`, 100x40).
//!
//! The transcript is a flat list of typed rows before layout sees it
//! ([`super::transcript`], `src/tui/transcript.ts`): what is measured is what
//! is drawn, so a row of scroll is a row of screen. The session store and
//! the turn runner that feed it live in [`super::transcript_store`] and
//! [`super::turn_runner`].

use std::rc::Rc;

use super::canvas::Canvas;
use super::chrome::FrameVariant;
use super::frame::{draw_frame, rule, FooterKey, FrameSpec};
use super::layout::truncate_ellipsis;
use super::markdown;
use super::prompt_box;
use super::theme::*;

/// The type-ahead never eats more than this many rows (`MAX_COMMAND_HINTS`).
pub const MAX_COMMAND_HINTS: usize = 5;

/// The columns the bare frame consumes: the body's `paddingX={1}` on both
/// sides (`frameChromeColumns("bare")`).
const FRAME_CHROME_COLUMNS: usize = 2;

/// The command surface (advertised set, hints, completion, the `/…` vs path
/// rule) lives in [`super::slash`], derived from the canonical
/// `channels::commands::TELEGRAM_BOT_COMMANDS` table — never retyped here.
pub use super::slash::{command_hints, tui_commands, TuiCommand};

/// The conversation model is the session-owned one (`transcript_store`,
/// `chatSession.ts`); the screen only lays its messages out.
pub use super::transcript_store::{ChatMessage, ChatMessagePart, ChatRole, ChatToolCall};

/// The transcript rows and their measurement (`src/tui/transcript.ts`) are the
/// flat list of typed rows the screen draws, one row of scroll per row here.
pub use super::transcript::{
    min_terminal_columns_in, row_columns_in, too_narrow_in, transcript_lines, transcript_window,
    TranscriptLine, TranscriptOptions, TranscriptWindow, ROW_INDENT,
};

/// A tool's duration, or `…` while the call is still running
/// (`formatDuration` in `Chat.tsx`).
fn format_duration(ms: Option<f64>) -> String {
    match ms {
        None => "…".to_string(),
        Some(ms) => human_duration(ms),
    }
}

/// The prompt strip's rows as plain text for the canvas (`promptRows` in
/// `promptBox.ts`; the caret is an inverse-video flag on a segment, and the
/// canvas draws text only).
fn prompt_row_texts(view: &ChatView, prompt_width: usize) -> Vec<String> {
    let state = prompt_box::prompt_state(&view.input);
    prompt_box::prompt_rows(&state.text, state.cursor, prompt_width, false)
        .into_iter()
        .map(|row| row.iter().map(|seg| seg.text.as_str()).collect())
        .collect()
}

/// The chat screen's state as the frame needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatView {
    pub persona: String,
    /// Title-bar status: release ring and autostart state.
    pub status: String,
    pub messages: Vec<Rc<ChatMessage>>,
    /// What is typed in the prompt box.
    pub input: String,
    /// `^k` raw key inspector is open.
    pub show_keys: bool,
    /// Bytes the terminal sent, latest last.
    pub raw_keys: Vec<String>,
}

impl ChatView {
    pub fn new(persona: &str, status: &str) -> Self {
        ChatView {
            persona: persona.to_string(),
            status: status.to_string(),
            messages: Vec::new(),
            input: String::new(),
            show_keys: false,
            raw_keys: Vec::new(),
        }
    }
}

/// The footer legend (`Chat.tsx`), in order.
const CHAT_FOOTER: [FooterKey; 6] = [
    FooterKey {
        icon: Some(BADGE_SEND),
        key: "↵",
        label: "Send",
    },
    FooterKey {
        icon: Some(BADGE_SEND),
        key: "Alt+↵",
        label: "Line",
    },
    FooterKey {
        icon: Some(BADGE_RUN),
        key: "/",
        label: "Cmds",
    },
    FooterKey {
        icon: Some(BADGE_SCROLL),
        key: "↑↓",
        label: "Scroll",
    },
    FooterKey {
        icon: Some(BADGE_SETTINGS),
        key: "ctrl+s",
        label: "Settings",
    },
    FooterKey {
        icon: Some(BADGE_QUIT),
        key: "ctrl+q",
        label: "Quit",
    },
];

/// Draw one transcript row at `y` (rows are clipped to the row box width).
fn draw_transcript_line(
    canvas: &mut Canvas,
    left: usize,
    y: usize,
    line: &TranscriptLine,
    cols: usize,
) {
    let width = row_columns_in(cols, FrameVariant::Bare);
    match line {
        TranscriptLine::Gap => {}
        TranscriptLine::Header { name, time, .. } => {
            let text = if time.is_empty() {
                format!(" {name} ")
            } else {
                format!(" {name}   {time}")
            };
            canvas.put(left, y, &truncate_ellipsis(&text, width));
        }
        TranscriptLine::Tool { title, duration } => {
            let pad = " ".repeat(ROW_INDENT);
            let head = format!("{pad}› {title}");
            canvas.put(left, y, &head);
            if !duration.is_empty() {
                let x = left + width.saturating_sub(markdown::text_width(duration));
                canvas.put(x, y, duration);
            }
        }
        TranscriptLine::Text { text, .. } => {
            let pad = " ".repeat(ROW_INDENT);
            canvas.put(left, y, &truncate_ellipsis(&format!("{pad}{text}"), width));
        }
        TranscriptLine::Rich { indent, spans } => {
            let lead = " ".repeat(ROW_INDENT + indent);
            let text: String = spans.iter().map(|s| s.text.as_str()).collect();
            canvas.put(left, y, &truncate_ellipsis(&format!("{lead}{text}"), width));
        }
    }
}

/// Render the chat screen into a fresh `cols` x `rows` canvas.
///
/// The body's rows are consumed bottom-up exactly as the TSX lays them out:
/// the prompt strip's bottom rule (with a blank row of air below it), the
/// prompt rows, the top rule, then the key inspector and slash hints above
/// it, the one-row activity line, and the transcript taking whatever is left.
pub fn render_chat(view: &ChatView, version: &str, cols: usize, rows: usize) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let spec = FrameSpec {
        title: &[view.persona.as_str()],
        status: Some(view.status.clone()),
        footer: &CHAT_FOOTER,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);

    let hints: Vec<TuiCommand> = command_hints(&view.input)
        .into_iter()
        .take(MAX_COMMAND_HINTS)
        .collect();
    // The TS budget counts `rawKeys.length + 1` rows, but an empty inspector
    // still draws its `  (press any key)` line: Yoga takes that row from the
    // transcript's flexGrow box, so the visible layout is the two rows.
    let key_rows = if view.show_keys {
        1 + view.raw_keys.len().max(1)
    } else {
        0
    };
    let prompt_width = cols
        .saturating_sub(FRAME_CHROME_COLUMNS)
        .saturating_sub(2)
        .max(8);
    let prompt = prompt_row_texts(view, prompt_width);

    // Bottom-up: [marginBottom 1] [bottom rule] [prompt rows] [top rule]
    // [key inspector] [hints] [activity] [transcript ...]
    let mut y = body.bottom;
    y = y.saturating_sub(1); // the blank row marginBottom leaves below the lower rule
    let bottom_rule_row = y.saturating_sub(1);
    y = bottom_rule_row;
    y = y.saturating_sub(prompt.len());
    let prompt_top = y;
    let top_rule_row = y.saturating_sub(1);
    y = top_rule_row;
    let key_top = y.saturating_sub(key_rows);
    y = key_top;
    let hint_top = y.saturating_sub(hints.len());
    y = hint_top;
    let activity_row = y.saturating_sub(1);
    y = activity_row;
    let transcript_rows = y.saturating_sub(body.top);

    // Transcript region. `render_chat` draws the bare frame; the frame
    // variant is a parameter of the transcript helpers so the runtime slice
    // can pass the boxed one without re-deriving the width.
    let frame = FrameVariant::Bare;
    if too_narrow_in(cols, frame) {
        canvas.put(
            body.left,
            body.top,
            &format!(
                "Terminal too narrow — widen to {} columns.",
                min_terminal_columns_in(frame)
            ),
        );
    } else {
        let options = TranscriptOptions {
            persona_name: &view.persona,
            format_duration: &format_duration,
            frame: Some(frame),
        };
        let lines = transcript_lines(&view.messages, cols, &options);
        if lines.is_empty() {
            canvas.put(
                body.left,
                body.top,
                &format!("Say something to {}. ctrl+s for settings.", view.persona),
            );
        } else {
            let overflowing = lines.len() > transcript_rows;
            let view_rows = if overflowing {
                transcript_rows.saturating_sub(1)
            } else {
                transcript_rows
            };
            let window = transcript_window(&lines, view_rows, 0);
            let mut row = body.top;
            if overflowing {
                let mut marker = format!("▲ {} above", window.above);
                if window.below > 0 {
                    marker.push_str(&format!(" · ▼ {} below · End to catch up", window.below));
                }
                canvas.put(body.left, row, &marker);
                row += 1;
            }
            for line in &window.lines {
                if row >= body.top + transcript_rows {
                    break;
                }
                draw_transcript_line(&mut canvas, body.left, row, line, cols);
                row += 1;
            }
        }
    }

    // The one-row activity line is reserved; its spinner and note belong to
    // the turn-loop slice (nothing is running in the recorded frames).
    let _ = activity_row;

    // Slash-command type-ahead (paddingX 2 inside the body).
    for (i, hint) in hints.iter().enumerate() {
        let text = format!("/{}  {}", hint.name, hint.description);
        canvas.put(
            body.left + 2,
            hint_top + i,
            &truncate_ellipsis(&text, body.width.saturating_sub(4)),
        );
    }

    // `^k` key inspector (paddingX 2 inside the body).
    if view.show_keys {
        canvas.put(
            body.left + 2,
            key_top,
            "KEY INSPECTOR — ctrl+k to close, bytes the terminal sent (latest last):",
        );
        if view.raw_keys.is_empty() {
            canvas.put(body.left + 2, key_top + 1, "  (press any key)");
        } else {
            for (i, key) in view.raw_keys.iter().enumerate() {
                canvas.put(body.left + 2, key_top + 1 + i, &format!("  {key}"));
            }
        }
    }

    rule(&mut canvas, &body, top_rule_row);
    rule(&mut canvas, &body, bottom_rule_row);

    // Prompt strip (paddingX 1 inside the body).
    for (i, row) in prompt.iter().enumerate() {
        canvas.put(body.left + 1, prompt_top + i, row);
    }

    canvas
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::localtime;
    use std::path::PathBuf;

    const VERSION: &str = "0.1.0-dev";

    /// A Unix-ms instant whose local clock reads `h:m` (stepped minute by
    /// minute from a fixed UTC midnight, so the test is zone-independent).
    fn at_local(h: u32, m: u32) -> f64 {
        let mut ms =
            crate::js::parse_iso("2026-12-22T00:00:00.000Z").expect("fixed instant") as i64;
        for _ in 0..(60 * 48) {
            if localtime::local_hour_minute(ms) == Some((h, m)) {
                return ms as f64;
            }
            ms += 60_000;
        }
        panic!("no local {h:02}:{m:02} in the next 48 hours");
    }

    fn user(text: &str, h: u32, m: u32) -> Rc<ChatMessage> {
        Rc::new(ChatMessage::new(ChatRole::User, text, at_local(h, m)))
    }

    fn assistant(text: &str, h: u32, m: u32) -> Rc<ChatMessage> {
        Rc::new(ChatMessage::new(ChatRole::Assistant, text, at_local(h, m)))
    }

    fn golden(name: &str) -> Vec<String> {
        let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../app/tui-frames")
            .join(format!("{name}.txt"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        text.split('\n').map(|s| s.to_string()).collect()
    }

    fn assert_frame(canvas: &Canvas, name: &str) {
        let want: Vec<String> = golden(name)
            .into_iter()
            .map(|l| l.replace("<VERSION>", VERSION))
            .collect();
        for y in 0..40 {
            assert_eq!(
                canvas.line(y),
                want.get(y).cloned().unwrap_or_default(),
                "row {y} differs from the recorded frame {name}"
            );
        }
    }

    fn bob() -> ChatView {
        ChatView::new("bob", "channel: stable · autostart: off")
    }

    fn prompt_text(input: &str, width: usize) -> Vec<String> {
        let view = ChatView {
            input: input.to_string(),
            ..bob()
        };
        prompt_row_texts(&view, width)
            .into_iter()
            .map(|r| r.trim_end().to_string())
            .collect()
    }

    #[test]
    fn chat_empty_frame_matches_the_ink_golden() {
        let view = bob();
        let canvas = render_chat(&view, VERSION, 100, 40);
        assert_frame(&canvas, "chat-empty");
    }

    #[test]
    fn chat_transcript_frame_matches_the_ink_golden() {
        let mut view = ChatView::new("alice", "channel: stable · autostart: login");
        view.messages = vec![
            user("what is on the plan today?", 9, 30),
            assistant("Three reviews waiting: #858, #859 and the plan PR.", 9, 30),
        ];
        let canvas = render_chat(&view, VERSION, 100, 40);
        assert_frame(&canvas, "chat-transcript");
    }

    #[test]
    fn chat_slash_frame_matches_the_ink_golden() {
        let mut view = bob();
        view.input = "/".to_string();
        let canvas = render_chat(&view, VERSION, 100, 40);
        assert_frame(&canvas, "chat-slash");
    }

    #[test]
    fn chat_key_inspector_frame_matches_the_ink_golden() {
        let mut view = bob();
        view.show_keys = true;
        let canvas = render_chat(&view, VERSION, 100, 40);
        assert_frame(&canvas, "chat-key-inspector");
    }

    #[test]
    fn command_hints_follow_the_typed_prefix() {
        assert_eq!(tui_commands().len(), 11);
        let all = command_hints("/");
        assert_eq!(
            all.iter().take(5).map(|c| c.name).collect::<Vec<_>>(),
            vec!["stop", "reset", "status", "harness", "update"]
        );
        let st = command_hints("/ST");
        assert_eq!(
            st.iter().map(|c| c.name).collect::<Vec<_>>(),
            vec!["stop", "status"]
        );
        let sta = command_hints("/sta");
        assert_eq!(
            sta.iter().map(|c| c.name).collect::<Vec<_>>(),
            vec!["status"]
        );
        assert_eq!(command_hints("/status arg").len(), 0);
        assert_eq!(command_hints("hello").len(), 0);
        assert_eq!(command_hints("/zzz").len(), 0);
        assert!(all.iter().any(|c| c.name == "quit"));
        assert!(!all.iter().any(|c| c.name == "start"));
    }

    #[test]
    fn prompt_rows_prefix_the_first_row_and_wrap_like_prompt_box() {
        let rows = prompt_text("", 96);
        assert_eq!(rows, vec!["›".to_string()]);
        let rows = prompt_text("/", 96);
        assert_eq!(rows, vec!["› /".to_string()]);
        // A word that does not fit the 93-column text area moves to a
        // continuation row, which indents under the prefix.
        let long = "a".repeat(100);
        let rows = prompt_text(&long, 96);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], format!("› {}", "a".repeat(93)));
        assert_eq!(rows[1], format!("  {}", "a".repeat(7)));
    }

    #[test]
    fn prompt_rows_measure_wide_glyphs_in_columns() {
        // width 7 -> text area of 4 columns: 日本語 wraps 2 columns at a time.
        let rows = prompt_text("日本語", 7);
        assert_eq!(rows, vec!["› 日本".to_string(), "  語".to_string()]);
        // A ZWJ cluster is one grapheme and is never split across rows, even
        // when it is wider than the text area.
        let rows = prompt_text("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}", 5);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0], "› \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}");
    }

    #[test]
    fn narrow_terminal_shows_the_notice_instead_of_rows() {
        let view = bob();
        let canvas20 = render_chat(&view, VERSION, 20, 40);
        assert_eq!(canvas20.line(2), " Terminal too narrow");
        assert!(too_narrow_in(20, FrameVariant::Bare));
        assert!(!too_narrow_in(24, FrameVariant::Bare));
    }
}
