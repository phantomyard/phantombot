//! Screen 0 — the conversation (`src/tui/screens/Chat.tsx`), R8.
//!
//! The default view: header, the transcript (or the empty-state hint), the
//! frameless prompt strip with its two rules, the slash-command type-ahead,
//! the `^k` raw key inspector, and the footer legend. Everything is laid out
//! inside the body the bare frame returns; the rows are fixed by the frames
//! recorded from Ink (`app/tui-frames/chat-*.txt`, 100x40).
//!
//! The transcript is a flat list of typed rows before layout sees it
//! (`transcript.ts`): what is measured is what is drawn, so a row of scroll
//! is a row of screen. The pure helpers that feed it — the session store, the
//! turn runner and the markdown flattener — land in their own R8 slices; for
//! now a non-user line is drawn as plain prose rows (exactly what
//! `markdownLines` returns for prose with no markup).

use super::canvas::Canvas;
use super::frame::{draw_frame, rule, FooterKey, FrameSpec};
use super::layout::truncate_ellipsis;
use super::theme::*;

/// Columns every body row is indented by (`ROW_INDENT` in `transcript.ts`).
pub const ROW_INDENT: usize = 2;

/// The narrowest body a row is wrapped to; below it the TUI says so instead.
pub const MIN_BODY_COLUMNS: usize = 20;

/// The type-ahead never eats more than this many rows (`MAX_COMMAND_HINTS`).
pub const MAX_COMMAND_HINTS: usize = 5;

/// The most prompt rows shown at once (`MAX_PROMPT_ROWS` in `promptBox.ts`).
pub const MAX_PROMPT_ROWS: usize = 6;

/// The columns the bare frame consumes: the body's `paddingX={1}` on both
/// sides (`frameChromeColumns("bare")`).
const FRAME_CHROME_COLUMNS: usize = 2;

/// One slash command in the terminal's menu (`commands.ts`); the command
/// surface itself (advertised set, hints, completion, the `/…` vs path rule)
/// lives in [`super::slash`].
pub use super::slash::TuiCommand;

/// `TELEGRAM_BOT_COMMANDS` (`src/channels/commands.ts`), in menu order.
pub const TELEGRAM_BOT_COMMANDS: &[TuiCommand] = &[
    TuiCommand {
        name: "start",
        description: "Show this command list",
    },
    TuiCommand {
        name: "stop",
        description: "Abort the current turn and drop anything queued behind it",
    },
    TuiCommand {
        name: "reset",
        description: "Start a fresh context window here (history is kept and stays searchable)",
    },
    TuiCommand {
        name: "status",
        description: "Show harness, uptime, context usage",
    },
    TuiCommand {
        name: "harness",
        description: "List or switch the active harness",
    },
    TuiCommand {
        name: "update",
        description: "Install the latest phantombot release (resign — macOS-only: re-sign the current binary in place, no update/restart)",
    },
    TuiCommand {
        name: "restart",
        description: "Restart the phantombot service",
    },
    TuiCommand {
        name: "coder",
        description: "Force the coding brain on for this chat (off | default to revert)",
    },
    TuiCommand {
        name: "chattiness",
        description: "Show/hide progress bubbles here (on | off | <on|off> default)",
    },
    TuiCommand {
        name: "model",
        description: "Show or switch the active harness model (list | <slug> | coding|image <slug> | clear)",
    },
    TuiCommand {
        name: "help",
        description: "Show this command list",
    },
];

pub use super::slash::{command_hints, tui_commands};

/// Who wrote a message (`ChatMessage.role`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

/// One tool call note above an assistant body (the legacy history shape).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub title: String,
    /// Formatted duration, or `…` while the call is still running.
    pub duration: String,
}

/// One entry of an assistant message's ordered timeline
/// (`ChatMessagePart` in `chatSession.ts`).
///
/// Narration text runs and tool calls, in the order they actually happened.
/// The flat `tools` + `text` model loses that order at the data-model level,
/// so the streaming path records `parts` instead and the transcript walks
/// them in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatMessagePart {
    /// A narration text run, rendered as prose rows.
    Text { text: String },
    /// A tool call; `duration_ms` is `None` while the call is still running.
    Tool {
        title: String,
        duration_ms: Option<u64>,
    },
}

