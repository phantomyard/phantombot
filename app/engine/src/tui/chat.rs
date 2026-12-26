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

use std::collections::BTreeMap;

use super::canvas::{Canvas, Color, Style};
use super::chrome::FrameVariant;
use super::frame::{draw_frame, Body, FooterKey, FrameSpec};
use super::image_drop;
use super::layout::truncate_ellipsis;
use super::markdown;
use super::markdown::{Span, Tone};
use super::prompt_box::{self, PromptSeg, PromptState};
use super::slash;
use super::stable_input::InkKey;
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
/// `promptBox.ts`).
#[cfg(test)]
fn prompt_row_texts(view: &ChatView, prompt_width: usize) -> Vec<String> {
    prompt_row_segs(view, prompt_width)
        .into_iter()
        .map(|row| row.iter().map(|seg| seg.text.as_str()).collect())
        .collect()
}

/// The prompt strip's styled rows (`promptRows` in `promptBox.ts`): each
/// segment carries its caret (inverse) and tone, at the view's own cursor
/// (`input.cursor` in `Chat.tsx`), not at the end of the text.
fn prompt_row_segs(view: &ChatView, prompt_width: usize) -> Vec<Vec<PromptSeg>> {
    prompt_box::prompt_rows(&view.input, view.cursor, prompt_width, false)
}

/// The chat screen's state as the frame needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatView {
    pub persona: String,
    /// Title-bar status: release ring and autostart state.
    pub status: String,
    /// Loud-state override for the status text (`autostart: off` on the
    /// default phantom renders red; everything else keeps the dim bar).
    pub status_color: Option<Color>,
    pub messages: Vec<Rc<ChatMessage>>,
    /// What is typed in the prompt box.
    pub input: String,
    /// The caret inside `input` in graphemes (`input.cursor` in `Chat.tsx`):
    /// ←/→ and ^a/^e move it, and the prompt strip inverts the cell it sits
    /// on. A new view starts on the empty box (0); the shell's
    /// `states.chat.input.cursor` is copied in on every sync.
    pub cursor: usize,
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
            status_color: None,
            messages: Vec::new(),
            input: String::new(),
            cursor: 0,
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

/// Write `text` in `style` clipped to `max_cols` display columns; returns the
/// display columns consumed and the chars written. `Canvas` holds one char per
/// cell, so a cursor advances by the char count, never by the columns: a wide
/// or combining char would otherwise shift everything drawn after it.
fn put_styled_clipped(
    canvas: &mut Canvas,
    x: usize,
    y: usize,
    max_cols: usize,
    text: &str,
    style: Style,
) -> (usize, usize) {
    let fitted = markdown::slice_to_width(text, max_cols);
    let w = markdown::text_width(&fitted);
    let n = fitted.chars().count();
    canvas.put_styled(x, y, &fitted, style);
    (w, n)
}

/// The semantic tone of a markdown span resolved to a style (`toneColor` in
/// `Chat.tsx`; code carries the ok tone whether or not a tone was given).
fn span_style(span: &Span) -> Style {
    let base = match span.tone {
        Some(Tone::Dim) => dim_style(),
        Some(Tone::Accent) => accent_style(),
        Some(Tone::Ok) => ok_style(),
        None if span.code => ok_style(),
        None => Style::new(),
    };
    let mut s = base;
    if span.bold {
        s = s.bold();
    }
    if span.italic {
        s = s.italic();
    }
    if span.underline {
        s = s.underline();
    }
    s
}

/// Draw a run of spans at `(left, y)` clipped to `width` columns.
fn draw_spans(canvas: &mut Canvas, left: usize, y: usize, spans: &[Span], width: usize) {
    let fitted = markdown::truncate_spans(spans, width);
    let mut x = left;
    let mut used = 0usize;
    for span in &fitted {
        let remaining = width - used;
        let (w, n) = put_styled_clipped(canvas, x, y, remaining, &span.text, span_style(span));
        x += n;
        used += w;
    }
}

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
        TranscriptLine::Header { name, time, role } => {
            let bg = if *role == ChatRole::User {
                COLOR_ACCENT
            } else {
                COLOR_OK
            };
            let badge_style = Style::new().bg(bg).fg(Color::Black).bold();
            let badge = format!(" {name} ");
            let (badge_w, badge_n) =
                put_styled_clipped(canvas, left, y, width, &badge, badge_style);
            if !time.is_empty() && width > badge_w {
                let time_text = format!("  {time}");
                put_styled_clipped(
                    canvas,
                    left + badge_n,
                    y,
                    width - badge_w,
                    &time_text,
                    dim_style(),
                );
            }
        }
        TranscriptLine::Tool { title, duration } => {
            let pad = " ".repeat(ROW_INDENT);
            let head = format!("{pad}› {title}");
            canvas.put_styled(left, y, &truncate_ellipsis(&head, width), dim_style());
            if !duration.is_empty() {
                let dw = markdown::text_width(duration);
                if dw > 0 && dw <= width {
                    let x = left + width - dw;
                    canvas.put_styled(x, y, duration, dim_style());
                }
            }
        }
        TranscriptLine::Text { text, error } => {
            let pad = " ".repeat(ROW_INDENT);
            let row = truncate_ellipsis(&format!("{pad}{text}"), width);
            if *error {
                canvas.put_styled(left, y, &row, bad_style());
            } else {
                canvas.put(left, y, &row);
            }
        }
        TranscriptLine::Rich { indent, spans } => {
            let lead = " ".repeat(ROW_INDENT + indent);
            let (lead_w, lead_n) = put_styled_clipped(canvas, left, y, width, &lead, Style::new());
            if width > lead_w {
                draw_spans(canvas, left + lead_n, y, spans, width - lead_w);
            }
        }
    }
}

/// The chat screen's row accounting at one size (`Chat.tsx`'s render body):
/// the prompt box's wrap width and wrapped rows, the key inspector, the slash
/// hints, and the rows the transcript gets. The TS writes the last of these
/// into `pageRef`/`promptWidthRef` during render so the key handler reads the
/// layout the user actually sees.
struct ChatLayout {
    prompt_width: usize,
    prompt: Vec<Vec<PromptSeg>>,
    hints: Vec<TuiCommand>,
    prompt_top: usize,
    top_rule_row: usize,
    bottom_rule_row: usize,
    key_top: usize,
    hint_top: usize,
    activity_row: usize,
    transcript_rows: usize,
}

fn chat_layout(view: &ChatView, cols: usize, body: Body) -> ChatLayout {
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
    let prompt = prompt_row_segs(view, prompt_width);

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

    ChatLayout {
        prompt_width,
        prompt,
        hints,
        prompt_top,
        top_rule_row,
        bottom_rule_row,
        key_top,
        hint_top,
        activity_row,
        transcript_rows,
    }
}

/// The values `Chat.tsx` writes into its refs during render and the key
/// handler reads before the next key (`pageRef`, `promptWidthRef`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatMetrics {
    /// `pageRef.current`: the transcript rows on screen (PgUp/PgDn move by
    /// `page - 1`).
    pub page: i64,
    /// `promptWidthRef.current`: the width the prompt box wraps to.
    pub prompt_width: usize,
}

/// The chat's render-time ref writes, without a frame to paint: the loop
/// calls this after painting and hands the result to
/// [`super::app_shell::Shell::after_render`].
pub fn chat_metrics(view: &ChatView, cols: usize, rows: usize) -> ChatMetrics {
    // The geometry is read off the same frame the render draws, so the two
    // cannot drift; the frame's text is thrown away.
    let mut scratch = Canvas::new(cols, rows);
    let spec = FrameSpec {
        title: &[view.persona.as_str()],
        status: Some(view.status.clone()),
        status_color: view.status_color,
        footer: &CHAT_FOOTER,
    };
    let body = draw_frame(&mut scratch, rows, &spec, "");
    let layout = chat_layout(view, cols, body);
    ChatMetrics {
        page: layout.transcript_rows as i64,
        prompt_width: layout.prompt_width,
    }
}

/// The turn in flight as the activity line reads it (`turnState` in
/// `Chat.tsx`: `busy`, `busySince` and the `activity` label).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatBusy<'a> {
    /// `busySince` — when the turn started (Unix ms), for the elapsed counter.
    pub since_ms: u64,
    /// `activity` — the step the phantom is on ("thinking", a tool title).
    pub activity: &'a str,
}

