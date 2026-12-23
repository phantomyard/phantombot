//! The conversation, as ROWS (`src/tui/transcript.ts`), R8.
//!
//! A full-screen app has a fixed height, so the transcript has to be clipped
//! before it is handed to the layout engine. This module decides which rows
//! are on screen: every message is flattened into typed lines here, the screen
//! draws exactly those lines, and a row of scroll is a row of this array.
//! Measurement and rendering cannot disagree, and a message taller than the
//! window can be scrolled THROUGH rather than being all-or-nothing.
//!
//! Deliberately pure: no terminal, no drawing. The root measures the window
//! and passes the numbers in. Every row is fitted to ONE width, [`row_columns`],
//! and the screen draws each in a one-row box exactly that wide, so a row of
//! this array cannot become two on screen. Borders still come from the frame,
//! so no glyph width can shear them.

use std::rc::Rc;

use crate::localtime;

use super::chrome::{frame_chrome_columns, frame_variant_from_env, FrameVariant};
use super::markdown::{self, Span};
use super::transcript_store::{ChatMessage, ChatMessagePart, ChatRole};

/// One row of the conversation (`TranscriptLine`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptLine {
    Header {
        role: ChatRole,
        name: String,
        time: String,
    },
    /// A tool call: `› <title>` on the left, its duration flushed right. The
    /// title is PRE-FITTED to the drawable width here — see
    /// [`fit_tool_title`], and the renderer truncates as a backstop.
    Tool { title: String, duration: String },
    /// Verbatim text (what the user typed, a notice, an error).
    Text { text: String, error: bool },
    /// A rendered markdown row: styled runs plus the markdown indent (a list
    /// level, a code block), on top of `ROW_INDENT`. Already fitted:
    /// [`row_width`] of it never exceeds the row box.
    Rich { spans: Vec<Span>, indent: usize },
    /// A blank row that must still draw a row.
    Gap,
}

/// Columns every body row is indented by. Part of the ROW — [`row_width`]
/// charges it and the screen draws it as leading spaces — never a renderer
/// padding the transcript has to know about separately.
pub const ROW_INDENT: usize = 2;

/// The narrowest body a row is wrapped to; below it the TUI says so instead.
pub const MIN_BODY_COLUMNS: usize = 20;

const ELLIPSIS: &str = "\u{2026}";

/// `14:07`, or nothing at all — history from the store carries no timestamp
/// (`timeOf`).
fn time_of(at: f64) -> String {
    if at == 0.0 || !at.is_finite() {
        return String::new();
    }
    match localtime::local_hour_minute(at as i64) {
        Some((h, m)) => format!("{h:02}:{m:02}"),
        None => String::new(),
    }
}

/// A tool title cut to what the row can actually DRAW (`fitToolTitle`).
///
/// The row draws `› ` then the title, then the duration flushed right, all
/// inside `width` (the same content width the text rows wrap to), so the
/// title is charged for both of those. Truncated rather than wrapped: a tool
/// call is a one-line note, and a second row of it would push the reply
/// itself off the screen. Measured in terminal columns and cut between
/// grapheme clusters.
fn fit_tool_title(title: &str, duration: &str, width: usize) -> String {
    let duration_width = markdown::text_width(duration);
    if width <= 2 + duration_width {
        return String::new();
    }
    let budget = width - 2 - duration_width;
    if markdown::text_width(title) <= budget {
        return title.to_string();
    }
    // The ellipsis costs a column of its own, so the content budget is short.
    format!("{}{ELLIPSIS}", markdown::slice_to_width(title, budget - 1))
}