/// One message of the conversation, as far as the transcript rows need it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: Role,
    pub text: String,
    /// `HH:MM` shown after the speaker badge; empty for history with no stamp.
    pub time: String,
    /// A system line: no speaker badge, plain text, never markdown.
    pub notice: bool,
    /// Set when the message failed: the error text is wrapped verbatim and
    /// never reinterpreted as markdown.
    pub error: Option<String>,
    /// Tool notes that ran for this message (shown above the body).
    pub tools: Vec<ToolCall>,
    /// Assistant only: the ordered narration/tool timeline. History replayed
    /// from the memory store carries only `text` + `tools` and renders via
    /// the legacy tools-then-text path.
    pub parts: Vec<ChatMessagePart>,
}

impl ChatMessage {
    pub fn user(text: &str, time: &str) -> Self {
        ChatMessage {
            role: Role::User,
            text: text.to_string(),
            time: time.to_string(),
            notice: false,
            error: None,
            tools: Vec::new(),
            parts: Vec::new(),
        }
    }

    pub fn assistant(text: &str, time: &str) -> Self {
        ChatMessage {
            role: Role::Assistant,
            text: text.to_string(),
            time: time.to_string(),
            notice: false,
            error: None,
            tools: Vec::new(),
            parts: Vec::new(),
        }
    }
}

/// How `Chat.tsx` formats a tool's duration: `…` while the call is running,
/// `humanDuration(ms)` once it finished.
pub fn format_duration(duration_ms: Option<u64>) -> String {
    match duration_ms {
        None => "\u{2026}".to_string(),
        Some(ms) => human_duration(ms as f64),
    }
}

/// One transcript row (`TranscriptLine`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptLine {
    Header {
        role: Role,
        name: String,
        time: String,
    },
    /// A tool call: `› <title>` on the left, its duration flushed right.
    Tool { title: String, duration: String },
    /// Verbatim text (what the user typed, a notice, an error).
    Text { text: String, error: bool },
    /// A rendered prose row: already wrapped, carries its own indent.
    Rich { indent: usize, text: String },
    /// A blank row that must still draw a row.
    Gap,
}

/// Columns one transcript row may draw on a terminal `columns` wide: the
/// window minus the bare frame's chrome (`rowColumns`).
pub fn row_columns(columns: usize) -> usize {
    columns.saturating_sub(FRAME_CHROME_COLUMNS)
}

/// The terminal width below which the transcript cannot be laid out.
pub fn min_terminal_columns() -> usize {
    MIN_BODY_COLUMNS + ROW_INDENT + FRAME_CHROME_COLUMNS
}

/// True when the window is too narrow to wrap a body to `MIN_BODY_COLUMNS`.
pub fn too_narrow(columns: usize) -> bool {
    columns < min_terminal_columns()
}

