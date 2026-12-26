//! Screen — the single-value input (`src/tui/screens/Ask.tsx`), R8.
//!
//! One typed answer with the app's own chrome: a title, an optional guidance
//! block (prose plus the rounded example card), a hint that doubles as the
//! validation line, and the input row with the accent `› ` lead-in and the
//! `▌` cursor. `esc` is a first-class CANCEL — it answers `undefined`, never
//! the empty string — and `↵` submits the trimmed value, refusing an empty
//! box unless the caller allowed it (`allow_empty`).
//!
//! A pasted chunk can carry newlines; [`apply_text_chunk`] mirrors
//! `src/tui/textInput.ts`: the text before the first newline completes the
//! value and submits, whatever follows stays in the box.
//!
//! The golden frames `app/tui-frames/wizard-name.txt` and
//! `app/tui-frames/wizard-identity.txt` (100x40) are the contract.

use super::canvas::{Canvas, Style};
use super::frame::{draw_frame, FooterKey, FrameSpec};
use super::layout::wrap_text;
use super::markdown;
use super::text_input::apply_text_chunk;
#[cfg(test)]
use super::text_input::TextChunkResult;
use super::theme::*;

/// The inline style of one [`Span`] in guidance prose. `personaQuestions.tsx`
/// writes prose in the foreground colour and marks the persona's name (and
/// the identity sentence) `bold color={theme.accent}`, the examples the user
/// will write `italic`, and the example-row pointer `theme.accent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineStyle {
    /// Foreground, the default body colour.
    Plain,
    /// `theme.accent`.
    Accent,
    /// `theme.accent` and bold — the composed persona name.
    AccentBold,
    /// `theme.dim`.
    Dim,
    /// `italic` in the foreground colour.
    Italic,
}

/// One run of styled text inside a guidance paragraph or example row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub kind: InlineStyle,
}

impl Span {
    fn new(kind: InlineStyle, text: impl Into<String>) -> Self {
        Span {
            text: text.into(),
            kind,
        }
    }

    /// `<Text>{text}</Text>`.
    pub fn plain(text: impl Into<String>) -> Self {
        Span::new(InlineStyle::Plain, text)
    }

    /// `<Text color={theme.accent}>{text}</Text>`.
    pub fn accent(text: impl Into<String>) -> Self {
        Span::new(InlineStyle::Accent, text)
    }

    /// `<Text bold color={theme.accent}>{text}</Text>`.
    pub fn accent_bold(text: impl Into<String>) -> Self {
        Span::new(InlineStyle::AccentBold, text)
    }

    /// `<Text color={theme.dim}>{text}</Text>`.
    pub fn dim(text: impl Into<String>) -> Self {
        Span::new(InlineStyle::Dim, text)
    }

    /// `<Text italic>{text}</Text>`.
    pub fn italic(text: impl Into<String>) -> Self {
        Span::new(InlineStyle::Italic, text)
    }

    /// The canvas style for this span's kind.
    pub fn style(&self) -> Style {
        match self.kind {
            InlineStyle::Plain => Style::new(),
            InlineStyle::Accent => accent_style(),
            InlineStyle::AccentBold => accent_style().bold(),
            InlineStyle::Dim => dim_style(),
            InlineStyle::Italic => Style::new().italic(),
        }
    }
}

/// Flatten a span list to its plain text (`Span::text` concatenated).
fn span_text(spans: &[Span]) -> String {
    spans.iter().map(|s| s.text.as_str()).collect()
}

/// Columns a span line occupies.
fn span_width(spans: &[Span]) -> usize {
    markdown::text_width(&span_text(spans))
}

/// One guidance block under the title (`src/tui/components/personaQuestions.tsx`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskBlock {
    /// Body prose as styled spans, wrapped at the body width.
    Para(Vec<Span>),
    /// A dim footnote paragraph.
    Dim(String),
    /// The rounded example card (`ExampleBox`): an accent label and content
    /// rows inside a rounded border, padded two columns each side.
    Example { label: String, rows: Vec<Vec<Span>> },
}

impl AskBlock {
    /// A plain-foreground paragraph from one string.
    pub fn para(text: impl Into<String>) -> AskBlock {
        AskBlock::Para(vec![Span::plain(text)])
    }

    /// The block's plain text (example cards included), for the flows that
    /// carry a description as a string.
    pub fn plain_text(&self) -> String {
        match self {
            AskBlock::Para(spans) => span_text(spans),
            AskBlock::Dim(text) => text.clone(),
            AskBlock::Example { label, rows } => {
                let mut out = vec![label.clone()];
                for row in rows {
                    out.push(span_text(row));
                }
                out.join("\n")
            }
        }
    }
}