/// The chat screen's live state (`Chat.tsx`'s runtime props): where the
/// transcript is scrolled and the activity line while a turn runs.
///
/// The recorded frames were taken with nothing running and the transcript at
/// the live bottom, which is [`ChatRuntime::default`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatRuntime<'a> {
    /// `scroll`: rows scrolled UP from the live bottom (0 = following).
    pub scroll: i64,
    /// The turn in flight; `None` when idle.
    pub busy: Option<ChatBusy<'a>>,
    /// `useSpinnerFrame(true)`: the frame the activity line shows.
    pub spinner: &'a str,
    /// The clock the elapsed seconds count from `since_ms`.
    pub now_ms: u64,
}

impl Default for ChatRuntime<'_> {
    fn default() -> Self {
        ChatRuntime {
            scroll: 0,
            busy: None,
            spinner: super::brain_test::spinner_frame(0),
            now_ms: 0,
        }
    }
}

/// `useElapsedSeconds` in `Spinner.tsx`: whole seconds since `since_ms`,
/// never negative.
pub fn elapsed_seconds(now_ms: u64, since_ms: u64) -> u64 {
    now_ms.saturating_sub(since_ms) / 1000
}

/// Render the chat screen into a fresh `cols` x `rows` canvas.
///
/// The body's rows are consumed bottom-up exactly as the TSX lays them out:
/// the prompt strip's bottom rule (with a blank row of air below it), the
/// prompt rows, the top rule, then the key inspector and slash hints above
/// it, the one-row activity line, and the transcript taking whatever is left.
pub fn render_chat(view: &ChatView, version: &str, cols: usize, rows: usize) -> Canvas {
    render_chat_with(view, &ChatRuntime::default(), version, cols, rows).0
}

/// What one chat render produced: the frame, the offset it actually drew the
/// transcript at, and the refs `Chat.tsx` wrote during the same render.
#[derive(Debug)]
pub struct ChatFrame {
    pub canvas: Canvas,
    /// `view.offset` after the clamp, written back into the scroll state
    /// (`setScroll(view.offset)` in `Chat.tsx`).
    pub offset: i64,
    pub metrics: ChatMetrics,
}

/// Render the chat screen with its live state and hand back EVERYTHING the
/// render knows: the frame, the clamped scroll offset, and the refs the key
/// handler reads next (`pageRef`, `promptWidthRef`).
///
/// The metrics come off the layout this render already computed, so the loop
/// neither re-lays the transcript nor loses the offset the frame was drawn
/// at.
pub fn render_chat_frame(
    view: &ChatView,
    runtime: &ChatRuntime<'_>,
    version: &str,
    cols: usize,
    rows: usize,
) -> ChatFrame {
    let mut canvas = Canvas::new(cols, rows);
    let spec = FrameSpec {
        title: &[view.persona.as_str()],
        status: Some(view.status.clone()),
        status_color: view.status_color,
        footer: &CHAT_FOOTER,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let layout = chat_layout(view, cols, body);
    let ChatLayout {
        prompt,
        hints,
        key_top,
        hint_top,
        prompt_top,
        top_rule_row,
        bottom_rule_row,
        activity_row,
        transcript_rows,
        prompt_width,
    } = layout;

    // Transcript region. `render_chat` draws the bare frame; the frame
    // variant is a parameter of the transcript helpers so the runtime slice
    // can pass the boxed one without re-deriving the width.
    let frame = FrameVariant::Bare;
    let mut offset = 0i64;
    if too_narrow_in(cols, frame) {
        canvas.put_styled(
            body.left,
            body.top,
            &format!(
                "Terminal too narrow — widen to {} columns.",
                min_terminal_columns_in(frame)
            ),
            dim_style(),
        );
    } else {
        let options = TranscriptOptions {
            persona_name: &view.persona,
            format_duration: &format_duration,
            frame: Some(frame),
        };
        let lines = transcript_lines(&view.messages, cols, &options);
        if lines.is_empty() {
            canvas.put_styled(
                body.left,
                body.top,
                &format!("Say something to {}. ctrl+s for settings.", view.persona),
                dim_style(),
            );
        } else {
            let overflowing = lines.len() > transcript_rows;
            let view_rows = if overflowing {
                transcript_rows.saturating_sub(1)
            } else {
                transcript_rows
            };
            let window = transcript_window(&lines, view_rows, runtime.scroll);
            offset = window.offset as i64;
            let mut row = body.top;
            if overflowing {
                let mut marker = format!("▲ {} above", window.above);
                if window.below > 0 {
                    marker.push_str(&format!(" · ▼ {} below · End to catch up", window.below));
                }
                canvas.put_styled(body.left, row, &marker, dim_style());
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

    // The one-row activity line (`Activity` in `Chat.tsx`): while a turn runs
    // it carries the spinner, the step the phantom is on, the elapsed seconds
    // and `ctrl+c interrupts`; idle it is a single dim space.
    match &runtime.busy {
        Some(busy) => draw_activity(&mut canvas, &body, activity_row, runtime, busy),
        None => canvas.put_styled(body.left + 1, activity_row, " ", dim_style()),
    }

    // Slash-command type-ahead (paddingX 2 inside the body): the `/name`
    // accent over the dim description.
    for (i, hint) in hints.iter().enumerate() {
        let spans = [
            Span {
                text: format!("/{}", hint.name),
                bold: false,
                italic: false,
                code: false,
                underline: false,
                tone: Some(Tone::Accent),
            },
            Span {
                text: format!("  {}", hint.description),
                bold: false,
                italic: false,
                code: false,
                underline: false,
                tone: Some(Tone::Dim),
            },
        ];
        draw_spans(
            &mut canvas,
            body.left + 2,
            hint_top + i,
            &spans,
            body.width.saturating_sub(4),
        );
    }

    // `^k` key inspector (paddingX 2 inside the body).
    if view.show_keys {
        canvas.put_styled(
            body.left + 2,
            key_top,
            "KEY INSPECTOR — ctrl+k to close, bytes the terminal sent (latest last):",
            dim_style(),
        );
        if view.raw_keys.is_empty() {
            canvas.put_styled(body.left + 2, key_top + 1, "  (press any key)", dim_style());
        } else {
            for (i, key) in view.raw_keys.iter().enumerate() {
                canvas.put_styled(
                    body.left + 2,
                    key_top + 1 + i,
                    &format!("  {key}"),
                    accent_style(),
                );
            }
        }
    }

    // The prompt strip's two rules: accent, dimmed while a turn is running
    // (`borderColor={busy ? theme.dim : theme.accent}`).
    let dashes: String = std::iter::repeat_n('─', body.width).collect();
    let rule_style = if runtime.busy.is_some() {
        dim_style()
    } else {
        accent_style()
    };
    canvas.put_styled(body.left, top_rule_row, &dashes, rule_style);
    canvas.put_styled(body.left, bottom_rule_row, &dashes, rule_style);

    // Prompt strip (paddingX 1 inside the body): the caret inverts and the
    // tone segments are dim/accent (`<Text inverse>` / `seg.tone`).
    for (i, row) in prompt.iter().enumerate() {
        let mut x = body.left + 1;
        let mut used = 0usize;
        for seg in row {
            let style = if seg.caret {
                Style::new().reverse()
            } else {
                match seg.tone {
                    Some(Tone::Dim) => dim_style(),
                    Some(Tone::Accent) => accent_style(),
                    _ => Style::new(),
                }
            };
            let (w, n) = put_styled_clipped(
                &mut canvas,
                x,
                prompt_top + i,
                prompt_width.saturating_sub(used),
                &seg.text,
                style,
            );
            x += n;
            used += w;
        }
    }

    ChatFrame {
        canvas,
        offset,
        metrics: ChatMetrics {
            page: transcript_rows as i64,
            prompt_width,
        },
    }
}

/// Render the chat screen with its live state: the transcript scrolled to
/// `runtime.scroll`, the prompt rules dimmed and the activity line drawn
/// while a turn runs.
///
/// Returns the frame and the offset it drew at after the clamp
/// (`view.offset`), which the loop writes back into the scroll state
/// (`setScroll(view.offset)` in `Chat.tsx`).
pub fn render_chat_with(
    view: &ChatView,
    runtime: &ChatRuntime<'_>,
    version: &str,
    cols: usize,
    rows: usize,
) -> (Canvas, i64) {
    let frame = render_chat_frame(view, runtime, version, cols, rows);
    (frame.canvas, frame.offset)
}

/// The live activity line (`Activity` in `Chat.tsx`): one row inside the
/// body's `paddingX={1}` — the spinner and the step at the left, the seconds
/// counter right after the note, `ctrl+c interrupts` pinned to the right
/// edge, and the note cut — never wrapped — to whatever is left.
fn draw_activity(
    canvas: &mut Canvas,
    body: &Body,
    row: usize,
    runtime: &ChatRuntime<'_>,
    busy: &ChatBusy<'_>,
) {
    let left = body.left + 1;
    let inner = body.width.saturating_sub(2);
    if inner == 0 {
        return;
    }
    let spinner = format!("{} ", runtime.spinner);
    let (w, n) = put_styled_clipped(canvas, left, row, inner, &spinner, accent_style());
    let mut x = left + n;
    let mut used = w;
    let right = "ctrl+c interrupts";
    let right_w = markdown::text_width(right);
    let elapsed = format!(" · {}s", elapsed_seconds(runtime.now_ms, busy.since_ms));
    let elapsed_w = markdown::text_width(&elapsed);
    if inner >= used + elapsed_w + right_w {
        let note_w = inner - used - elapsed_w - right_w;
        let note = truncate_ellipsis(busy.activity, note_w);
        let (nw, nn) = put_styled_clipped(canvas, x, row, note_w, &note, dim_style());
        x += nn;
        used += nw;
        let (ew, en) = put_styled_clipped(canvas, x, row, inner - used, &elapsed, dim_style());
        x += en;
        used += ew;
        // One char per cell: step over the free columns from here, so a wide
        // note does not push the pinned text past the right edge.
        x += inner - used - right_w;
        put_styled_clipped(canvas, x, row, right_w, right, dim_style());
    } else {
        // Too narrow for the whole line: keep the spinner and the step, cut
        // the rest (Ink's `wrap="truncate"` on the flexible texts).
        let note = truncate_ellipsis(busy.activity, inner - used);
        put_styled_clipped(canvas, x, row, inner - used, &note, dim_style());
    }
}

// ---------------------------------------------------------------------------
// Chat screen key handling (`Chat.tsx`'s `useInput`)
// ---------------------------------------------------------------------------

/// `CHAT_CHROME_ROWS` in `Chat.tsx`: the rows the chrome takes inside the
/// frame (header, gap, activity, input box, footer, slack).
pub const CHAT_CHROME_ROWS: usize = 8;

/// The goal column of a run of ↑↓, valid only while the box is EXACTLY as
/// the last vertical move left it (`goalRef` in `Chat.tsx`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalColumn {
    pub text: String,
    pub cursor: usize,
    pub goal: usize,
}

/// A run of typed text that may turn out to be a dropped image
/// (`dropRunRef` in `Chat.tsx`): the box before the run's first chunk, the
/// box right after its last chunk, and the text typed since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropRun {
    pub before: PromptState,
    pub after: PromptState,
    pub text: String,
}

/// The Chat screen's `useState` + `useRef` set that its `useInput` reads and
/// writes (`Chat.tsx`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatKeyState {
    pub input: PromptState,
    /// Rows scrolled UP from the live bottom; 0 = following the newest line.
    pub scroll: i64,
    /// ^k raw key inspector is open.
    pub show_keys: bool,
    /// `pageRef`: transcript rows on screen, written by the host each render.
    pub page: i64,
    /// `promptWidthRef`: the width the box is wrapped to, written by the host
    /// each render.
    pub prompt_width: usize,
    pub goal: Option<GoalColumn>,
    /// `imagesRef`: dropped images by token number, cleared on send.
    pub images: BTreeMap<usize, String>,
    pub drop_run: Option<DropRun>,
}

impl Default for ChatKeyState {
    fn default() -> Self {
        ChatKeyState {
            input: prompt_box::prompt_state(""),
            scroll: 0,
            show_keys: false,
            // `pageRef = useRef(10)`, `promptWidthRef = useRef(8)`.
            page: 10,
            prompt_width: 8,
            goal: None,
            images: BTreeMap::new(),
            drop_run: None,
        }
    }
}

/// What a keypress on the Chat screen asks the caller to do
/// (`Chat.tsx`'s `useInput`: `session.abortTurn`, `onQuit`, `onSettings`,
/// `sendBox`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatKeyAction {
    /// ^c — `session.abortTurn("stop")`; it never quits.
    Abort,
    /// ^q — `onQuit()`.
    Quit,
    /// ^s — `onSettings()`.
    Settings,
    /// `sendBox(text)`: `text` is the trimmed box (a command is checked on
    /// it), `attached` is that text with its `[attached: …]` lines
    /// (`withAttachedImages`). The held images are cleared either way.
    Send { text: String, attached: String },
}