/// Hard-wrap one logical line to `width` columns, keeping at least one row
/// (`wrap` in `transcript.ts`): the raw-text path wraps rather than truncating.
fn hard_wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for line in text.split('\n') {
        if line.chars().count() <= width {
            out.push(line.to_string());
            continue;
        }
        let mut row = String::new();
        let mut used = 0usize;
        for c in line.chars() {
            if used + 1 > width && !row.is_empty() {
                out.push(std::mem::take(&mut row));
                used = 0;
            }
            row.push(c);
            used += 1;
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

/// Plain-prose wrapping for an assistant line (`wrapSpans` in `markdown.ts`):
/// words wrap on whitespace, and trailing whitespace never starts a row.
fn prose_rows(text: &str, width: usize) -> Vec<String> {
    let limit = width.max(1);
    let mut rows: Vec<String> = Vec::new();
    for para in text.split('\n') {
        let mut row = String::new();
        let mut used = 0usize;
        for piece in split_ws_runs(para) {
            if piece.chars().all(char::is_whitespace) {
                if used > 0 && used < limit {
                    let take = piece.chars().count().min(limit - used);
                    row.extend(piece.chars().take(take));
                    used += take;
                }
                continue;
            }
            let mut word: Vec<char> = piece.chars().collect();
            while !word.is_empty() {
                let room = limit.saturating_sub(used);
                if word.len() <= room {
                    row.extend(&word);
                    used += word.len();
                    break;
                }
                if used > 0 {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                    continue;
                }
                // Longer than a whole row: hard-split it.
                row.extend(word.iter().take(limit));
                word.drain(..limit);
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
        }
        rows.push(row);
    }
    rows
}

/// Split into alternating word and whitespace runs (`split(/(\s+)/)`).
fn split_ws_runs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_ws: Option<bool> = None;
    for c in text.chars() {
        let ws = c.is_whitespace();
        if let Some(prev) = cur_ws {
            if prev != ws {
                out.push(std::mem::take(&mut cur));
            }
        }
        cur_ws = Some(ws);
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// ` name ` badge plus `  HH:MM`, as the header row draws it.
fn header_width(name: &str, time: &str) -> usize {
    name.chars().count()
        + 2
        + if time.is_empty() {
            0
        } else {
            2 + time.chars().count()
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
    let keep = columns - fixed - 1;
    let mut out: String = name.chars().take(keep).collect();
    out.push('…');
    out
}

/// A tool title cut to what the row can actually draw (`fitToolTitle`).
fn fit_tool_title(title: &str, duration: &str, width: usize) -> String {
    let dur_w = duration.chars().count();
    if width <= 2 + dur_w {
        return String::new();
    }
    let budget = width - 2 - dur_w;
    if title.chars().count() <= budget {
        return title.to_string();
    }
    let mut out: String = title.chars().take(budget.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Every row of the conversation, oldest first (`transcriptLines`).
pub fn transcript_lines(
    messages: &[ChatMessage],
    columns: usize,
    persona_name: &str,
) -> Vec<TranscriptLine> {
    let box_cols = row_columns(columns);
    let width = (box_cols.saturating_sub(ROW_INDENT)).max(MIN_BODY_COLUMNS);
    let mut lines = Vec::new();
    for message in messages {
        if message.notice {
            for row in hard_wrap(&message.text, width) {
                lines.push(TranscriptLine::Text {
                    text: row,
                    error: false,
                });
            }
            lines.push(TranscriptLine::Gap);
            continue;
        }
        let is_user = message.role == Role::User;
        let name = if is_user { "you" } else { persona_name };
        lines.push(TranscriptLine::Header {
            role: message.role,
            name: fit_name(name, &message.time, box_cols),
            time: message.time.clone(),
        });
        if let Some(error) = &message.error {
            for row in hard_wrap(error, width) {
                lines.push(TranscriptLine::Text {
                    text: row,
                    error: true,
                });
            }
        } else if is_user {
            for row in hard_wrap(&message.text, width) {
                lines.push(TranscriptLine::Text {
                    text: row,
                    error: false,
                });
            }
        } else if !message.parts.is_empty() {
            // The ordered timeline: narration text runs and tool calls in the
            // order they happened. A gap row between two consecutive text
            // runs keeps separate narration sentences from jamming into one
            // block; a tool row between two runs already separates them.
            let mut prev_was_text = false;
            for part in &message.parts {
                match part {
                    ChatMessagePart::Tool { title, duration_ms } => {
                        let duration = format_duration(*duration_ms);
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
                        for row in prose_rows(text, width) {
                            lines.push(TranscriptLine::Rich {
                                indent: 0,
                                text: row,
                            });
                        }
                        prev_was_text = true;
                    }
                }
            }
        } else {
            // Legacy shape (history replayed from the store): tools above the
            // body.
            for tool in &message.tools {
                for title in tool.title.split('\n') {
                    lines.push(TranscriptLine::Tool {
                        title: fit_tool_title(title, &tool.duration, width),
                        duration: tool.duration.clone(),
                    });
                }
            }
            for row in prose_rows(&message.text, width) {
                lines.push(TranscriptLine::Rich {
                    indent: 0,
                    text: row,
                });
            }
        }
        lines.push(TranscriptLine::Gap);
    }
    lines
}

/// The `rows` of transcript on screen, `offset` rows up from the bottom
/// (`transcriptWindow`).
pub struct TranscriptWindow {
    pub lines: Vec<TranscriptLine>,
    pub above: usize,
    pub below: usize,
    pub offset: usize,
}

pub fn transcript_window(lines: &[TranscriptLine], rows: usize, offset: usize) -> TranscriptWindow {
    let height = rows.max(1);
    let max_offset = lines.len().saturating_sub(height);
    let at = offset.min(max_offset);
    let end = lines.len() - at;
    let start = end.saturating_sub(height);
    TranscriptWindow {
        lines: lines[start..end].to_vec(),
        above: start,
        below: lines.len() - end,
        offset: at,
    }
}

/// One logical prompt line wrapped the way `layoutLine` does it: words wrap on
/// whitespace (hanging spaces are never drawn), text columns leave one cell
/// free for the caret.
fn layout_prompt_line(line: &str, text_cols: usize) -> Vec<String> {
    let gs: Vec<char> = line.chars().collect();
    let mut rows: Vec<Vec<char>> = vec![Vec::new()];
    let mut used = 0usize;
    let mut i = 0usize;
    while i < gs.len() {
        if gs[i].is_whitespace() {
            rows.last_mut().unwrap().push(gs[i]);
            used += 1;
            i += 1;
            continue;
        }
        let mut j = i;
        let mut word_w = 0usize;
        while j < gs.len() && !gs[j].is_whitespace() {
            word_w += 1;
            j += 1;
        }
        if used > 0 && used + word_w > text_cols {
            rows.push(Vec::new());
            used = 0;
        }
        for &c in &gs[i..j] {
            if used > 0 && used + 1 > text_cols {
                rows.push(Vec::new());
                used = 0;
            }
            rows.last_mut().unwrap().push(c);
            used += 1;
        }
        i = j;
    }
    // drawRow stops at the text columns: hanging whitespace is not drawn.
    rows.into_iter()
        .map(|r| r.into_iter().take(text_cols).collect::<String>())
        .collect()
}

/// The rows of the prompt box, pre-wrapped to `width` columns (`promptRows`).
///
/// The `› ` prefix sits on the first row overall; every later row aligns
/// under the text with two spaces. At most `MAX_PROMPT_ROWS` rows are shown.
pub fn prompt_rows(text: &str, width: usize) -> Vec<String> {
    let budget = width.saturating_sub(2).max(1);
    let text_cols = budget.saturating_sub(1).max(1);
    let mut rows: Vec<String> = Vec::new();
    for line in text.split('\n') {
        for row in layout_prompt_line(line, text_cols) {
            let lead = if rows.is_empty() { "› " } else { "  " };
            rows.push(format!("{lead}{row}"));
        }
    }
    if rows.len() > MAX_PROMPT_ROWS {
        let keep = rows.len() - MAX_PROMPT_ROWS;
        rows.drain(..keep);
    }
    rows
}

/// The chat screen's state as the frame needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatView {
    pub persona: String,
    /// Title-bar status: release ring and autostart state.
    pub status: String,
    pub messages: Vec<ChatMessage>,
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
    let width = row_columns(cols);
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
                let x = left + width.saturating_sub(duration.chars().count());
                canvas.put(x, y, duration);
            }
        }
        TranscriptLine::Text { text, .. } => {
            let pad = " ".repeat(ROW_INDENT);
            canvas.put(left, y, &truncate_ellipsis(&format!("{pad}{text}"), width));
        }
        TranscriptLine::Rich { indent, text } => {
            let lead = " ".repeat(ROW_INDENT + indent);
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
    let prompt = prompt_rows(&view.input, prompt_width);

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

    // Transcript region.
    if too_narrow(cols) {
        canvas.put(
            body.left,
            body.top,
            &format!(
                "Terminal too narrow — widen to {} columns.",
                min_terminal_columns()
            ),
        );
    } else {
        let lines = transcript_lines(&view.messages, cols, &view.persona);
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
    use std::path::PathBuf;

    const VERSION: &str = "0.1.0-dev";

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
            ChatMessage::user("what is on the plan today?", "09:30"),
            ChatMessage::assistant(
                "Three reviews waiting: #858, #859 and the plan PR.",
                "09:30",
            ),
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
        let rows = prompt_rows("", 96);
        assert_eq!(rows, vec!["› ".to_string()]);
        let rows = prompt_rows("/", 96);
        assert_eq!(rows, vec!["› /".to_string()]);
        // A word that does not fit the 93-column text area moves to a
        // continuation row, which indents under the prefix.
        let long = "a".repeat(100);
        let rows = prompt_rows(&long, 96);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], format!("› {}", "a".repeat(93)));
        assert_eq!(rows[1], format!("  {}", "a".repeat(7)));
    }

    #[test]
    fn narrow_terminal_shows_the_notice_instead_of_rows() {
        let view = bob();
        let canvas = render_chat(&view, VERSION, 100, 40);
        let lines = transcript_lines(&view.messages, 20, &view.persona);
        assert!(lines.is_empty());
        let canvas20 = render_chat(&view, VERSION, 20, 40);
        assert_eq!(canvas20.line(2), " Terminal too narrow");
        let narrow = too_narrow(20);
        assert!(narrow);
        assert!(!too_narrow(24));
        let _ = canvas;
    }

    #[test]
    fn transcript_wraps_long_text_and_windows_overflowing_rows() {
        let msg = ChatMessage::user(&"word ".repeat(40), "09:30");
        let lines = transcript_lines(&[msg], 100, "alice");
        assert!(lines.len() > 3);
        let rows = transcript_window(&lines, 3, 0);
        assert_eq!(rows.lines.len(), 3);
        assert!(rows.above > 0);
        assert_eq!(rows.below, 0);
    }

    /// A message with an ordered `parts` timeline (the streaming shape).
    fn timeline(parts: Vec<ChatMessagePart>) -> ChatMessage {
        let mut m = ChatMessage::assistant("", "");
        m.parts = parts;
        m
    }

    /// The kind of every row, in order, as a short tag.
    fn kinds(lines: &[TranscriptLine]) -> Vec<&'static str> {
        lines
            .iter()
            .map(|l| match l {
                TranscriptLine::Header { .. } => "header",
                TranscriptLine::Tool { .. } => "tool",
                TranscriptLine::Text { .. } => "text",
                TranscriptLine::Rich { .. } => "rich",
                TranscriptLine::Gap => "gap",
            })
            .collect()
    }

    /// The plain text of the body rows, whichever kind.
    fn texts(lines: &[TranscriptLine]) -> Vec<String> {
        lines
            .iter()
            .filter_map(|l| match l {
                TranscriptLine::Text { text, .. } => Some(text.clone()),
                TranscriptLine::Rich { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// The durations of the tool rows, in order.
    fn tool_durations(lines: &[TranscriptLine]) -> Vec<String> {
        lines
            .iter()
            .filter_map(|l| match l {
                TranscriptLine::Tool { duration, .. } => Some(duration.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn parts_timeline_renders_narration_and_tools_in_order() {
        let lines = transcript_lines(
            &[timeline(vec![
                ChatMessagePart::Text {
                    text: "Looking now".to_string(),
                },
                ChatMessagePart::Tool {
                    title: "Bash(ls)".to_string(),
                    duration_ms: Some(1500),
                },
                ChatMessagePart::Text {
                    text: "Found it".to_string(),
                },
            ])],
            80,
            "lab",
        );
        assert_eq!(kinds(&lines), vec!["header", "rich", "tool", "rich", "gap"]);
        assert_eq!(texts(&lines), vec!["Looking now", "Found it"]);
    }

    #[test]
    fn consecutive_narration_runs_get_a_gap_row_between_them() {
        let lines = transcript_lines(
            &[timeline(vec![
                ChatMessagePart::Text {
                    text: "one".to_string(),
                },
                ChatMessagePart::Text {
                    text: "two".to_string(),
                },
            ])],
            80,
            "lab",
        );
        assert_eq!(kinds(&lines), vec!["header", "rich", "gap", "rich", "gap"]);
    }

    #[test]
    fn a_tool_part_carries_its_own_duration() {
        let lines = transcript_lines(
            &[timeline(vec![
                ChatMessagePart::Tool {
                    title: "Bash(ls)".to_string(),
                    duration_ms: Some(1500),
                },
                ChatMessagePart::Tool {
                    title: "Read(x)".to_string(),
                    duration_ms: None,
                },
            ])],
            80,
            "lab",
        );
        // 1500ms rounds to 2s through humanDuration; a running call shows ….
        assert_eq!(tool_durations(&lines), vec!["2s", "\u{2026}"]);
        assert_eq!(format_duration(Some(65_000)), "1m 05s");
        assert_eq!(format_duration(Some(0)), "0s");
    }

    #[test]
    fn an_error_still_overrides_the_timeline_and_stays_raw() {
        let mut msg = timeline(vec![ChatMessagePart::Text {
            text: "**not markdown**".to_string(),
        }]);
        msg.error = Some("boom".to_string());
        let lines = transcript_lines(&[msg], 80, "lab");
        assert_eq!(kinds(&lines), vec!["header", "text", "gap"]);
        assert_eq!(texts(&lines), vec!["boom"]);
    }

    #[test]
    fn history_without_parts_still_renders_tools_above_the_body() {
        // Turns replayed from the memory store carry only `text` + `tools`;
        // they keep the legacy layout rather than collapsing to nothing.
        let mut msg = ChatMessage::assistant("done", "");
        msg.tools = vec![ToolCall {
            title: "ls".to_string(),
            duration: "\u{2026}".to_string(),
        }];
        let lines = transcript_lines(&[msg], 80, "lab");
        assert_eq!(kinds(&lines), vec!["header", "tool", "rich", "gap"]);
    }

    #[test]
    fn a_tool_part_title_with_newlines_gets_one_row_per_line() {
        let lines = transcript_lines(
            &[timeline(vec![ChatMessagePart::Tool {
                title: "first\nsecond".to_string(),
                duration_ms: Some(3000),
            }])],
            80,
            "lab",
        );
        assert_eq!(kinds(&lines), vec!["header", "tool", "tool", "gap"]);
        assert_eq!(tool_durations(&lines), vec!["3s", "3s"]);
    }
}