/// Break a span list into the rows Ink renders at `width` columns, using the
/// same greedy wrap as [`super::layout::wrap_text`]: a space at the column
/// limit starts the continuation line, a space before it is consumed, and a
/// word with no break point is hard-split. Adjacent graphemes of one style
/// stay one run.
fn wrap_spans(spans: &[Span], width: usize) -> Vec<Vec<Span>> {
    let width = width.max(1);
    // A newline always starts a new row, as in Ink.
    if spans.iter().any(|s| s.text.contains('\n')) {
        let mut lines: Vec<Vec<Span>> = Vec::new();
        let mut current: Vec<Span> = Vec::new();
        for span in spans {
            for (i, part) in span.text.split('\n').enumerate() {
                if i > 0 {
                    lines.extend(wrap_spans(&current, width));
                    current.clear();
                }
                if !part.is_empty() {
                    current.push(Span {
                        text: part.to_string(),
                        kind: span.kind,
                    });
                }
            }
        }
        lines.extend(wrap_spans(&current, width));
        return lines;
    }
    // Flatten to graphemes, each carrying its span's style.
    let mut cells: Vec<(String, InlineStyle)> = Vec::new();
    for span in spans {
        for g in markdown::graphemes(&span.text) {
            cells.push((g.to_string(), span.kind));
        }
    }
    if cells.is_empty() {
        return vec![Vec::new()];
    }
    let runs = |slice: &[(String, InlineStyle)]| -> Vec<Span> {
        let mut runs: Vec<Span> = Vec::new();
        for (g, kind) in slice {
            match runs.last_mut() {
                Some(last) if last.kind == *kind => last.text.push_str(g),
                _ => runs.push(Span {
                    text: g.clone(),
                    kind: *kind,
                }),
            }
        }
        runs
    };
    let mut lines: Vec<Vec<Span>> = Vec::new();
    let mut from = 0usize;
    loop {
        let rest = &cells[from..];
        let total: usize = rest.iter().map(|(g, _)| markdown::text_width(g)).sum();
        if total <= width {
            lines.push(runs(rest));
            break;
        }
        let mut starts = Vec::with_capacity(rest.len());
        let mut used = 0usize;
        for (g, _) in rest {
            starts.push(used);
            used += markdown::text_width(g);
        }
        let mut space: Option<usize> = None;
        for (i, (g, _)) in rest.iter().enumerate() {
            if starts[i] > width {
                break;
            }
            if g == " " {
                space = Some(i);
            }
        }
        match space {
            // The space lands at the column limit: the line is full and the
            // space is carried to the front of the continuation line.
            Some(p) if starts[p] == width => {
                lines.push(runs(&rest[..p]));
                from += p;
            }
            Some(p) => {
                lines.push(runs(&rest[..p]));
                from += p + 1;
            }
            // No space fits: hard break at the width, between graphemes.
            None => {
                let mut cut = 0usize;
                let mut cols = 0usize;
                for (i, (g, _)) in rest.iter().enumerate() {
                    let w = markdown::text_width(g);
                    if cols + w > width && i > 0 {
                        break;
                    }
                    cols += w;
                    cut = i + 1;
                }
                lines.push(runs(&rest[..cut]));
                from += cut;
            }
        }
    }
    lines
}

/// The description slot: a plain string (the legacy dim text, box margin
/// below) or composed guidance blocks (the blocks carry their own margins).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskDescription {
    Plain(String),
    Blocks(Vec<AskBlock>),
}

impl AskDescription {
    /// The description's words without styling: a plain string as-is, blocks
    /// joined by newlines.
    pub fn plain_text(&self) -> String {
        match self {
            AskDescription::Plain(text) => text.clone(),
            AskDescription::Blocks(blocks) => blocks
                .iter()
                .map(AskBlock::plain_text)
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// One question: title, guidance, hint, masking and starting value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AskRequest {
    pub title: String,
    pub description: Option<AskDescription>,
    pub hint: Option<String>,
    /// Credentials: the value is never rendered back, only its length as dots.
    pub masked: bool,
    pub initial: Option<String>,
    /// When true an empty box IS an answer (resolves `""`).
    pub allow_empty: bool,
}

/// The screen state: the value in the box.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AskState {
    pub value: String,
}

impl AskState {
    pub fn for_request(request: &AskRequest) -> Self {
        AskState {
            value: request.initial.clone().unwrap_or_default(),
        }
    }
}

/// `useStableInput` key class for this screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskKey {
    Escape,
    Return,
    Backspace,
    Delete,
    CtrlQ,
    /// A printable chunk carrying no ctrl/meta modifier.
    Char(String),
    Other,
}

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskAction {
    /// `esc`: the caller's `onAnswer(undefined)` — a cancel, not an empty answer.
    Cancel,
    /// ctrl+q on a noBack flow with an onQuit handler: app exit.
    Quit,
    /// The box changed (the caller re-renders).
    Edited(String),
    /// A submit with the trimmed value.
    Answer(String),
}