/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Whether a chunk is plain text that goes into the box as typed
/// (`isPlainText` in `Chat.tsx`): no key with a meaning of its own, no
/// modifier and no line break. Only such chunks join a drop run (#729).
pub fn is_plain_text(input: &str, key: &InkKey) -> bool {
    !input.is_empty()
        && !input.chars().any(|c| c == '\r' || c == '\n')
        && !key.ctrl
        && !key.meta
        && !key.super_
        && !key.hyper
        && !key.return_
        && !key.escape
        && !key.tab
        && !key.backspace
        && !key.delete
        && !key.up_arrow
        && !key.down_arrow
        && !key.left_arrow
        && !key.right_arrow
        && !key.page_up
        && !key.page_down
        && !key.home
        && !key.end
}

/// `scrollBy(rows)` in `Chat.tsx`: clamp at the live bottom (0).
fn scroll_by(state: &mut ChatKeyState, rows: i64) {
    state.scroll = state.scroll.saturating_add(rows).max(0);
}

/// `/\r\n?/g` → `"\n"`: CRLF and lone CR both normalise to LF.
fn normalise_newlines(chunk: &str) -> String {
    let mut out = String::with_capacity(chunk.len());
    let mut chars = chunk.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

/// `/^(.+)\n$/` in JavaScript: a non-empty body on ONE line followed by a
/// single trailing newline (`.` never matches a line terminator).
fn batched_enter(normalised: &str) -> Option<&str> {
    let body = normalised.strip_suffix('\n')?;
    if body.is_empty() {
        return None;
    }
    if body
        .chars()
        .any(|c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    Some(body)
}

/// `settleDropRun()` in `Chat.tsx`: judge a settled run of typed text as a
/// dropped-image path list and swap it for `[Image #n]` tokens. Returns
/// whether the box changed.
///
/// A run the box has moved on from since (its last state is no longer what
/// is in the box) is dropped, never applied.
pub fn settle_drop_run(state: &mut ChatKeyState, inbox: &str) -> bool {
    let Some(run) = state.drop_run.take() else {
        return false;
    };
    // Something else changed the box since: nothing safe to swap.
    if state.input != run.after {
        return false;
    }
    let Some(stashed) = image_drop::stash_dropped_images(&run.text, inbox) else {
        return false;
    };
    let mut tokens: Vec<String> = Vec::with_capacity(stashed.len());
    for path in stashed {
        let n = image_drop::next_image_number(&state.images);
        state.images.insert(n, path);
        tokens.push(image_drop::image_token(n));
    }
    state.input = prompt_box::insert_at_cursor(&run.before, &format!("{} ", tokens.join(" ")));
    true
}

/// `typeText(chunk)` in `Chat.tsx`: type plain text into the box, as part of
/// the current drop run (the host runs the settle timer for `DROP_SETTLE_MS`).
fn type_text(state: &mut ChatKeyState, chunk: &str) {
    let joins = state
        .drop_run
        .as_ref()
        .is_some_and(|run| state.input == run.after);
    // A run the box has moved on from is judged (and found stale) first; the
    // settle finds `input != run.after` and drops it without touching the box.
    let before = match &state.drop_run {
        Some(run) if joins => run.before.clone(),
        _ => state.input.clone(),
    };
    if state.drop_run.is_some() && !joins {
        state.drop_run = None;
    }
    let after = prompt_box::insert_at_cursor(&state.input, chunk);
    state.input = after.clone();
    let text = match &state.drop_run {
        Some(run) if joins => format!("{}{chunk}", run.text),
        _ => chunk.to_string(),
    };
    state.drop_run = Some(DropRun {
        before,
        after,
        text,
    });
}

/// `sendBox(text)` in `Chat.tsx`: the box's images are taken (and cleared)
/// and attached to the text. The caller checks `command_name(text)` for the
/// command branch.
fn send_box(state: &mut ChatKeyState, text: &str) -> ChatKeyAction {
    let images = std::mem::take(&mut state.images);
    ChatKeyAction::Send {
        text: text.to_string(),
        attached: image_drop::with_attached_images(text, &images),
    }
}

/// Apply one keypress exactly as `Chat.tsx`'s `useInput` does.
///
/// `input` and `key` are Ink's `(char, key)` arguments (`keypress::decode_input`
/// produces them). `inbox` is `inboxDir(conversation)` — where a dropped image
/// is stashed when its run settles.
pub fn apply_key(
    state: &mut ChatKeyState,
    input: &str,
    key: &InkKey,
    inbox: &str,
) -> Option<ChatKeyAction> {
    // Any key but plain text ends the run of typed text, so a drop is judged
    // BEFORE the key acts: Enter right after a drop sends the image, a
    // Backspace deletes from its token (#729).
    if !is_plain_text(input, key) {
        settle_drop_run(state, inbox);
    }
    // ^c interrupts the TURN, it never quits. Reason "stop", the same one
    // `/stop` uses.
    if key.ctrl && input == "c" {
        return Some(ChatKeyAction::Abort);
    }
    if key.ctrl && input == "q" {
        return Some(ChatKeyAction::Quit);
    }
    if key.ctrl && input == "s" {
        return Some(ChatKeyAction::Settings);
    }
    if key.ctrl && input == "k" {
        state.show_keys = !state.show_keys;
        return None;
    }
    // Scrolling works WHILE A TURN IS RUNNING, so it sits above any `busy`
    // gate. `page = Math.max(1, pageRef.current - 1)`.
    let page = (state.page - 1).max(1);
    if key.page_up {
        scroll_by(state, page);
        return None;
    }
    if key.page_down {
        scroll_by(state, -page);
        return None;
    }
    if key.shift && key.up_arrow {
        scroll_by(state, 1);
        return None;
    }
    if key.shift && key.down_arrow {
        scroll_by(state, -1);
        return None;
    }
    if key.home {
        scroll_by(state, MAX_SAFE_INTEGER);
        return None;
    }
    if key.end {
        scroll_by(state, -MAX_SAFE_INTEGER);
        return None;
    }
    // Tab completes a half-typed command. Only there: anywhere else a tab is
    // a literal character the user meant to type.
    if key.tab && !key.shift {
        let completed = slash::complete_command(&state.input.text);
        if completed != state.input.text {
            state.input = prompt_box::prompt_state(&completed);
        }
        return None;
    }
    // Shift/Ctrl/Alt+Enter inserts a newline instead of sending.
    if key.return_ && (key.shift || key.ctrl || key.meta) {
        state.input = prompt_box::insert_at_cursor(&state.input, "\n");
        return None;
    }
    if key.return_ {
        let text = crate::js::trim(&state.input.text).to_string();
        if text.is_empty() {
            return None;
        }
        state.input = prompt_box::prompt_state("");
        return Some(send_box(state, &text));
    }
    // ↑↓ move the cursor between the box's VISUAL rows, keeping the goal
    // column across short rows (#667); only from the first/last row do they
    // fall through to scrolling the transcript one line. While the transcript
    // is scrolled away from the live end, ↑↓ keep scrolling it. ^p/^n are the
    // same keys, Emacs-style (#677).
    let ctrl_p = key.ctrl && input == "p";
    let ctrl_n = key.ctrl && input == "n";
    if key.up_arrow || key.down_arrow || ctrl_p || ctrl_n {
        let dir: i64 = if key.up_arrow || ctrl_p { -1 } else { 1 };
        if state.scroll > 0 {
            state.goal = None;
            scroll_by(state, -dir);
            return None;
        }
        let goal = state
            .goal
            .as_ref()
            .filter(|run| run.text == state.input.text && run.cursor == state.input.cursor)
            .map(|run| run.goal);
        let moved = if dir < 0 {
            prompt_box::cursor_up(&state.input, state.prompt_width, goal)
        } else {
            prompt_box::cursor_down(&state.input, state.prompt_width, goal)
        };
        match moved {
            None => {
                state.goal = None;
                scroll_by(state, -dir);
            }
            Some(mv) => {
                state.goal = Some(GoalColumn {
                    text: mv.state.text.clone(),
                    cursor: mv.state.cursor,
                    goal: mv.goal,
                });
                state.input = mv.state;
            }
        }
        return None;
    }
    // Word moves (#677): Alt-b/f where Option/Alt is sent as Esc, Alt-←/→
    // where it arrives as a modified arrow. Above plain ←→.
    let word = if !key.ctrl && key.meta {
        input.to_lowercase()
    } else {
        String::new()
    };
    if (key.meta && key.left_arrow) || word == "b" {
        state.input = prompt_box::cursor_word_left(&state.input);
        return None;
    }
    if (key.meta && key.right_arrow) || word == "f" {
        state.input = prompt_box::cursor_word_right(&state.input);
        return None;
    }
    // Deletes (#725): each mirrors a move. Alt-Backspace sits ABOVE the plain
    // Backspace branch: Ink reports ESC DEL as `delete` with `meta`.
    if word == "d" {
        state.input = prompt_box::delete_word_right(&state.input);
        return None;
    }
    if key.meta && (key.backspace || key.delete) {
        state.input = prompt_box::delete_word_left(&state.input);
        return None;
    }
    // ←→ and ^b/^f move the cursor one character inside the box.
    if key.left_arrow || (key.ctrl && input == "b") {
        state.input = prompt_box::cursor_left(&state.input);
        return None;
    }
    if key.right_arrow || (key.ctrl && input == "f") {
        state.input = prompt_box::cursor_right(&state.input);
        return None;
    }
    // ^a/^e: start/end of the current line.
    if key.ctrl && input == "a" {
        state.input = prompt_box::cursor_line_start(&state.input);
        return None;
    }
    if key.ctrl && input == "e" {
        state.input = prompt_box::cursor_line_end(&state.input);
        return None;
    }
    // ^w / ^u / ^d.
    if key.ctrl && input == "w" {
        state.input = prompt_box::delete_whitespace_word_left(&state.input);
        return None;
    }
    if key.ctrl && input == "u" {
        state.input = prompt_box::delete_to_line_start(&state.input);
        return None;
    }
    if key.ctrl && input == "d" {
        state.input = prompt_box::delete_at_cursor(&state.input);
        return None;
    }
    if key.backspace || key.delete {
        // Both names mean BACKSPACE here (Ink names 0x7f `delete`); forward
        // delete is ^d.
        state.input = prompt_box::backspace_at_cursor(&state.input);
        return None;
    }
    if !input.is_empty() && !key.ctrl && !key.meta {
        // A bare \n chunk (ctrl+J, some terminals' shift/alt+enter) is a
        // newline in the box, never a submit.
        if input == "\n" {
            state.input = prompt_box::insert_at_cursor(&state.input, "\n");
            return None;
        }
        if input.chars().any(|c| c == '\r' || c == '\n') {
            let normalised = normalise_newlines(input);
            // text + ONE trailing newline is a fast typist's batched Enter
            // (#509) — a SUBMIT, but only when the cursor is at the END: a
            // cursor mid-text makes it a paste.
            let at_end = state.input.cursor >= prompt_box::grapheme_count(&state.input.text);
            if let Some(body) = batched_enter(&normalised).filter(|_| at_end) {
                let text = crate::js::trim(&format!("{}{body}", state.input.text)).to_string();
                if text.is_empty() {
                    return None;
                }
                state.input = prompt_box::prompt_state("");
                return Some(send_box(state, &text));
            }
            // Anything with INTERIOR newlines is a paste: in chat a paste is
            // NEVER a submit — the whole block lands in the box.
            state.input = prompt_box::insert_at_cursor(&state.input, &normalised);
            return None;
        }
        // A dropped file arrives as the path the terminal typed for it, over
        // one read or several (#729); the run is judged once it goes quiet.
        type_text(state, input);
    }
    None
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
            if localtime::local_hour_minute(ms) == (h, m) {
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
            cursor: prompt_box::grapheme_count(input),
            ..bob()
        };
        prompt_row_texts(&view, width)
            .into_iter()
            .map(|r| r.trim_end().to_string())
            .collect()
    }

    /// A conversation taller than the 30-row transcript window: `n` short
    /// turns, so the marker row is reserved and the window can scroll.
    fn tall_view(n: usize) -> ChatView {
        let mut view = bob();
        view.messages = (0..n)
            .map(|i| {
                if i % 2 == 0 {
                    user(&format!("question {i}"), 9, 30)
                } else {
                    assistant(&format!("answer {i}"), 9, 30)
                }
            })
            .collect();
        view
    }

    #[test]
    fn scrolling_up_draws_an_earlier_window_and_reports_the_clamped_offset() {
        let view = tall_view(20);
        let (live, live_offset) =
            render_chat_with(&view, &ChatRuntime::default(), VERSION, 100, 40);
        assert_eq!(live_offset, 0, "the live end is offset 0");
        // Overflowing reserves the marker row: `▲ N above`, and at the live
        // end nothing below.
        let marker = live.line(2);
        assert!(marker.starts_with(" ▲ "), "marker row: {marker:?}");
        assert!(marker.contains(" above"), "marker row: {marker:?}");
        assert!(!marker.contains("below"), "marker row: {marker:?}");
        // Scrolled up six rows: the same lines, six rows earlier in the
        // transcript, and the marker now counts what is below.
        let scrolled = ChatRuntime {
            scroll: 6,
            ..ChatRuntime::default()
        };
        let (frame, offset) = render_chat_with(&view, &scrolled, VERSION, 100, 40);
        assert_eq!(offset, 6);
        assert_ne!(frame.screen(), live.screen());
        let marker = frame.line(2);
        assert!(
            marker.contains(" below · End to catch up"),
            "marker row: {marker:?}"
        );
        // Past the top the offset clamps to the same window, never blank.
        let past_top = ChatRuntime {
            scroll: 1_000_000,
            ..ChatRuntime::default()
        };
        let (top, top_offset) = render_chat_with(&view, &past_top, VERSION, 100, 40);
        assert!(top_offset > 6 && top_offset < 1_000_000);
        assert_eq!(
            render_chat_with(
                &view,
                &ChatRuntime {
                    scroll: 1_000_001,
                    ..ChatRuntime::default()
                },
                VERSION,
                100,
                40
            )
            .1,
            top_offset,
            "the clamp lands on the same offset"
        );
        assert!(
            top.screen().contains("question 0"),
            "the top of the transcript is on screen"
        );
    }

    #[test]
    fn a_busy_chat_dims_its_rules_and_draws_the_activity_line() {
        let view = bob();
        let idle = render_chat_with(&view, &ChatRuntime::default(), VERSION, 100, 40).0;
        let busy_runtime = ChatRuntime {
            busy: Some(ChatBusy {
                since_ms: 1_000,
                activity: "thinking",
            }),
            spinner: "⠋",
            now_ms: 4_200,
            ..ChatRuntime::default()
        };
        let (busy, _) = render_chat_with(&view, &busy_runtime, VERSION, 100, 40);

        // The activity row: spinner + step at the left, the seconds counter
        // after the note, `ctrl+c interrupts` pinned to the body's right edge
        // (`left 2 + inner 96 - 17`).
        let row = (0..40)
            .find(|y| busy.line(*y).contains("ctrl+c interrupts"))
            .expect("the activity row is on the frame");
        let line = busy.line(row);
        assert!(
            line.starts_with("  ⠋ thinking · 3s"),
            "activity row: {line:?}"
        );
        assert!(
            line.ends_with("ctrl+c interrupts"),
            "pinned to the body's right edge: {line:?}"
        );
        assert_eq!(
            line.chars().count(),
            98,
            "the row is the body's inner width"
        );
        assert!(
            busy.ansi_line(row).contains("\x1b[0;90mthinking"),
            "the note is dim"
        );
        // Idle: the same row is a single dim space, which trims to nothing.
        assert_eq!(idle.line(row), "");

        // The prompt rules dim while a turn runs (`borderColor={busy ?
        // theme.dim : theme.accent}`).
        let rule_row = (0..40)
            .find(|y| idle.line(*y).contains('─'))
            .expect("the prompt rule is on the frame");
        assert!(idle.ansi_line(rule_row).contains("\x1b[0;36m"));
        assert!(busy.ansi_line(rule_row).contains("\x1b[0;90m"));
        assert!(!busy.ansi_line(rule_row).contains("\x1b[0;36m"));
    }

    #[test]
    fn a_long_activity_note_is_cut_before_the_elapsed_counter() {
        let view = bob();
        let runtime = ChatRuntime {
            busy: Some(ChatBusy {
                since_ms: 0,
                activity: &"x".repeat(200),
            }),
            spinner: "⠋",
            now_ms: 0,
            ..ChatRuntime::default()
        };
        let (canvas, _) = render_chat_with(&view, &runtime, VERSION, 100, 40);
        let row = (0..40)
            .find(|y| canvas.line(*y).contains("ctrl+c interrupts"))
            .expect("the activity row is on the frame");
        let line = canvas.line(row);
        // The whole inner row is used: spinner + 72 cut columns of note +
        // ` · 0s` + the pinned right text, and the note never wraps.
        assert_eq!(line.chars().count(), 98, "activity row: {line:?}");
        assert!(line.contains(" · 0s"), "activity row: {line:?}");
        assert!(
            line.contains('…'),
            "cut note ends with an ellipsis: {line:?}"
        );
    }

    #[test]
    fn a_wide_activity_note_never_pushes_the_right_text_off_the_edge() {
        let view = bob();
        let runtime = ChatRuntime {
            busy: Some(ChatBusy {
                since_ms: 0,
                activity: "读取文件 notes",
            }),
            spinner: "⠋",
            now_ms: 3_000,
            ..ChatRuntime::default()
        };
        let (canvas, _) = render_chat_with(&view, &runtime, VERSION, 100, 40);
        let row = (0..40)
            .find(|y| canvas.line(*y).contains("ctrl+c interrupts"))
            .expect("the activity row is on the frame");
        let line = canvas.line(row);
        assert_eq!(markdown::text_width(&line), 98, "activity row: {line:?}");
        assert!(
            line.ends_with("ctrl+c interrupts"),
            "activity row: {line:?}"
        );
        assert!(line.contains("读取文件 notes"), "activity row: {line:?}");
    }

    #[test]
    fn chat_metrics_report_the_layout_the_render_draws() {
        // 100x40, no hints, no inspector: the TS `pageRef` for the same frame
        // (`viewportRows(40, CHAT_CHROME_ROWS + 0 + 0 + 0 + 1)` = 30).
        let view = bob();
        let metrics = chat_metrics(&view, 100, 40);
        assert_eq!(metrics.page, 30);
        assert_eq!(metrics.prompt_width, 96);
        // A half-typed command takes one hint row from the transcript.
        let hinted = ChatView {
            input: "/stat".to_string(),
            ..bob()
        };
        assert_eq!(chat_metrics(&hinted, 100, 40).page, 29);
        // A prompt longer than one row takes a row per extra wrap.
        let wrapped = ChatView {
            input: "x".repeat(200),
            ..bob()
        };
        assert_eq!(chat_metrics(&wrapped, 100, 40).page, 28);
    }

    #[test]
    fn a_loud_chat_banner_paints_the_status_red() {
        // `App.tsx` passes `statusColor=theme.bad` for the default phantom
        // with autostart off; the status text turns red on the bar fill.
        let mut view = bob();
        view.status_color = Some(Color::Red);
        let canvas = render_chat(&view, VERSION, 100, 40);
        let line = canvas.ansi_line(0);
        assert!(line.contains("\x1b[0;31;100m channel: stable · autostart: off\x1b[0;30;100m "));
        // Plain frames are unaffected by the colour override.
        assert_frame(&canvas, "chat-empty");
        let quiet = bob();
        assert!(!render_chat(&quiet, VERSION, 100, 40)
            .ansi_line(0)
            .contains("\x1b[0;31;100m"));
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
        view.cursor = 1;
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
    fn the_prompt_caret_sits_at_the_cursor_not_at_the_text_end() {
        // ← moved the caret into the middle of the box: the strip inverts the
        // cell under `cursor` (`promptRows(input.text, input.cursor, ...)`).
        let mut view = bob();
        view.input = "hello".to_string();
        view.cursor = 2;
        let rows = prompt_row_segs(&view, 96);
        assert_eq!(rows.len(), 1);
        let texts: Vec<(&str, bool)> = rows[0]
            .iter()
            .map(|seg| (seg.text.as_str(), seg.caret))
            .collect();
        assert_eq!(
            texts,
            vec![("› ", false), ("he", false), ("l", true), ("lo", false)]
        );
        // Past the last grapheme clamps to the end (an edit shortened the
        // text under a cursor the shell has not moved yet): the caret cell is
        // the solid cell after the text, never a row off the end.
        view.cursor = 99;
        let rows = prompt_row_segs(&view, 96);
        let texts: Vec<(&str, bool)> = rows[0]
            .iter()
            .map(|seg| (seg.text.as_str(), seg.caret))
            .collect();
        assert_eq!(texts, vec![("› ", false), ("hello", false), (" ", true)]);
    }

    #[test]
    fn narrow_terminal_shows_the_notice_instead_of_rows() {
        let view = bob();
        let canvas20 = render_chat(&view, VERSION, 20, 40);
        assert_eq!(canvas20.line(2), " Terminal too narrow");
        assert!(too_narrow_in(20, FrameVariant::Bare));
        assert!(!too_narrow_in(24, FrameVariant::Bare));
    }

    #[test]
    fn the_ansi_frame_styles_the_chat_screen() {
        let mut view = ChatView::new("alice", "channel: stable · autostart: login");
        view.messages = vec![
            user("what is on the plan today?", 9, 30),
            assistant("**Done** with *care*.", 9, 30),
        ];
        view.input = "/".to_string();
        view.cursor = 1;
        let canvas = render_chat(&view, VERSION, 100, 40);
        let all = canvas.ansi_screen();
        // The user header badge fills the accent (cyan bg 46) in bold black;
        // the assistant's fills ok (green bg 42).
        assert!(all.contains("\x1b[0;1;30;46m you "), "{all:?}");
        assert!(all.contains("\x1b[0;1;30;42m alice "), "{all:?}");
        // Markdown spans: bold and italic runs carry their SGR attributes.
        assert!(all.contains("\x1b[0;1mDone"), "{all:?}");
        assert!(all.contains("\x1b[0;3mcare"), "{all:?}");
        // Slash hints: the `/name` is accent, the description dim.
        assert!(all.contains("\x1b[0;36m/stop"), "{all:?}");
        assert!(all.contains("\x1b[0;90m  Abort"), "{all:?}");
        // Prompt strip: accent prefix and inverse caret.
        assert!(all.contains("\x1b[0;36m›"), "{all:?}");
        assert!(all.contains("\x1b[0;7m"), "{all:?}");
        // The prompt strip's two rules are accent, never plain.
        assert!(all.contains("\x1b[0;36m────"), "{all:?}");
        // The empty-state hint on a fresh session is dim.
        let empty = render_chat(&bob(), VERSION, 100, 40);
        assert!(empty
            .ansi_screen()
            .contains("\x1b[0;90mSay something to bob."));
    }

    #[test]
    fn the_ansi_frame_styles_the_key_inspector() {
        let mut view = bob();
        view.show_keys = true;
        // The real `RawKeyFeed` keeps each chunk JSON-escaped, so the
        // inspector's entries are text, not control bytes.
        view.raw_keys = vec!["\\x1b".to_string()];
        let canvas = render_chat(&view, VERSION, 100, 40);
        let all = canvas.ansi_screen();
        assert!(all.contains("\x1b[0;90mKEY INSPECTOR"), "{all:?}");
        assert!(all.contains("\x1b[0;36m  \\x1b"), "{all:?}");
    }

    #[test]
    fn an_escape_sequence_in_a_message_never_reaches_the_terminal() {
        // Ink strips control codes from every `<Text>`: `ESC [ 2 J` in a reply
        // can no longer clear the header, the messages or the input box.
        let mut view = bob();
        view.messages = vec![assistant("hi \x1b[2J there", 9, 30)];
        let canvas = render_chat(&view, VERSION, 100, 40);
        let all = canvas.ansi_screen();
        let screen = canvas.screen();
        assert!(screen.contains("[2J there"), "{screen:?}");
        assert!(!screen.contains('\x1b'), "{screen:?}");
        assert!(!all.contains("\x1b[2J"), "{all:?}");
    }

    #[test]
    fn wide_and_combining_text_keeps_later_spans_in_place() {
        // Canvas holds one char per cell: a wide or combining run advances the
        // cursor by its chars, so the text after it starts where Ink puts it.
        let mut view = ChatView::new("alice", "channel: stable · autostart: login");
        view.messages = vec![
            assistant("日本語 **bold**", 9, 30),
            assistant("cafe\u{0301} **bold**", 9, 31),
            assistant("✅ **Done** 🎉 *ok* fine", 9, 32),
        ];
        view.input = "日本語".to_string();
        view.cursor = prompt_box::grapheme_count("日本語");
        let canvas = render_chat(&view, VERSION, 100, 40);
        let screen = canvas.screen();
        assert!(screen.contains("日本語 bold"), "{screen:?}");
        assert!(screen.contains("cafe\u{0301} bold"), "{screen:?}");
        assert!(screen.contains("✅ Done 🎉 ok fine"), "{screen:?}");
        // The caret cell sits right after the typed wide run, not 3 cells on.
        assert!(
            canvas.ansi_screen().contains("日本語\x1b[0;7m "),
            "{:?}",
            canvas.ansi_screen()
        );
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;
    use tempfile::tempdir;

    const INBOX: &str = "/tmp/pb-chat-key-tests-inbox";

    fn press(state: &mut ChatKeyState, input: &str, key: InkKey) -> Option<ChatKeyAction> {
        apply_key(state, input, &key, INBOX)
    }

    fn typed(state: &mut ChatKeyState, input: &str) {
        let key = InkKey::default();
        assert_eq!(apply_key(state, input, &key, INBOX), None);
    }

    fn at(text: &str, cursor: usize) -> ChatKeyState {
        ChatKeyState {
            input: PromptState {
                text: text.to_string(),
                cursor,
            },
            ..ChatKeyState::default()
        }
    }

    // ----------------------------------------------------------- ctrl keys

    #[test]
    fn ctrl_c_aborts_the_turn_and_never_quits() {
        let mut state = ChatKeyState::default();
        assert_eq!(
            press(
                &mut state,
                "c",
                InkKey {
                    ctrl: true,
                    ..Default::default()
                }
            ),
            Some(ChatKeyAction::Abort)
        );
        assert_eq!(
            press(
                &mut state,
                "q",
                InkKey {
                    ctrl: true,
                    ..Default::default()
                }
            ),
            Some(ChatKeyAction::Quit)
        );
        assert_eq!(
            press(
                &mut state,
                "s",
                InkKey {
                    ctrl: true,
                    ..Default::default()
                }
            ),
            Some(ChatKeyAction::Settings)
        );
        assert!(!state.show_keys);
        assert_eq!(
            press(
                &mut state,
                "k",
                InkKey {
                    ctrl: true,
                    ..Default::default()
                }
            ),
            None
        );
        assert!(state.show_keys);
        assert_eq!(
            press(
                &mut state,
                "k",
                InkKey {
                    ctrl: true,
                    ..Default::default()
                }
            ),
            None
        );
        assert!(!state.show_keys);
    }

    #[test]
    fn paging_and_scroll_keys_clamp_at_the_live_bottom() {
        let mut state = ChatKeyState::default();
        // `Math.max(1, pageRef.current - 1)` with page = 10.
        press(
            &mut state,
            "",
            InkKey {
                page_up: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 9);
        press(
            &mut state,
            "",
            InkKey {
                page_up: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 18);
        press(
            &mut state,
            "",
            InkKey {
                page_down: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 9);
        press(
            &mut state,
            "",
            InkKey {
                shift: true,
                down_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 8);
        press(
            &mut state,
            "",
            InkKey {
                shift: true,
                up_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 9);
        press(
            &mut state,
            "",
            InkKey {
                page_down: true,
                ..Default::default()
            },
        );
        press(
            &mut state,
            "",
            InkKey {
                page_down: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 0);
        press(
            &mut state,
            "",
            InkKey {
                home: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, MAX_SAFE_INTEGER);
        press(
            &mut state,
            "",
            InkKey {
                end: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 0);
        // A one-row page still scrolls by one, never zero.
        state.page = 1;
        press(
            &mut state,
            "",
            InkKey {
                page_up: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 1);
    }

    #[test]
    fn scrolling_stays_live_after_a_resize_through_state_page() {
        let mut state = ChatKeyState {
            page: 41,
            ..ChatKeyState::default()
        };
        press(
            &mut state,
            "",
            InkKey {
                page_up: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 40);
    }

    // ------------------------------------------------------------- tab

    #[test]
    fn tab_completes_a_half_typed_command_only() {
        let mut state = ChatKeyState {
            input: prompt_box::prompt_state("/stat"),
            ..ChatKeyState::default()
        };
        my_tab(&mut state);
        assert_eq!(state.input.text, "/status ");
        assert_eq!(state.input.cursor, 8);
        // Nothing to add: unchanged.
        let mut state = ChatKeyState {
            input: prompt_box::prompt_state("/h"),
            ..ChatKeyState::default()
        };
        my_tab(&mut state);
        assert_eq!(state.input.text, "/h");
        // Shift+Tab is a literal tab (left for the App to handle); not in the
        // handler's branch, so the box is untouched.
        let mut state = ChatKeyState {
            input: prompt_box::prompt_state("/stat"),
            ..ChatKeyState::default()
        };
        let key = InkKey {
            tab: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(press(&mut state, "", key), None);
        assert_eq!(state.input.text, "/stat");
    }

    fn my_tab(state: &mut ChatKeyState) {
        let key = InkKey {
            tab: true,
            ..Default::default()
        };
        assert_eq!(press(state, "", key), None);
    }

    // ------------------------------------------------------- enter / return

    #[test]
    fn plain_return_sends_the_trimmed_box_and_clears_it() {
        let mut state = ChatKeyState {
            input: prompt_box::prompt_state("  hi there  "),
            ..ChatKeyState::default()
        };
        let key = InkKey {
            return_: true,
            ..Default::default()
        };
        assert_eq!(
            press(&mut state, "", key),
            Some(ChatKeyAction::Send {
                text: "hi there".to_string(),
                attached: "hi there".to_string()
            })
        );
        assert_eq!(state.input, prompt_box::prompt_state(""));
    }

    #[test]
    fn plain_return_on_an_empty_box_does_nothing() {
        let mut state = ChatKeyState {
            input: prompt_box::prompt_state("   "),
            ..ChatKeyState::default()
        };
        let key = InkKey {
            return_: true,
            ..Default::default()
        };
        assert_eq!(press(&mut state, "", key), None);
        // The box keeps what the user typed: the TS returns before clearing.
        assert_eq!(state.input.text, "   ");
    }

    #[test]
    fn modified_return_inserts_a_newline_instead_of_sending() {
        for key in [
            InkKey {
                return_: true,
                shift: true,
                ..Default::default()
            },
            InkKey {
                return_: true,
                ctrl: true,
                ..Default::default()
            },
            InkKey {
                return_: true,
                meta: true,
                ..Default::default()
            },
        ] {
            let mut state = ChatKeyState {
                input: prompt_box::prompt_state("a"),
                ..ChatKeyState::default()
            };
            assert_eq!(press(&mut state, "", key), None);
            assert_eq!(state.input.text, "a\n");
            assert_eq!(state.input.cursor, 2);
        }
    }

    // ---------------------------------------------------------- arrow keys

    #[test]
    fn arrow_keys_walk_the_box_rows_and_fall_through_to_scrolling() {
        // One row: ↑ falls through and scrolls the transcript by one.
        let mut state = ChatKeyState {
            input: prompt_box::prompt_state("ab"),
            ..ChatKeyState::default()
        };
        press(
            &mut state,
            "",
            InkKey {
                up_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 1);
        // While scrolled away, ↑ keeps scrolling instead of jumping in.
        press(
            &mut state,
            "",
            InkKey {
                up_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 2);
        press(
            &mut state,
            "",
            InkKey {
                down_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 1);
        press(
            &mut state,
            "",
            InkKey {
                down_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 0);
        press(
            &mut state,
            "",
            InkKey {
                down_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 0);

        // Two logical rows: ↑ moves the cursor to the row above and carries
        // the goal column back down.
        let mut state = at("a\nb", 3);
        press(
            &mut state,
            "",
            InkKey {
                up_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.scroll, 0);
        // ↑ keeps the column it started from (1), the end of the short row.
        assert_eq!(state.input.cursor, 1);
        assert!(state.goal.is_some());
        press(
            &mut state,
            "",
            InkKey {
                down_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 3);
    }

    #[test]
    fn ctrl_p_and_ctrl_n_are_the_same_keys() {
        let mut state = at("a\nb", 3);
        press(
            &mut state,
            "p",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 1);
        press(
            &mut state,
            "n",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 3);
    }

    // -------------------------------------------------------- word and edit

    #[test]
    fn word_moves_and_deletes_follow_the_alt_bindings() {
        let meta = InkKey {
            meta: true,
            ..Default::default()
        };
        let mut state = ChatKeyState {
            input: prompt_box::prompt_state("hello world"),
            ..ChatKeyState::default()
        };
        press(&mut state, "b", meta);
        assert_eq!(state.input.cursor, 6);
        press(&mut state, "b", meta);
        assert_eq!(state.input.cursor, 0);
        press(&mut state, "f", meta);
        assert_eq!(state.input.cursor, 5);
        // Alt-← / Alt-→ are the same moves as modified arrows.
        press(
            &mut state,
            "",
            InkKey {
                meta: true,
                left_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 0);
        press(
            &mut state,
            "",
            InkKey {
                meta: true,
                right_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 5);
        // Alt-Backspace deletes the word left; Alt-d deletes right.
        let mut state = ChatKeyState {
            input: prompt_box::prompt_state("foo bar"),
            ..ChatKeyState::default()
        };
        press(
            &mut state,
            "",
            InkKey {
                meta: true,
                backspace: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.text, "foo ");
        // Alt-d deletes from the cursor forward; at the end of the line there
        // is nothing to delete (as in TS).
        let mut state = at("foo bar", 0);
        press(&mut state, "d", meta);
        assert_eq!(state.input.text, " bar");
        let mut state = ChatKeyState {
            input: prompt_box::prompt_state("foo bar"),
            ..ChatKeyState::default()
        };
        press(&mut state, "d", meta);
        assert_eq!(state.input.text, "foo bar");
        // Meta+Delete is Alt-Backspace, NOT a plain backspace.
        let mut state = ChatKeyState {
            input: prompt_box::prompt_state("foo bar"),
            ..ChatKeyState::default()
        };
        press(
            &mut state,
            "",
            InkKey {
                meta: true,
                delete: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.text, "foo ");
    }

    #[test]
    fn arrows_and_ctrl_bf_move_one_character() {
        let mut state = ChatKeyState {
            input: prompt_box::prompt_state("abc"),
            ..ChatKeyState::default()
        };
        press(
            &mut state,
            "",
            InkKey {
                left_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 2);
        press(
            &mut state,
            "b",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 1);
        press(
            &mut state,
            "f",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 2);
        press(
            &mut state,
            "",
            InkKey {
                right_arrow: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 3);
        // ctrl+b with meta is not a word move; it stays the plain cursor move.
        press(
            &mut state,
            "b",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 2);
    }

    #[test]
    fn ctrl_a_and_e_go_to_the_line_edges_then_the_whole_input() {
        let mut state = at("one\ntwo", 7);
        press(
            &mut state,
            "a",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 4);
        press(
            &mut state,
            "a",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 0);
        press(
            &mut state,
            "e",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 3);
        press(
            &mut state,
            "e",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.cursor, 7);
    }

    #[test]
    fn ctrl_w_u_d_and_backspace_delete_as_the_box_promise() {
        // ^w: back to the previous whitespace — a path goes in one press.
        let mut state = ChatKeyState {
            input: prompt_box::prompt_state("look /a/b/c"),
            ..ChatKeyState::default()
        };
        press(
            &mut state,
            "w",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.text, "look ");
        // ^u: back to the line start.
        let mut state = at("one\ntwo", 7);
        press(
            &mut state,
            "u",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.text, "one\n");
        // ^d: the character under the cursor.
        let mut state = at("abc", 1);
        press(
            &mut state,
            "d",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(
            state.input,
            PromptState {
                text: "ac".into(),
                cursor: 1
            }
        );
        // Plain Backspace AND Ink's `delete` (0x7f) both delete back.
        for key in [
            InkKey {
                backspace: true,
                ..Default::default()
            },
            InkKey {
                delete: true,
                ..Default::default()
            },
        ] {
            let mut state = ChatKeyState {
                input: prompt_box::prompt_state("ab"),
                ..ChatKeyState::default()
            };
            press(&mut state, "", key);
            assert_eq!(state.input.text, "a");
        }
    }

    // -------------------------------------------------------- plain typing

    #[test]
    fn plain_text_goes_into_the_box_as_typed() {
        let mut state = ChatKeyState::default();
        typed(&mut state, "h");
        typed(&mut state, "i");
        assert_eq!(state.input.text, "hi");
        assert_eq!(state.input.cursor, 2);
        // Ctrl or meta turns even a letter into something else: not typed.
        press(
            &mut state,
            "x",
            InkKey {
                ctrl: true,
                ..Default::default()
            },
        );
        press(
            &mut state,
            "x",
            InkKey {
                meta: true,
                ..Default::default()
            },
        );
        assert_eq!(state.input.text, "hi");
    }

    #[test]
    fn a_bare_newline_chunk_is_a_newline_never_a_submit() {
        let mut state = ChatKeyState::default();
        typed(&mut state, "\n");
        assert_eq!(state.input.text, "\n");
        assert_eq!(state.input.cursor, 1);
    }

    #[test]
    fn text_plus_one_trailing_newline_is_a_batched_enter_submit() {
        let mut state = at("hel", 3);
        let send = press(&mut state, "lo\n", InkKey::default());
        assert_eq!(
            send,
            Some(ChatKeyAction::Send {
                text: "hello".to_string(),
                attached: "hello".to_string()
            })
        );
        assert_eq!(state.input, prompt_box::prompt_state(""));
        // CRLF normalises to LF before the batch check.
        let mut state = ChatKeyState::default();
        assert_eq!(
            press(&mut state, "hi\r\n", InkKey::default()),
            Some(ChatKeyAction::Send {
                text: "hi".to_string(),
                attached: "hi".to_string()
            })
        );
        // A cursor mid-text makes it a paste, never a submit.
        let mut state = at("hel", 1);
        assert_eq!(press(&mut state, "lo\n", InkKey::default()), None);
        assert_eq!(state.input.text, "hlo\nel");
    }

    #[test]
    fn interior_newlines_are_a_paste_and_never_a_submit() {
        let mut state = ChatKeyState::default();
        assert_eq!(press(&mut state, "a\nb", InkKey::default()), None);
        assert_eq!(state.input.text, "a\nb");
        assert_eq!(state.input.cursor, 3);
        // \r\n inside a block normalises to \n too.
        let mut state = ChatKeyState::default();
        assert_eq!(press(&mut state, "a\r\nb\r\nc", InkKey::default()), None);
        assert_eq!(state.input.text, "a\nb\nc");
        // Two trailing newlines fail `^(.+)\n$`: the whole block lands.
        let mut state = ChatKeyState::default();
        assert_eq!(press(&mut state, "a\n\n", InkKey::default()), None);
        assert_eq!(state.input.text, "a\n\n");
        // Whitespace-only batch: the trim leaves nothing, no send, no clear.
        let mut state = ChatKeyState::default();
        assert_eq!(press(&mut state, "   \n", InkKey::default()), None);
        assert_eq!(state.input.text, "");
    }

    #[test]
    fn is_plain_text_matches_the_ts_predicate() {
        assert!(is_plain_text("a", &InkKey::default()));
        assert!(is_plain_text(" ", &InkKey::default()));
        assert!(!is_plain_text("", &InkKey::default()));
        assert!(!is_plain_text("a\n", &InkKey::default()));
        assert!(!is_plain_text("a\r", &InkKey::default()));
        for key in [
            InkKey {
                ctrl: true,
                ..Default::default()
            },
            InkKey {
                meta: true,
                ..Default::default()
            },
            InkKey {
                super_: true,
                ..Default::default()
            },
            InkKey {
                hyper: true,
                ..Default::default()
            },
            InkKey {
                return_: true,
                ..Default::default()
            },
            InkKey {
                escape: true,
                ..Default::default()
            },
            InkKey {
                tab: true,
                ..Default::default()
            },
            InkKey {
                backspace: true,
                ..Default::default()
            },
            InkKey {
                delete: true,
                ..Default::default()
            },
            InkKey {
                up_arrow: true,
                ..Default::default()
            },
            InkKey {
                down_arrow: true,
                ..Default::default()
            },
            InkKey {
                left_arrow: true,
                ..Default::default()
            },
            InkKey {
                right_arrow: true,
                ..Default::default()
            },
            InkKey {
                page_up: true,
                ..Default::default()
            },
            InkKey {
                page_down: true,
                ..Default::default()
            },
            InkKey {
                home: true,
                ..Default::default()
            },
            InkKey {
                end: true,
                ..Default::default()
            },
        ] {
            assert!(!is_plain_text("a", &key), "{key:?}");
        }
        // Shift is NOT part of the predicate: shift+letter is still text.
        assert!(is_plain_text(
            "A",
            &InkKey {
                shift: true,
                ..Default::default()
            }
        ));
    }

    #[test]
    fn newline_normalisation_and_the_batch_regex() {
        assert_eq!(normalise_newlines("a\r\nb\rc\nd"), "a\nb\nc\nd");
        assert_eq!(batched_enter("hello\n"), Some("hello"));
        assert_eq!(batched_enter("\n"), None);
        assert_eq!(batched_enter("a\nb\n"), None);
        assert_eq!(batched_enter("hello"), None);
        // `.` excludes U+2028/U+2029 as well.
        assert_eq!(batched_enter("a\u{2028}b\n"), None);
    }

    // --------------------------------------------------------- dropped images

    #[test]
    fn a_dropped_image_path_settles_into_a_token_on_the_next_key() {
        let dir = tempdir().unwrap();
        let shot = dir.path().join("shot.png");
        std::fs::write(&shot, "pixels").unwrap();
        let path = shot.to_string_lossy().into_owned();
        let inbox = dir.path().join("inbox");
        let inbox = inbox.to_string_lossy().into_owned();

        let mut state = ChatKeyState::default();
        // The path arrives over several reads, like a real drop.
        for chunk in path.as_bytes().chunks(3) {
            let chunk = std::str::from_utf8(chunk).unwrap();
            assert_eq!(
                apply_key(&mut state, chunk, &InkKey::default(), &inbox),
                None
            );
        }
        assert_eq!(state.input.text, path);
        assert!(state.drop_run.is_some());
        assert!(state.images.is_empty());

        // Enter settles FIRST, then sends the token with its attachment.
        let send = apply_key(
            &mut state,
            "",
            &InkKey {
                return_: true,
                ..Default::default()
            },
            &inbox,
        );
        match send {
            Some(ChatKeyAction::Send { text, attached }) => {
                assert_eq!(text, "[Image #1]");
                assert!(attached.starts_with("[Image #1]\n\n[attached: "));
                let dest = attached
                    .trim_start_matches("[Image #1]\n\n[attached: ")
                    .trim_end_matches(']');
                assert!(std::path::Path::new(dest).is_file());
            }
            other => panic!("want Send, got {other:?}"),
        }
        assert_eq!(state.input, prompt_box::prompt_state(""));
        // The images went with the send: the next drop is #1 again.
        assert!(state.images.is_empty());
        assert!(state.drop_run.is_none());
    }

    #[test]
    fn backspace_after_a_drop_settles_first_and_deletes_from_the_token() {
        let dir = tempdir().unwrap();
        let shot = dir.path().join("shot.png");
        std::fs::write(&shot, "pixels").unwrap();
        let path = shot.to_string_lossy().into_owned();
        let inbox = dir.path().join("inbox");
        let inbox = inbox.to_string_lossy().into_owned();

        let mut state = ChatKeyState::default();
        assert_eq!(
            apply_key(&mut state, &path, &InkKey::default(), &inbox),
            None
        );
        // Backspace is not plain text: the run settles, then the key acts on
        // the token it became.
        assert_eq!(
            apply_key(
                &mut state,
                "",
                &InkKey {
                    backspace: true,
                    ..Default::default()
                },
                &inbox,
            ),
            None
        );
        assert_eq!(state.input.text, "[Image #1]");
        assert_eq!(state.images.len(), 1);
        assert!(state.drop_run.is_none());
    }

    #[test]
    fn plain_text_that_is_not_an_image_stays_text() {
        let dir = tempdir().unwrap();
        let inbox = dir.path().join("inbox");
        let inbox = inbox.to_string_lossy().into_owned();
        let mut state = ChatKeyState::default();
        assert_eq!(
            apply_key(&mut state, "hello", &InkKey::default(), &inbox),
            None
        );
        assert!(state.drop_run.is_some());
        let send = apply_key(
            &mut state,
            "",
            &InkKey {
                return_: true,
                ..Default::default()
            },
            &inbox,
        );
        assert_eq!(
            send,
            Some(ChatKeyAction::Send {
                text: "hello".to_string(),
                attached: "hello".to_string()
            })
        );
        assert!(state.images.is_empty());
    }

    #[test]
    fn a_stale_run_is_dropped_and_never_rewrites_the_box() {
        let mut state = ChatKeyState::default();
        let before = prompt_box::prompt_state("");
        let after = prompt_box::prompt_state("x");
        state.input = prompt_box::prompt_state("moved on");
        state.drop_run = Some(DropRun {
            before,
            after,
            text: "/tmp/whatever.png".to_string(),
        });
        assert!(!settle_drop_run(&mut state, INBOX));
        assert_eq!(state.input.text, "moved on");
        assert!(state.drop_run.is_none());
        // No run at all is a no-op.
        assert!(!settle_drop_run(&mut state, INBOX));
    }

    #[test]
    fn dropped_image_tokens_attach_in_number_order_and_are_dropped_when_deleted() {
        let mut state = ChatKeyState::default();
        let images: BTreeMap<usize, String> = [
            (1, "/inbox/a.png".to_string()),
            (2, "/inbox/b.png".to_string()),
        ]
        .into_iter()
        .collect();
        state.images = images;
        state.input = prompt_box::prompt_state("see [Image #2]");
        let send = press(
            &mut state,
            "",
            InkKey {
                return_: true,
                ..Default::default()
            },
        );
        assert_eq!(
            send,
            Some(ChatKeyAction::Send {
                text: "see [Image #2]".to_string(),
                attached: "see [Image #2]\n\n[attached: /inbox/b.png]".to_string(),
            })
        );
        assert!(state.images.is_empty());
    }
}