/// Hard-wrap one logical line to `width` COLUMNS, keeping at least one row
/// (`wrap`).
///
/// This is the raw-text path (what the user typed, and error text), so it
/// wraps rather than truncating: nothing may be dropped from either. A single
/// grapheme wider than `width` gets a row to itself; at [`MIN_BODY_COLUMNS`]
/// no grapheme is (the widest is two), and below it the screen shows a notice.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        if markdown::text_width(line) <= width {
            out.push(line.to_string());
            continue;
        }
        let mut row = String::new();
        let mut used = 0usize;
        for g in markdown::graphemes(line) {
            let w = markdown::text_width(g);
            // `!row.is_empty()` keeps a too-wide grapheme on a row of its own
            // instead of looping forever on a cut that can never fit.
            if used + w > width && !row.is_empty() {
                out.push(std::mem::take(&mut row));
                used = 0;
            }
            row.push_str(g);
            used += w;
        }
        if !row.is_empty() {
            out.push(row);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Columns one transcript row may draw on a terminal `columns` wide: the
/// window minus the frame's chrome (border and body padding, which differ
/// per variant). The ONE width of the layout.
pub fn row_columns_in(columns: usize, variant: FrameVariant) -> usize {
    columns.saturating_sub(frame_chrome_columns(variant))
}

/// [`row_columns_in`] for the frame the process is running (`frameVariant()`).
pub fn row_columns(columns: usize) -> usize {
    row_columns_in(columns, frame_variant_from_env())
}

/// The terminal width below which the transcript cannot be laid out.
pub fn min_terminal_columns_in(variant: FrameVariant) -> usize {
    MIN_BODY_COLUMNS + ROW_INDENT + frame_chrome_columns(variant)
}

/// [`min_terminal_columns_in`] for the running frame.
pub fn min_terminal_columns() -> usize {
    min_terminal_columns_in(frame_variant_from_env())
}

/// True when the window is too narrow to wrap a body to [`MIN_BODY_COLUMNS`].
/// The screen shows a notice then rather than rows that overhang the window.
pub fn too_narrow_in(columns: usize, variant: FrameVariant) -> bool {
    columns < min_terminal_columns_in(variant)
}

/// [`too_narrow_in`] for the running frame.
pub fn too_narrow(columns: usize) -> bool {
    too_narrow_in(columns, frame_variant_from_env())
}

/// Columns a row DRAWS, indent included (`rowWidth`). The row invariant is
/// `row_width(line) <= row_columns(columns)` for every line: a row that fits
/// its box is one row on screen, which is what keeps a row of scroll a row of
/// screen.
pub fn row_width(line: &TranscriptLine) -> usize {
    match line {
        TranscriptLine::Gap => 0,
        TranscriptLine::Header { name, time, .. } => header_width(name, time),
        TranscriptLine::Tool { title, duration } => {
            ROW_INDENT + 2 + markdown::text_width(title) + markdown::text_width(duration)
        }
        TranscriptLine::Text { text, .. } => ROW_INDENT + markdown::text_width(text),
        TranscriptLine::Rich { spans, indent } => {
            ROW_INDENT
                + indent
                + spans
                    .iter()
                    .map(|s| markdown::text_width(&s.text))
                    .sum::<usize>()
        }
    }
}

/// ` name ` badge plus `  HH:MM`, as the header row draws it.
fn header_width(name: &str, time: &str) -> usize {
    markdown::text_width(name)
        + 2
        + if time.is_empty() {
            0
        } else {
            2 + markdown::text_width(time)
        }
}

/// The persona name cut so the header row fits `columns` (`fitName`).
fn fit_name(name: &str, time: &str, columns: usize) -> String {
    if header_width(name, time) <= columns {
        return name.to_string();
    }
    let fixed = header_width("", time);
    if columns <= fixed + 1 {
        return String::new();
    }
    format!(
        "{}{ELLIPSIS}",
        markdown::slice_to_width(name, columns - fixed - 1)
    )
}

/// Throws, under `cargo test`, on a row wider than its box. The row box
/// truncates it in production — the frame cannot break — but a truncated row
/// is text the user never sees, so every test that renders a transcript fails
/// loudly the moment any row kind stops fitting.
#[cfg(test)]
fn assert_rows_fit(lines: &[TranscriptLine], columns: usize) {
    for (i, line) in lines.iter().enumerate() {
        let width = row_width(line);
        if width > columns {
            panic!(
                "transcript row {i} ({}) is {width} columns wide in a {columns}-column row",
                line_kind(line)
            );
        }
    }
}

#[cfg(test)]
fn line_kind(line: &TranscriptLine) -> &'static str {
    match line {
        TranscriptLine::Header { .. } => "header",
        TranscriptLine::Tool { .. } => "tool",
        TranscriptLine::Text { .. } => "text",
        TranscriptLine::Rich { .. } => "rich",
        TranscriptLine::Gap => "gap",
    }
}

/// How the transcript is drawn (`TranscriptOptions`).
pub struct TranscriptOptions<'a> {
    /// Name shown on the assistant's header row.
    pub persona_name: &'a str,
    /// Formats a tool's duration; `None` while the call is still running.
    pub format_duration: &'a dyn Fn(Option<f64>) -> String,
    /// The frame the transcript is drawn in; `None` = the active variant.
    pub frame: Option<FrameVariant>,
}