/// `submit()` of the screen: a trimmed value, refused when empty unless the
/// caller allowed an empty answer.
fn submit(request: &AskRequest, text: &str) -> Option<AskAction> {
    let trimmed = crate::js::trim(text);
    if trimmed.is_empty() && !request.allow_empty {
        return None;
    }
    Some(AskAction::Answer(trimmed.to_string()))
}

/// Apply one keypress exactly as `Ask.tsx`'s `useStableInput` does.
pub fn apply_key(
    state: &mut AskState,
    request: &AskRequest,
    no_back: bool,
    on_quit: bool,
    key: AskKey,
) -> Option<AskAction> {
    match key {
        AskKey::CtrlQ => {
            if no_back && on_quit {
                return Some(AskAction::Quit);
            }
            None
        }
        AskKey::Escape => Some(AskAction::Cancel),
        AskKey::Return => submit(request, &state.value),
        AskKey::Backspace | AskKey::Delete => {
            state.value.pop();
            Some(AskAction::Edited(state.value.clone()))
        }
        AskKey::Char(chunk) => {
            let applied = apply_text_chunk(&state.value, &chunk);
            state.value = applied.submit.clone().unwrap_or(applied.text);
            match applied.submit {
                Some(value) => submit(request, &value),
                None => Some(AskAction::Edited(state.value.clone())),
            }
        }
        AskKey::Other => None,
    }
}

/// `nameDescription()`: the persona-name guidance — where the name is used
/// and the Examples card.
pub fn name_description() -> AskDescription {
    AskDescription::Blocks(vec![
        AskBlock::para(
            "This is the name your phantom will be called — in chat conversations, in the phantoms list, and on disk. Choose something memorable and easy to type.",
        ),
        AskBlock::Example {
            label: "✦ Examples".to_string(),
            // `<Text bold color={theme.accent}>lena</Text>` with dim ` · `
            // separators between the names.
            rows: vec![vec![
                Span::accent_bold("lena"),
                Span::dim(" · "),
                Span::accent_bold("study-buddy"),
                Span::dim(" · "),
                Span::accent_bold("ops-bot"),
            ]],
        },
    ])
}

/// `identityDescription(name)`: the one-line identity guidance — the sentence
/// shape, the Examples card and the "change it later" footnote.
pub fn identity_description(name: &str) -> AskDescription {
    let who = if name.is_empty() { "…" } else { name };
    AskDescription::Blocks(vec![
        // The quoted identity sentence is `bold color={theme.accent}`; the
        // rest of the paragraph is foreground.
        AskBlock::Para(vec![
            Span::plain(
                "The defining core sentence that shapes who this phantom is. It opens every conversation as ",
            ),
            Span::accent_bold(format!("\"You are {who}, ___\"")),
            Span::plain(" and guides how it thinks, writes, and solves problems."),
        ]),
        AskBlock::Example {
            label: "✦ Examples".to_string(),
            // An accent `▸ ` pointer and the italic example the user will write.
            rows: vec![
                vec![
                    Span::accent("▸ "),
                    Span::italic("a senior software engineer who cares about correctness and testing"),
                ],
                vec![
                    Span::accent("▸ "),
                    Span::italic("a patient tutor who explains complex technical concepts simply"),
                ],
                vec![
                    Span::accent("▸ "),
                    Span::italic("a concise editor who eliminates ambiguity and wasted words"),
                ],
            ],
        },
        AskBlock::Dim(
            "Leave the default, or edit it to fit. You can change this anytime in Configure."
                .to_string(),
        ),
    ])
}