/// Every row of the conversation, oldest first (`transcriptLines`).
pub fn transcript_lines(
    messages: &[Rc<ChatMessage>],
    columns: usize,
    options: &TranscriptOptions,
) -> Vec<TranscriptLine> {
    let frame = options.frame.unwrap_or_else(frame_variant_from_env);
    let box_cols = row_columns_in(columns, frame);
    // Bodies wrap to the box minus the row indent. Below the minimum the
    // screen shows a notice instead of rows, so the floor only keeps this
    // pure function total on a window nobody can read.
    let narrow = too_narrow_in(columns, frame);
    let width = (box_cols.saturating_sub(ROW_INDENT)).max(MIN_BODY_COLUMNS);
    let mut lines: Vec<TranscriptLine> = Vec::new();
    for message in messages {
        if message.notice {
            // A system line (#768): no speaker, plain text, never markdown.
            for row in wrap(&message.text, width) {
                lines.push(TranscriptLine::Text {
                    text: row,
                    error: false,
                });
            }
            lines.push(TranscriptLine::Gap);
            continue;
        }
        let is_user = message.role == ChatRole::User;
        let time = time_of(message.at);
        lines.push(TranscriptLine::Header {
            role: message.role,
            name: fit_name(
                if is_user { "you" } else { options.persona_name },
                &time,
                box_cols,
            ),
            time,
        });
        if let Some(error) = &message.error {
            // An error is not markdown and must not be reinterpreted as any:
            // a stack trace full of `*` would come out italicised and
            // half-eaten.
            for row in wrap(error, width) {
                lines.push(TranscriptLine::Text {
                    text: row,
                    error: true,
                });
            }
        } else if is_user {
            // What the user typed is shown back verbatim. Rendering their
            // own markdown would make the line they sent differ from the
            // line they see.
            for row in wrap(&message.text, width) {
                lines.push(TranscriptLine::Text {
                    text: row,
                    error: false,
                });
            }
        } else if !message.parts.is_empty() {
            // The ordered timeline: narration text runs and tool calls in the
            // order they happened. A gap row between two consecutive text
            // runs keeps separate narration sentences from jamming into one
            // block; a tool row between two runs already separates them on
            // its own.
            let mut prev_was_text = false;
            for part in &message.parts {
                match part {
                    ChatMessagePart::Tool {
                        title, duration_ms, ..
                    } => {
                        let duration = (options.format_duration)(*duration_ms);
                        for title in title.split('\n') {
                            lines.push(TranscriptLine::Tool {
                                title: fit_tool_title(title, &duration, width),
                                duration: duration.clone(),
                            });
                        }
                        prev_was_text = false;
                    }
                    ChatMessagePart::Text { text } => {
                        if prev_was_text {
                            lines.push(TranscriptLine::Gap);
                        }
                        for row in markdown::markdown_lines(text, width) {
                            lines.push(TranscriptLine::Rich {
                                spans: row.spans,
                                indent: row.indent,
                            });
                        }
                        prev_was_text = true;
                    }
                }
            }
        } else {
            // Legacy shape (history replayed from the store): tools above
            // the body.
            for tool in &message.tools {
                let duration = (options.format_duration)(tool.duration_ms);
                for title in tool.title.split('\n') {
                    lines.push(TranscriptLine::Tool {
                        title: fit_tool_title(title, &duration, width),
                        duration: duration.clone(),
                    });
                }
            }
            for row in markdown::markdown_lines(&message.text, width) {
                lines.push(TranscriptLine::Rich {
                    spans: row.spans,
                    indent: row.indent,
                });
            }
        }
        lines.push(TranscriptLine::Gap);
    }
    #[cfg(test)]
    if !narrow {
        assert_rows_fit(&lines, box_cols);
    }
    #[cfg(not(test))]
    let _ = narrow;
    lines
}

/// The window of transcript on screen (`TranscriptWindow`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptWindow {
    pub lines: Vec<TranscriptLine>,
    /// Rows hidden above and below what is drawn.
    pub above: usize,
    pub below: usize,
    /// The offset actually used, after clamping.
    pub offset: usize,
    /// The largest offset that still shows content — how far up you can go.
    pub max_offset: usize,
}

/// The `rows` of transcript on screen, `offset` rows up from the bottom
/// (`transcriptWindow`).
///
/// Offset 0 is the live bottom of the conversation, which is the only sane
/// default: the thing you are waiting for is the reply being written right
/// now. Scrolling past the top is clamped rather than wrapped or blanked — an
/// empty window would look exactly like a crash.
pub fn transcript_window(lines: &[TranscriptLine], rows: usize, offset: i64) -> TranscriptWindow {
    let height = rows.max(1);
    let max_offset = lines.len().saturating_sub(height);
    // `Math.min(Math.max(Math.round(offset), 0), maxOffset)` — callers pass a
    // whole-row offset, so rounding a fractional input lands on the same
    // clamped row.
    let at = offset.clamp(0, max_offset as i64) as usize;
    let end = lines.len() - at;
    let start = end.saturating_sub(height);
    TranscriptWindow {
        lines: lines[start..end].to_vec(),
        above: start,
        below: lines.len() - end,
        offset: at,
        max_offset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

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

    /// `Chat.tsx`'s `formatDuration`: `…` while running, else the elapsed ms.
    fn format_duration(ms: Option<f64>) -> String {
        match ms {
            None => "…".to_string(),
            Some(ms) => super::super::theme::human_duration(ms),
        }
    }

    fn lines_for(messages: &[Rc<ChatMessage>], columns: usize) -> Vec<TranscriptLine> {
        transcript_lines(
            messages,
            columns,
            &TranscriptOptions {
                persona_name: "alice",
                format_duration: &format_duration,
                frame: Some(FrameVariant::Bare),
            },
        )
    }

    #[test]
    fn row_columns_follow_the_frame_variant() {
        assert_eq!(row_columns_in(100, FrameVariant::Bare), 98);
        assert_eq!(row_columns_in(100, FrameVariant::Boxed), 96);
        assert_eq!(min_terminal_columns_in(FrameVariant::Bare), 24);
        assert_eq!(min_terminal_columns_in(FrameVariant::Boxed), 26);
        assert!(too_narrow_in(23, FrameVariant::Bare));
        assert!(!too_narrow_in(24, FrameVariant::Bare));
        // The boxed frame spends two more chrome columns, so it turns narrow
        // two columns earlier.
        assert!(too_narrow_in(25, FrameVariant::Boxed));
        assert!(!too_narrow_in(26, FrameVariant::Boxed));
        // Absent a frame option, the active variant (bare unless the env says
        // boxed in this process) is used.
        assert_eq!(
            row_columns(100),
            row_columns_in(100, frame_variant_from_env())
        );
    }

    #[test]
    fn row_width_charges_every_row_kind_and_the_indent() {
        let span = |text: &str| Span {
            text: text.to_string(),
            bold: false,
            italic: false,
            code: false,
            underline: false,
            tone: None,
        };
        assert_eq!(row_width(&TranscriptLine::Gap), 0);
        assert_eq!(
            row_width(&TranscriptLine::Header {
                role: ChatRole::User,
                name: "alice".into(),
                time: "14:07".into(),
            }),
            5 + 2 + 2 + 5
        );
        assert_eq!(
            row_width(&TranscriptLine::Text {
                text: "hello".into(),
                error: false,
            }),
            ROW_INDENT + 5
        );
        assert_eq!(
            row_width(&TranscriptLine::Tool {
                title: "read_file".into(),
                duration: "1s".into(),
            }),
            ROW_INDENT + 2 + 9 + 2
        );
        assert_eq!(
            row_width(&TranscriptLine::Rich {
                spans: vec![span("a"), span("日本")],
                indent: 2,
            }),
            ROW_INDENT + 2 + 1 + 4
        );
    }

    #[test]
    fn every_row_of_a_long_conversation_fits_its_box() {
        // transcript_lines asserts this itself under cargo test; drive it
        // through every branch (notice, error, user text, parts timeline,
        // legacy tools) with wide glyphs and long words.
        let mut error = ChatMessage::new(ChatRole::Assistant, "", at_local(9, 31));
        error.error = Some("boom 日本語 ".repeat(20));
        let mut parts = ChatMessage::new(ChatRole::Assistant, "", at_local(9, 32));
        parts.parts = vec![
            ChatMessagePart::Text {
                text: "first **bold** paragraph 日本語 ".repeat(10),
            },
            ChatMessagePart::Tool {
                title: "some_really_long_tool_name ".repeat(8),
                started_at: 0.0,
                duration_ms: Some(1_400.0),
            },
            ChatMessagePart::Text {
                text: "second".to_string(),
            },
        ];
        let mut legacy =
            ChatMessage::new(ChatRole::Assistant, "legacy **body** text", at_local(9, 33));
        legacy.tools = vec![super::super::transcript_store::ChatToolCall {
            title: "thinking".into(),
            started_at: 0.0,
            duration_ms: None,
        }];
        let mut notice = ChatMessage::new(ChatRole::Assistant, "notice 東京".repeat(30), 0.0);
        notice.notice = true;
        let messages = vec![
            user(&"word ".repeat(40), 9, 30),
            Rc::new(error),
            Rc::new(parts),
            Rc::new(legacy),
            Rc::new(notice),
        ];
        for columns in [24usize, 40, 61, 100, 160] {
            let _ = lines_for(&messages, columns);
        }
    }

    #[test]
    fn user_text_is_wrapped_not_rendered_as_markdown() {
        let lines = lines_for(&[user(&"**bold** ".repeat(20), 9, 30)], 100);
        assert!(matches!(
            &lines[0],
            TranscriptLine::Header {
                role: ChatRole::User,
                ..
            }
        ));
        let texts: Vec<String> = lines[1..]
            .iter()
            .filter_map(|l| match l {
                TranscriptLine::Text { text, error } => {
                    assert!(!error);
                    Some(text.clone())
                }
                _ => None,
            })
            .collect();
        assert!(texts.len() > 1);
        assert!(texts[0].contains("**bold**"));
        assert!(matches!(lines.last(), Some(TranscriptLine::Gap)));
    }

    #[test]
    fn error_text_wraps_as_plain_text() {
        let mut message = ChatMessage::new(ChatRole::Assistant, "", at_local(9, 30));
        message.error = Some("*a*".to_string());
        let lines = lines_for(&[Rc::new(message)], 100);
        assert!(matches!(
            &lines[1],
            TranscriptLine::Text { text, error: true } if text == "*a*"
        ));
    }

    #[test]
    fn parts_timeline_orders_text_and_tools_with_gaps_between_text_runs() {
        let mut msg = ChatMessage::new(ChatRole::Assistant, "", at_local(9, 30));
        msg.parts = vec![
            ChatMessagePart::Text {
                text: "first".to_string(),
            },
            ChatMessagePart::Tool {
                title: "read_file".to_string(),
                started_at: 0.0,
                duration_ms: Some(1_400.0),
            },
            ChatMessagePart::Text {
                text: "second".to_string(),
            },
            ChatMessagePart::Text {
                text: "third".to_string(),
            },
        ];
        let lines = lines_for(&[Rc::new(msg)], 100);
        // header, rich(first), tool, rich(second), gap, rich(third), gap
        assert!(matches!(&lines[1], TranscriptLine::Rich { .. }));
        assert!(matches!(&lines[2], TranscriptLine::Tool { duration, .. } if duration == "1s"));
        assert!(matches!(&lines[3], TranscriptLine::Rich { .. }));
        assert!(matches!(&lines[4], TranscriptLine::Gap));
        assert!(matches!(&lines[5], TranscriptLine::Rich { .. }));
        assert!(matches!(&lines[6], TranscriptLine::Gap));
    }

    #[test]
    fn legacy_history_draws_tools_then_the_body() {
        let mut msg = ChatMessage::new(ChatRole::Assistant, "the body", at_local(9, 30));
        msg.tools = vec![super::super::transcript_store::ChatToolCall {
            title: "shell".into(),
            started_at: 0.0,
            duration_ms: Some(1_400.0),
        }];
        let lines = lines_for(&[Rc::new(msg)], 100);
        assert!(
            matches!(&lines[1], TranscriptLine::Tool { title, duration } if title == "shell" && duration == "1s")
        );
        assert!(matches!(&lines[2], TranscriptLine::Rich { .. }));
    }

    #[test]
    fn running_tool_duration_is_an_ellipsis() {
        let mut msg = ChatMessage::new(ChatRole::Assistant, "hi", at_local(9, 30));
        msg.tools = vec![super::super::transcript_store::ChatToolCall {
            title: "thinking".to_string(),
            started_at: 0.0,
            duration_ms: None,
        }];
        let lines = lines_for(&[Rc::new(msg)], 100);
        assert!(matches!(&lines[1], TranscriptLine::Tool { duration, .. } if duration == "…"));
    }

    #[test]
    fn history_without_a_timestamp_draws_no_time() {
        let msg = Rc::new(ChatMessage::new(ChatRole::User, "old", 0.0));
        let lines = lines_for(&[msg], 100);
        assert!(matches!(&lines[0], TranscriptLine::Header { time, .. } if time.is_empty()));
    }

    #[test]
    fn wrap_measures_wide_glyphs_in_columns() {
        assert_eq!(wrap("日本語abc", 4), vec!["日本", "語ab", "c"]);
        assert_eq!(wrap("", 4), vec![""]);
    }

    #[test]
    fn fit_name_and_tool_title_cut_wide_text_to_columns() {
        assert_eq!(fit_name("日本語", "", 6), "日…");
        assert_eq!(fit_tool_title("日本語です", "", 4), "…");
        assert_eq!(fit_tool_title("日本語です", "", 5), "日…");
        assert_eq!(fit_tool_title("short", "1s", 20), "short");
        assert_eq!(fit_tool_title("very long tool title", "1s", 12), "very lo…");
    }

    #[test]
    fn transcript_window_clamps_offset_and_reports_what_is_hidden() {
        let lines: Vec<TranscriptLine> = (0..10)
            .map(|i| TranscriptLine::Text {
                text: format!("row {i}"),
                error: false,
            })
            .collect();
        let at_bottom = transcript_window(&lines, 3, 0);
        assert_eq!(at_bottom.lines.len(), 3);
        assert!(
            matches!(&at_bottom.lines[2], TranscriptLine::Text { text, .. } if text == "row 9")
        );
        assert_eq!(at_bottom.above, 7);
        assert_eq!(at_bottom.below, 0);
        assert_eq!(at_bottom.offset, 0);
        assert_eq!(at_bottom.max_offset, 7);

        let scrolled = transcript_window(&lines, 3, 2);
        assert!(matches!(&scrolled.lines[0], TranscriptLine::Text { text, .. } if text == "row 5"));
        assert_eq!(scrolled.above, 5);
        assert_eq!(scrolled.below, 2);
        assert_eq!(scrolled.offset, 2);

        // Past the top is clamped, never blank: the first `rows` lines stay.
        let past_top = transcript_window(&lines, 3, 99);
        assert_eq!(past_top.offset, 7);
        assert_eq!(past_top.above, 0);
        assert_eq!(past_top.below, 7);
        assert!(matches!(&past_top.lines[0], TranscriptLine::Text { text, .. } if text == "row 0"));

        // A negative offset clamps to 0 (the live bottom), and rows below 1
        // still show one row.
        assert_eq!(transcript_window(&lines, 3, -4).offset, 0);
        let one = transcript_window(&lines, 0, 0);
        assert_eq!(one.lines.len(), 1);
        assert!(matches!(&one.lines[0], TranscriptLine::Text { text, .. } if text == "row 9"));
    }

    #[test]
    fn transcript_strips_a_tool_titles_newlines_into_separate_rows() {
        let mut msg = ChatMessage::new(ChatRole::Assistant, "", at_local(9, 30));
        msg.parts = vec![ChatMessagePart::Tool {
            title: "one\ntwo".into(),
            started_at: 0.0,
            duration_ms: Some(500.0),
        }];
        let lines = lines_for(&[Rc::new(msg)], 100);
        assert!(matches!(&lines[1], TranscriptLine::Tool { title, .. } if title == "one"));
        assert!(matches!(&lines[2], TranscriptLine::Tool { title, .. } if title == "two"));
    }

    #[test]
    fn format_duration_is_an_ellipsis_while_running() {
        // A counting closure proves `format_duration` is invoked once per tool
        // (its result reused for each newline split of the title).
        let calls = Cell::new(0usize);
        let counted = |ms: Option<f64>| {
            calls.set(calls.get() + 1);
            format_duration(ms)
        };
        let mut msg = ChatMessage::new(ChatRole::Assistant, "", at_local(9, 30));
        msg.tools = vec![super::super::transcript_store::ChatToolCall {
            title: "one\ntwo".into(),
            started_at: 0.0,
            duration_ms: None,
        }];
        let lines = transcript_lines(
            &[Rc::new(msg)],
            100,
            &TranscriptOptions {
                persona_name: "alice",
                format_duration: &counted,
                frame: Some(FrameVariant::Bare),
            },
        );
        assert_eq!(calls.get(), 1);
        assert!(matches!(&lines[1], TranscriptLine::Tool { duration, .. } if duration == "…"));
        assert!(matches!(&lines[2], TranscriptLine::Tool { duration, .. } if duration == "…"));
    }
}