/// `toneDescription(name, identity)`: the tone question guidance.
pub fn tone_description(name: &str, identity: &str) -> AskDescription {
    AskDescription::Blocks(vec![
        // `<Text bold color={theme.accent}>{name}</Text>` around both mentions,
        // the identity in `<Text italic>`.
        AskBlock::Para(vec![
            Span::plain("You are configuring "),
            Span::accent_bold(name),
            Span::plain(" ("),
            Span::italic(identity),
            Span::plain("). How should "),
            Span::accent_bold(name),
            Span::plain(" write and speak?"),
        ]),
        AskBlock::Dim("You can change the communication tone anytime in Configure.".to_string()),
    ])
}

/// `skillsDescription(name)`: the expertise picker guidance.
pub fn skills_description(name: &str) -> AskDescription {
    AskDescription::Blocks(vec![
        AskBlock::Para(vec![
            Span::plain("What should "),
            Span::accent_bold(name),
            Span::plain(
                " be good at? These seed the expertise section in IDENTITY.md — the grounding your phantom draws upon when answering.",
            ),
        ]),
        AskBlock::Dim(
            "Optional — press space to toggle, ↵ to confirm. Editable anytime in IDENTITY.md."
                .to_string(),
        ),
    ])
}

/// `ownerDescription(name)`: the owner-name guidance and Examples card.
pub fn owner_description(name: &str) -> AskDescription {
    AskDescription::Blocks(vec![
        AskBlock::Para(vec![
            Span::plain("What should "),
            Span::accent_bold(name),
            Span::plain(
                " call you? This defines who the phantom serves — it greets you by name, and knows who it takes direction from.",
            ),
        ]),
        AskBlock::Example {
            label: "✦ Examples".to_string(),
            rows: vec![
                vec![Span::accent("▸ "), Span::italic("Andrew")],
                vec![Span::accent("▸ "), Span::italic("Kate")],
            ],
        },
        AskBlock::Dim(
            "Optional — leave blank to skip. Editable anytime in IDENTITY.md.".to_string(),
        ),
    ])
}

const FOOTER_SAVE: FooterKey = FooterKey {
    icon: Some(BADGE_SAVE),
    key: "↵",
    label: "Save",
};
const FOOTER_BACK: FooterKey = FooterKey {
    icon: Some(BADGE_BACK),
    key: "esc",
    label: "Back",
};
const FOOTER_QUIT: FooterKey = FooterKey {
    icon: Some(BADGE_QUIT),
    key: "ctrl+q",
    label: "Quit",
};

/// Draw the rounded example card at `(left, y)`; returns the row below it.
///
/// `ExampleBox` in `personaQuestions.tsx`: round border, `paddingX 2`,
/// `alignSelf: flex-start`, so the card is as wide as its widest row plus the
/// padding and the two border columns.
fn draw_example(
    canvas: &mut Canvas,
    left: usize,
    mut y: usize,
    width: usize,
    label: &str,
    rows: &[Vec<Span>],
) -> usize {
    // Content wraps inside the card at the widest it may be: the body width
    // minus two border columns and two columns of padding each side.
    let max_content = width.saturating_sub(6).max(1);
    let label_lines: Vec<Vec<Span>> = wrap_text(label, max_content)
        .into_iter()
        .map(|l| vec![Span::accent_bold(l)])
        .collect();
    let label_count = label_lines.len();
    let mut lines: Vec<Vec<Span>> = label_lines;
    for row in rows {
        lines.extend(wrap_spans(row, max_content));
    }
    let content = lines.iter().map(|l| span_width(l)).max().unwrap_or(0);
    let inner = content + 4;
    let bar: String = std::iter::repeat_n('─', inner).collect();

    // `ExampleBox`: `borderStyle="round" borderColor={theme.accent}`, the
    // label `color={theme.accent} bold`, the example rows foreground with
    // their own inline styles (accent pointer, italic example text).
    let border = accent_style();
    canvas.put_styled(left, y, &format!("╭{bar}╮"), border);
    y += 1;
    for (i, line) in lines.iter().enumerate() {
        let pad = " ".repeat(content.saturating_sub(span_width(line)));
        let width = markdown::text_width("│") + span_width(line) + 4 + pad.len();
        canvas.put_styled(left, y, "│", border);
        if i < label_count {
            // The caption line: the padding carries the accent-bold style.
            let text = format!("  {}{pad}  ", span_text(line));
            canvas.put_styled(left + 1, y, &text, accent_style().bold());
        } else {
            canvas.put_styled(left + 1, y, "  ", Style::new());
            let mut x = left + 3;
            for run in line {
                canvas.put_styled(x, y, &run.text, run.style());
                // The canvas holds one character per cell: advance by the
                // characters written, not their display columns.
                x += run.text.chars().count();
            }
            canvas.put_styled(x, y, &format!("{pad}  "), Style::new());
        }
        canvas.put_styled(left + width, y, "│", border);
        y += 1;
    }
    canvas.put_styled(left, y, &format!("╰{bar}╯"), border);
    y + 1
}

/// Draw a description slot at `(left, y)` — the plain dim string or the
/// styled guidance blocks — clipped below `bottom`, returning the row below.
///
/// `plain_margin` adds the one-row gap `Ask.tsx` gives a string description
/// (`marginBottom={typeof description === "string" ? 1 : 0}`); the Choose and
/// MultiChoose screens carry no such margin.
pub fn draw_description(
    canvas: &mut Canvas,
    left: usize,
    mut y: usize,
    width: usize,
    bottom: usize,
    description: &AskDescription,
    plain_margin: bool,
) -> usize {
    match description {
        AskDescription::Plain(text) => {
            for line in wrap_text(text, width) {
                if y >= bottom {
                    break;
                }
                canvas.put_styled(left, y, &line, dim_style());
                y += 1;
            }
            if plain_margin {
                y += 1;
            }
        }
        AskDescription::Blocks(blocks) => {
            for block in blocks {
                match block {
                    AskBlock::Para(spans) => {
                        for line in wrap_spans(spans, width) {
                            if y >= bottom {
                                break;
                            }
                            let mut x = left;
                            for run in &line {
                                canvas.put_styled(x, y, &run.text, run.style());
                                // One character per canvas cell.
                                x += run.text.chars().count();
                            }
                            y += 1;
                        }
                    }
                    AskBlock::Dim(text) => {
                        for line in wrap_text(text, width) {
                            if y >= bottom {
                                break;
                            }
                            canvas.put_styled(left, y, &line, dim_style());
                            y += 1;
                        }
                    }
                    AskBlock::Example { label, rows: lines } => {
                        // ExampleBox: marginTop 1, marginBottom 1.
                        y += 1;
                        if y < bottom {
                            y = draw_example(canvas, left, y, width, label, lines);
                        }
                        y += 1;
                    }
                }
            }
        }
    }
    y
}

/// Render the input screen into a fresh `cols` x `rows` canvas.
pub fn render_ask(
    request: &AskRequest,
    state: &AskState,
    no_back: bool,
    on_quit: bool,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let mut footer: Vec<FooterKey> = vec![FOOTER_SAVE];
    if no_back {
        if on_quit {
            footer.push(FOOTER_QUIT);
        }
    } else {
        footer.push(FOOTER_BACK);
    }
    let crumbs = if request.masked { "secret" } else { "value" };
    let spec = FrameSpec {
        title: &["configure", crumbs],
        status: None,
        status_color: None,
        footer: &footer,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    // `<Text bold>{title}</Text>`
    canvas.put_styled(left, y, &request.title, Style::new().bold());
    y += 1;

    if let Some(description) = &request.description {
        // A string description is `<Text color={theme.dim}>` with marginBottom
        // 1; the block form carries its own node-level colours and margins.
        y = draw_description(&mut canvas, left, y, width, body.bottom, description, true);
    }

    if let Some(hint) = &request.hint {
        // `<Text color={theme.dim}>{hint}</Text>`
        for line in wrap_text(hint, width) {
            if y >= body.bottom {
                break;
            }
            canvas.put_styled(left, y, &line, dim_style());
            y += 1;
        }
        // The hint's Box carries marginBottom 1.
        y += 1;
    }

    if y < body.bottom {
        let shown = if request.masked {
            "•".repeat(state.value.encode_utf16().count())
        } else {
            state.value.clone()
        };
        // `<Text color={theme.accent}>{"› "}</Text><Text>{shown}</Text><Text color={theme.accent}>▌</Text>`
        canvas.put_styled(left, y, "› ", accent_style());
        canvas.put(left + 2, y, &shown);
        canvas.put_styled(
            left + 2 + markdown::text_width(&shown),
            y,
            "▌",
            accent_style(),
        );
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

    fn wizard_name_request() -> AskRequest {
        AskRequest {
            title: "Persona Name".to_string(),
            description: Some(name_description()),
            hint: Some(
                "Lowercase letters, digits, hyphens (-), or underscores (_), starting with a letter or digit."
                    .to_string(),
            ),
            masked: false,
            initial: Some(String::new()),
            allow_empty: false,
        }
    }

    fn wizard_identity_request() -> AskRequest {
        AskRequest {
            title: "One-Line Identity".to_string(),
            description: Some(identity_description("carol")),
            hint: Some("You are carol, ___".to_string()),
            masked: false,
            initial: Some("a helpful, no-nonsense assistant".to_string()),
            allow_empty: false,
        }
    }

    #[test]
    fn the_ansi_frame_styles_title_dim_prose_and_the_accent_input() {
        let request = wizard_name_request();
        let state = AskState::for_request(&request);
        let canvas = render_ask(&request, &state, false, false, VERSION, 100, 40);
        let ansi = canvas.ansi_screen();
        // `<Text bold>{title}</Text>`
        assert!(ansi.contains("\x1b[0;1mPersona Name"));
        // Body prose stays foreground; the ExampleBox border and its bold
        // label are `theme.accent`.
        assert!(ansi.contains("This is the name your phantom will be called"));
        assert!(ansi.contains("\x1b[0;36m╭"));
        assert!(ansi.contains("\x1b[0;1;36m  ✦ Examples"));
        assert!(ansi.contains("\x1b[0;36m│"));
        // The hint is `theme.dim`, the prompt and caret `theme.accent`.
        assert!(ansi.contains("\x1b[0;90mLowercase letters, digits, hyphens"));
        let rows: Vec<String> = (0..40).map(|y| canvas.ansi_line(y)).collect();
        let input = rows
            .iter()
            .find(|r| r.contains("›"))
            .expect("the input row is drawn");
        // Empty box: the prompt and the caret are one accent run, the value
        // (plain foreground) sits between them.
        assert!(input.contains("\x1b[0;36m› ▌"));
        assert!(input.ends_with("▌\x1b[0m"));
        for y in 0..40 {
            assert_eq!(
                crate::tui::canvas::strip_ansi(&canvas.ansi_line(y)).trim_end(),
                canvas.line(y),
                "row {y} changed text under the ANSI frame"
            );
        }
    }

    #[test]
    fn a_dim_block_and_the_identity_examples_are_styled() {
        let request = wizard_identity_request();
        let state = AskState::for_request(&request);
        let canvas = render_ask(&request, &state, false, false, VERSION, 100, 40);
        let ansi = canvas.ansi_screen();
        // `AskBlock::Dim` prose is `theme.dim`.
        assert!(ansi.contains("\x1b[0;90mLeave the default, or edit it to fit."));
        // The quoted identity sentence is `bold color={theme.accent}` inside
        // the foreground paragraph.
        // The quoted identity sentence wraps across rows inside its own span,
        // so the accent-bold run opens mid-sentence and the prose after it is
        // back to the foreground colour.
        assert!(
            ansi.contains("\x1b[0;1;36mare carol, ___\"\x1b[0m and guides how it thinks"),
            "the quoted identity sentence is accent-bold: {ansi}"
        );
        // The first row's label is the accent-bold caption; the example rows
        // carry an accent `▸ ` pointer and italic text.
        assert!(ansi.contains("\x1b[0;1;36m  ✦ Examples"));
        assert!(ansi.contains("\x1b[0;36m▸ \x1b[0;3ma senior software engineer who cares about correctness and testing"));
        assert!(ansi.contains(
            "\x1b[0;36m▸ \x1b[0;3ma concise editor who eliminates ambiguity and wasted words"
        ));
    }

    #[test]
    fn the_name_example_card_bolds_the_names_and_dims_the_separators() {
        let request = wizard_name_request();
        let state = AskState::for_request(&request);
        let canvas = render_ask(&request, &state, false, false, VERSION, 100, 40);
        let ansi = canvas.ansi_screen();
        let row = ansi
            .lines()
            .find(|l| crate::tui::canvas::strip_ansi(l).contains("lena · study-buddy · ops-bot"))
            .expect("the examples row is drawn");
        assert!(
            row.contains("\x1b[0;1;36mlena\x1b[0;90m · \x1b[0;1;36mstudy-buddy\x1b[0;90m · \x1b[0;1;36mops-bot"),
            "names bold accent, separators dim: {row}"
        );
    }

    #[test]
    fn the_tone_prose_bolds_the_name_and_italicises_the_identity() {
        let request = AskRequest {
            title: "Default Tone".to_string(),
            description: Some(tone_description("carol", "a patient tutor")),
            hint: None,
            masked: false,
            initial: None,
            allow_empty: false,
        };
        let state = AskState::for_request(&request);
        let canvas = render_ask(&request, &state, false, false, VERSION, 100, 40);
        let ansi = canvas.ansi_screen();
        assert!(
            ansi.contains(
                "You are configuring \x1b[0;1;36mcarol\x1b[0m (\x1b[0;3ma patient tutor\x1b[0m). How should \x1b[0;1;36mcarol\x1b[0m write and speak?"
            ),
            "accent-bold name and italic identity in the tone question: {ansi}"
        );
    }

    #[test]
    fn a_wide_character_run_keeps_the_prose_after_it_contiguous() {
        // The canvas holds one character per cell, so a styled run advances
        // the cursor by the characters it wrote, not their display columns.
        let request = AskRequest {
            title: "Default Tone".to_string(),
            description: Some(tone_description("carol", "日本語-ボット")),
            hint: None,
            masked: false,
            initial: None,
            allow_empty: false,
        };
        let state = AskState::for_request(&request);
        let canvas = render_ask(&request, &state, false, false, VERSION, 100, 40);
        let row = (0..40)
            .map(|y| canvas.line(y))
            .find(|l| l.contains("You are configuring"))
            .expect("the tone guidance paragraph is drawn");
        assert!(
            row.contains(
                "You are configuring carol (日本語-ボット). How should carol write and speak?"
            ),
            "the wide identity run leaves no gap before the following prose: {row}"
        );
    }

    #[test]
    fn wrapped_span_lines_keep_the_plain_wrap_text_breaks() {
        // The span wrapper must break at the same columns as `wrap_text`, or
        // the golden frames drift the moment a paragraph gains a span.
        let prose = "The defining core sentence that shapes who this phantom is. It opens every conversation as \"You are carol, ___\" and guides how it thinks, writes, and solves problems.";
        let spans = vec![
            Span::plain("The defining core sentence that shapes who this phantom is. It opens every conversation as "),
            Span::accent_bold("\"You are carol, ___\""),
            Span::plain(" and guides how it thinks, writes, and solves problems."),
        ];
        for width in [20usize, 33, 50, 91] {
            let want = wrap_text(prose, width);
            let got: Vec<String> = wrap_spans(&spans, width)
                .iter()
                .map(|line| span_text(line))
                .collect();
            assert_eq!(got, want, "width {width}");
        }
    }

    #[test]
    fn wizard_name_frame_matches_the_ink_golden() {
        let request = wizard_name_request();
        let state = AskState::for_request(&request);
        let canvas = render_ask(&request, &state, false, false, VERSION, 100, 40);
        let want: Vec<String> = golden("wizard-name")
            .into_iter()
            .map(|l| l.replace("<VERSION>", VERSION))
            .collect();
        for y in 0..40 {
            assert_eq!(
                canvas.line(y),
                want.get(y).cloned().unwrap_or_default(),
                "row {y} differs from the recorded frame"
            );
        }
    }

    #[test]
    fn wizard_identity_frame_matches_the_ink_golden() {
        let request = wizard_identity_request();
        let state = AskState::for_request(&request);
        let canvas = render_ask(&request, &state, false, false, VERSION, 100, 40);
        let want: Vec<String> = golden("wizard-identity")
            .into_iter()
            .map(|l| l.replace("<VERSION>", VERSION))
            .collect();
        for y in 0..40 {
            assert_eq!(
                canvas.line(y),
                want.get(y).cloned().unwrap_or_default(),
                "row {y} differs from the recorded frame"
            );
        }
    }

    #[test]
    fn masked_values_render_only_dots() {
        let request = AskRequest {
            title: "API key".to_string(),
            description: None,
            hint: None,
            masked: true,
            initial: Some("sk-secret".to_string()),
            allow_empty: false,
        };
        let state = AskState::for_request(&request);
        let canvas = render_ask(&request, &state, false, false, VERSION, 100, 40);
        assert_eq!(
            canvas.line(0),
            format!(" phantombot v{VERSION} ▸ configure ▸ secret")
        );
        assert_eq!(canvas.line(3), " › •••••••••▌");
        assert!(!canvas.screen().contains("sk-secret"));
    }

    #[test]
    fn submit_trims_and_refuses_an_empty_box() {
        let request = wizard_name_request();
        let mut state = AskState::default();
        // An empty box is not an answer by default.
        assert_eq!(
            apply_key(&mut state, &request, false, false, AskKey::Return),
            None
        );
        // Typing edits the value; enter answers the trimmed text.
        for c in " carol ".chars() {
            let action = apply_key(
                &mut state,
                &request,
                false,
                false,
                AskKey::Char(c.to_string()),
            );
            assert_eq!(action, Some(AskAction::Edited(state.value.clone())));
        }
        assert_eq!(
            apply_key(&mut state, &request, false, false, AskKey::Return),
            Some(AskAction::Answer("carol".to_string()))
        );
        // Backspace removes the last character.
        assert_eq!(
            apply_key(&mut state, &request, false, false, AskKey::Backspace),
            Some(AskAction::Edited(" carol".to_string()))
        );
        // Escape is a cancel, never an empty answer.
        assert_eq!(
            apply_key(&mut state, &request, false, false, AskKey::Escape),
            Some(AskAction::Cancel)
        );
        // allow_empty turns an empty box into a real answer.
        let mut request = request;
        request.allow_empty = true;
        let mut state = AskState::default();
        assert_eq!(
            apply_key(&mut state, &request, false, false, AskKey::Return),
            Some(AskAction::Answer(String::new()))
        );
    }

    #[test]
    fn ctrl_q_quits_only_on_a_noback_flow_with_a_quit_handler() {
        let request = wizard_name_request();
        let mut state = AskState::default();
        assert_eq!(
            apply_key(&mut state, &request, true, true, AskKey::CtrlQ),
            Some(AskAction::Quit)
        );
        assert_eq!(
            apply_key(&mut state, &request, false, false, AskKey::CtrlQ),
            None
        );
        assert_eq!(
            apply_key(&mut state, &request, true, false, AskKey::CtrlQ),
            None
        );
    }

    #[test]
    fn a_chunk_with_a_newline_submits_before_it_and_keeps_the_rest() {
        let applied = apply_text_chunk("car", "ol\r\nnext");
        assert_eq!(
            applied,
            TextChunkResult {
                text: "next".to_string(),
                submit: Some("carol".to_string()),
            }
        );
        // A newline alone on an empty field submits nothing and keeps the rest.
        let applied = apply_text_chunk("", "\r\nnext");
        assert_eq!(
            applied,
            TextChunkResult {
                text: "next".to_string(),
                submit: None,
            }
        );
        // No newline: plain append, including the raw chunk.
        assert_eq!(
            apply_text_chunk("car", "ol"),
            TextChunkResult {
                text: "carol".to_string(),
                submit: None,
            }
        );
        // The screen autosubmits when the chunk carried a newline.
        let request = wizard_name_request();
        let mut state = AskState {
            value: "car".to_string(),
        };
        assert_eq!(
            apply_key(
                &mut state,
                &request,
                false,
                false,
                AskKey::Char("ol\n".to_string())
            ),
            Some(AskAction::Answer("carol".to_string()))
        );
        // The box keeps the submitted text, exactly as `ref.current = submit ?? text`.
        assert_eq!(state.value, "carol");
    }

    #[test]
    fn trims_follow_ecmascript_whitespace_not_rust_whitespace() {
        // JS `trim()` strips U+FEFF and keeps U+0085; Rust's `str::trim` does
        // the reverse. A BOM-prefixed name is empty to TS and must be refused.
        let request = wizard_name_request();
        assert_eq!(
            apply_key(
                &mut AskState {
                    value: "\u{feff}".to_string()
                },
                &request,
                false,
                false,
                AskKey::Return
            ),
            None
        );
        assert_eq!(
            apply_key(
                &mut AskState {
                    value: "a\u{85}".to_string()
                },
                &request,
                false,
                false,
                AskKey::Return
            ),
            Some(AskAction::Answer("a\u{85}".to_string()))
        );
        let chunk = apply_text_chunk("x", "\n\u{feff} ");
        assert_eq!(chunk.text, "");
        assert_eq!(chunk.submit, Some("x".to_string()));
    }

    #[test]
    fn masked_dots_count_utf16_units_and_wide_carets_use_columns() {
        let request = AskRequest {
            title: "API key".to_string(),
            description: None,
            hint: None,
            masked: true,
            initial: Some("\u{1D518}a".to_string()),
            allow_empty: false,
        };
        let state = AskState::for_request(&request);
        let canvas = render_ask(&request, &state, false, false, VERSION, 100, 40);
        // An astral char is two UTF-16 units: two dots, like JS value.length.
        assert_eq!(canvas.line(3), " › •••▌");
        let request = AskRequest {
            title: "Name".to_string(),
            description: None,
            hint: None,
            masked: false,
            initial: Some("日本語".to_string()),
            allow_empty: false,
        };
        let state = AskState::for_request(&request);
        let canvas = render_ask(&request, &state, false, false, VERSION, 100, 40);
        // Three 2-column glyphs: the caret sits 6 columns past the prefix.
        assert_eq!(canvas.line(3), " › 日本語   ▌");
    }
}
