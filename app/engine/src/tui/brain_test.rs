//! Screen — the brain test (`src/tui/screens/BrainTest.tsx`), R8.
//!
//! Runs a live turn through the configured model harness and asks for a
//! verdict before the configuration is applied: testing → success/failure →
//! apply or retry. The probe itself is owned by the caller; this module is the
//! screen: the pure stage/selection state, the key map (`useInput`), and the
//! layout.
//!
//! No frame in `app/tui-frames/` covers this screen; the rendered frames below
//! are pinned from a live Ink mount of `BrainTestScreen` in the App's
//! full-height box (100x40, write replayed through the VT). The frame is the
//! contract: same text at the same rows, same keys.

use super::canvas::{Canvas, Style};
use super::frame::{draw_frame, FooterKey, FrameSpec};
use super::markdown;
use super::theme::*;

/// Footer badge for "continue" (`badge.continue` in `src/tui/theme.ts`).
const FOOTER_CONTINUE: &str = "→";

/// Word-wrap `text` to `width` characters, the way Ink's Text wrap does in
/// the pinned frames: break at the last space at or before the limit (a space
/// on the limit is carried to the next line), else hard-break at the width.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut rest = text;
    loop {
        if rest.chars().count() <= width {
            lines.push(rest.to_string());
            break;
        }
        let mut space_at: Option<usize> = None;
        for (i, c) in rest.chars().enumerate() {
            if i > width {
                break;
            }
            if c == ' ' {
                space_at = Some(i);
            }
        }
        match space_at {
            Some(p) if p == width => {
                lines.push(rest.chars().take(p).collect::<String>());
                rest = &rest[char_byte_index(rest, p)..];
            }
            Some(p) => {
                lines.push(rest.chars().take(p).collect::<String>());
                rest = &rest[char_byte_index(rest, p + 1)..];
            }
            None => {
                lines.push(rest.chars().take(width).collect::<String>());
                rest = &rest[char_byte_index(rest, width)..];
            }
        }
    }
    lines
}

/// Byte offset of character index `n` in `s` (or the end of the string).
fn char_byte_index(s: &str, n: usize) -> usize {
    s.char_indices().nth(n).map(|(i, _)| i).unwrap_or(s.len())
}

/// The Braille spinner frames (`SPINNER_FRAMES` in `Spinner.tsx`).
pub const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The spinner glyph for tick `tick` (`SPINNER_FRAMES[tick % len]`).
pub fn spinner_frame(tick: usize) -> &'static str {
    SPINNER_FRAMES[tick % SPINNER_FRAMES.len()]
}

/// Default description when the request names none.
pub const DEFAULT_DESCRIPTION: &str =
    "Sending one turn through the harness to verify model routing and credentials.";

/// What the screen is testing (`BrainTestRequest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrainTestRequest {
    pub persona: String,
    pub harness: String,
    /// Overrides the `["brain", persona, "test"]` breadcrumb.
    pub frame_title: Option<Vec<String>>,
    /// Overrides [`DEFAULT_DESCRIPTION`].
    pub description: Option<String>,
}

impl BrainTestRequest {
    pub fn new(persona: impl Into<String>, harness: impl Into<String>) -> Self {
        BrainTestRequest {
            persona: persona.into(),
            harness: harness.into(),
            frame_title: None,
            description: None,
        }
    }

    /// The breadcrumb the frame draws.
    pub fn title(&self) -> Vec<String> {
        match &self.frame_title {
            Some(title) => title.clone(),
            None => vec![
                "brain".to_string(),
                self.persona.clone(),
                "test".to_string(),
            ],
        }
    }
}

/// The stage the probe has reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrainTestStage {
    Testing,
    Success { detail: String },
    Failure { detail: String },
}

impl BrainTestStage {
    fn status(&self) -> &'static str {
        match self {
            BrainTestStage::Testing => "testing...",
            BrainTestStage::Success { .. } => "passed",
            BrainTestStage::Failure { .. } => "failed",
        }
    }
}

/// What the screen answers (`BrainTestResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrainTestResult {
    Success { apply: bool, detail: String },
    Failure { retry: bool, detail: String },
}

/// The screen's live state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrainTestState {
    pub stage: BrainTestStage,
    pub selected_option: usize,
}

impl BrainTestState {
    /// In flight: the probe has not answered yet.
    pub fn testing() -> Self {
        BrainTestState {
            stage: BrainTestStage::Testing,
            selected_option: 0,
        }
    }

    /// The probe returned `{ ok, detail }` — the same defaults as the TS
    /// effect: an empty detail gets the canned sentence.
    pub fn probe_result(ok: bool, detail: &str) -> Self {
        let stage = if ok {
            BrainTestStage::Success {
                detail: if detail.is_empty() {
                    "Model responded successfully.".to_string()
                } else {
                    detail.to_string()
                },
            }
        } else {
            BrainTestStage::Failure {
                detail: if detail.is_empty() {
                    "Probe returned an error with no details.".to_string()
                } else {
                    detail.to_string()
                },
            }
        };
        BrainTestState {
            stage,
            selected_option: 0,
        }
    }

    /// The probe rejected with an error: the message is shown verbatim.
    pub fn probe_error(message: &str) -> Self {
        BrainTestState {
            stage: BrainTestStage::Failure {
                detail: message.to_string(),
            },
            selected_option: 0,
        }
    }
}

/// `useInput` key class for this screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrainTestKey {
    Escape,
    UpArrow,
    DownArrow,
    LeftArrow,
    RightArrow,
    Return,
    Char(char),
    Other,
}

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrainTestAction {
    /// The user answered; the caller moves on.
    Answer(BrainTestResult),
    /// The cursor moved to this option (the screen owns the state).
    Select(usize),
}

/// Apply one keypress exactly as `BrainTest.tsx`'s `useInput` does, mutating
/// `state` in place. Returns `None` when the key does nothing.
pub fn apply_key(state: &mut BrainTestState, key: BrainTestKey) -> Option<BrainTestAction> {
    match &state.stage {
        BrainTestStage::Testing => {
            if key == BrainTestKey::Escape {
                return Some(BrainTestAction::Answer(BrainTestResult::Failure {
                    retry: false,
                    detail: "Test cancelled by user".to_string(),
                }));
            }
            None
        }
        BrainTestStage::Success { detail } => {
            let detail = detail.clone();
            match key {
                BrainTestKey::Char('y') | BrainTestKey::Char('Y') => {
                    Some(BrainTestAction::Answer(BrainTestResult::Success {
                        apply: true,
                        detail,
                    }))
                }
                BrainTestKey::Char('n') | BrainTestKey::Char('N') | BrainTestKey::Escape => {
                    Some(BrainTestAction::Answer(BrainTestResult::Success {
                        apply: false,
                        detail,
                    }))
                }
                BrainTestKey::UpArrow | BrainTestKey::LeftArrow => {
                    state.selected_option = 0;
                    Some(BrainTestAction::Select(0))
                }
                BrainTestKey::DownArrow | BrainTestKey::RightArrow => {
                    state.selected_option = 1;
                    Some(BrainTestAction::Select(1))
                }
                BrainTestKey::Return => Some(BrainTestAction::Answer(BrainTestResult::Success {
                    apply: state.selected_option == 0,
                    detail,
                })),
                _ => None,
            }
        }
        BrainTestStage::Failure { detail } => {
            let detail = detail.clone();
            match key {
                BrainTestKey::Char('y') | BrainTestKey::Char('Y') => {
                    Some(BrainTestAction::Answer(BrainTestResult::Failure {
                        retry: true,
                        detail,
                    }))
                }
                BrainTestKey::Char('n') | BrainTestKey::Char('N') | BrainTestKey::Escape => {
                    Some(BrainTestAction::Answer(BrainTestResult::Failure {
                        retry: false,
                        detail,
                    }))
                }
                BrainTestKey::UpArrow | BrainTestKey::LeftArrow => {
                    state.selected_option = 0;
                    Some(BrainTestAction::Select(0))
                }
                BrainTestKey::DownArrow | BrainTestKey::RightArrow => {
                    state.selected_option = 1;
                    Some(BrainTestAction::Select(1))
                }
                BrainTestKey::Return => Some(BrainTestAction::Answer(BrainTestResult::Failure {
                    retry: state.selected_option == 0,
                    detail,
                })),
                _ => None,
            }
        }
    }
}

const FOOTER_TESTING: [FooterKey; 1] = [FooterKey {
    icon: Some(BADGE_BACK),
    key: "esc",
    label: "Back",
}];

const FOOTER_DONE: [FooterKey; 3] = [
    FooterKey {
        icon: Some(BADGE_MOVE),
        key: "↑↓",
        label: "Select",
    },
    FooterKey {
        icon: Some(FOOTER_CONTINUE),
        key: "↵",
        label: "Confirm",
    },
    FooterKey {
        icon: Some(BADGE_BACK),
        key: "esc",
        label: "Back",
    },
];

const OPTIONS_SUCCESS: [&str; 2] = ["Yes, apply configuration", "No, discard and keep previous"];
const OPTIONS_FAILURE: [&str; 2] = ["Yes, retry setup & test", "No, back to Configure"];

/// One styled run on a result-box row.
type BoxRun = (String, Style);

/// Write `runs` left to right from `(x, y)`, each in its own style.
fn put_runs(canvas: &mut Canvas, x: usize, y: usize, runs: &[(&str, Style)]) {
    let mut x = x;
    for (text, style) in runs {
        canvas.put_styled(x, y, text, *style);
        x += text.chars().count();
    }
}

/// Paint styled `runs` wrapped like Ink's Text at `width`, starting on row
/// `y` and stopping before `bottom`; returns the next free row.
///
/// The wrap is [`wrap_text`] over the plain text; each output line is mapped
/// back to the run styles of the characters it carries (a carried space
/// keeps its style, a dropped break space is skipped).
fn put_wrapped_runs(
    canvas: &mut Canvas,
    left: usize,
    mut y: usize,
    bottom: usize,
    width: usize,
    runs: &[(&str, Style)],
) -> usize {
    let plain: String = runs.iter().map(|(t, _)| *t).collect();
    let mut styles: Vec<Style> = Vec::new();
    for (text, style) in runs {
        styles.extend(std::iter::repeat_n(*style, text.chars().count()));
    }
    let chars: Vec<char> = plain.chars().collect();
    let lines = wrap_text(&plain, width);
    let mut pos = 0usize;
    for (i, line) in lines.iter().enumerate() {
        if y < bottom {
            for (x, (j, c)) in (left..).zip(line.chars().enumerate()) {
                let style = styles.get(pos + j).copied().unwrap_or_default();
                canvas.put_styled(x, y, &c.to_string(), style);
            }
        }
        pos += line.chars().count();
        if i + 1 < lines.len() && !lines[i + 1].starts_with(' ') && chars.get(pos) == Some(&' ') {
            pos += 1;
        }
        y += 1;
    }
    y
}

/// Draw the rounded result box at `(left, y)`; returns the row below it.
///
/// `ExampleBox`-style geometry: round border in `border`, `paddingX 2`,
/// `alignSelf flex-start` so the box is as wide as its widest row, growing to
/// the body width when a failure detail wraps (the Text wraps at the box's
/// max content width, so the box then spans the body).
fn draw_result_box(
    canvas: &mut Canvas,
    left: usize,
    mut y: usize,
    width: usize,
    border: Style,
    rows: &[Vec<BoxRun>],
) -> usize {
    let plain_row =
        |row: &Vec<BoxRun>| -> String { row.iter().map(|(t, _)| t.as_str()).collect::<String>() };
    let content_area = rows
        .iter()
        .map(|r| plain_row(r).chars().count())
        .max()
        .unwrap_or(0)
        .min(width.saturating_sub(6));
    let box_width = content_area + 6;
    let bar: String = std::iter::repeat_n('─', box_width - 2).collect();

    canvas.put_styled(left, y, &format!("╭{bar}╮"), border);
    y += 1;
    for row in rows {
        canvas.put_styled(left, y, "│", border);
        let mut x = left + 3; // border cell + paddingX 2
        for (text, style) in row {
            canvas.put_styled(x, y, text, *style);
            x += text.chars().count();
        }
        canvas.put_styled(left + box_width - 1, y, "│", border);
        y += 1;
    }
    canvas.put_styled(left, y, &format!("╰{bar}╯"), border);
    y + 1
}

/// One `Selectable` option row: styled pointer, `label_style` on the label,
/// and the `blackBright` fill under the whole row (pointer + label + its
/// `paddingRight 1`) when selected.
fn draw_option(
    canvas: &mut Canvas,
    left: usize,
    y: usize,
    selected: bool,
    label: &str,
    label_style: Style,
) {
    canvas.put_styled(
        left,
        y,
        if selected { GLYPH_SELECTED } else { " " },
        selectable_pointer_style(selected),
    );
    canvas.put_styled(left + 2, y, label, label_style);
    if selected {
        canvas.paint_bg(left, y, markdown::text_width(label) + 3, COLOR_ROW);
    }
}

/// Render the brain-test screen into a fresh `cols` x `rows` canvas.
///
/// `spinner` is the current spinner glyph (`spinner_frame(tick)`); the app
/// re-renders every 80 ms while the probe is in flight.
pub fn render_brain_test(
    request: &BrainTestRequest,
    state: &BrainTestState,
    spinner: &str,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let title = request.title();
    let title_refs: Vec<&str> = title.iter().map(String::as_str).collect();
    let stage = &state.stage;
    let done = !matches!(stage, BrainTestStage::Testing);
    let footer = if done {
        &FOOTER_DONE[..]
    } else {
        &FOOTER_TESTING[..]
    };
    let spec = FrameSpec {
        title: &title_refs,
        status: Some(stage.status().to_string()),
        // `BrainTest.tsx`: green on a pass, red on a failure, the dim bar
        // while the probe is still in flight.
        status_color: match stage {
            BrainTestStage::Success { .. } => Some(COLOR_OK),
            BrainTestStage::Failure { .. } => Some(COLOR_BAD),
            BrainTestStage::Testing => None,
        },
        footer,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    // Headline + description block, marginBottom 1. The headline is bold
    // with the persona in `theme.accent`; the description is `theme.dim`.
    y = put_wrapped_runs(
        &mut canvas,
        left,
        y,
        body.bottom,
        width,
        &[
            ("Testing model configuration for ", Style::new().bold()),
            (&request.persona, accent_style().bold()),
            (" (", Style::new().bold()),
            (&request.harness, Style::new().bold()),
            (")", Style::new().bold()),
        ],
    );
    let description = request
        .description
        .as_deref()
        .unwrap_or(DEFAULT_DESCRIPTION);
    for line in wrap_text(description, width) {
        if y < body.bottom {
            canvas.put_styled(left, y, &line, dim_style());
        }
        y += 1;
    }
    y += 1; // marginBottom 1

    // Result box: border colour follows the stage (`theme.accent` testing,
    // `theme.ok` passed, `theme.bad` failed).
    let border = match stage {
        BrainTestStage::Testing => accent_style(),
        BrainTestStage::Success { .. } => ok_style(),
        BrainTestStage::Failure { .. } => bad_style(),
    };
    let mut box_rows: Vec<Vec<BoxRun>> = vec![match stage {
        BrainTestStage::Testing => vec![
            (format!("{spinner} "), accent_style()),
            ("Test in progress....".to_string(), Style::new().bold()),
        ],
        BrainTestStage::Success { .. } => vec![
            (format!("{GLYPH_OK} "), ok_style().bold()),
            ("Test succeeded".to_string(), ok_style().bold()),
        ],
        BrainTestStage::Failure { .. } => vec![
            (format!("{GLYPH_BAD} "), bad_style().bold()),
            ("Test failed".to_string(), bad_style().bold()),
        ],
    }];
    match stage {
        BrainTestStage::Success { detail } if !detail.is_empty() => {
            // TS: detail.length > 80 ? `${detail.slice(0, 77)}…` : detail —
            // both measured in UTF-16 code units.
            let shown: String = if detail.encode_utf16().count() > 80 {
                let mut s = crate::tasks::format::utf16_prefix(detail, 77);
                s.push('…');
                s
            } else {
                detail.clone()
            };
            box_rows.push(vec![
                ("  ".to_string(), Style::new()),
                ("Response: ".to_string(), dim_style()),
                (shown, accent_style().italic()),
            ]);
        }
        BrainTestStage::Failure { detail } if !detail.is_empty() => {
            // Text wrap="wrap": wraps inside the body at the widest the box
            // may grow (body width minus padding + borders + paddingLeft 2),
            // in `theme.warn`.
            let detail_width = width.saturating_sub(8).max(1);
            for raw in detail.split('\n') {
                for line in wrap_text(raw, detail_width) {
                    box_rows.push(vec![("  ".to_string(), Style::new()), (line, warn_style())]);
                }
            }
        }
        _ => {}
    }
    let after_box = draw_result_box(&mut canvas, left, y, width, border, &box_rows);

    // The box has marginBottom 1 and the block below marginTop 1.
    y = after_box + 2;

    match stage {
        BrainTestStage::Testing => {
            if y < body.bottom {
                canvas.put_styled(
                    left,
                    y,
                    "Awaiting response from model provider…",
                    dim_style(),
                );
            }
        }
        BrainTestStage::Success { .. } => {
            if y < body.bottom {
                put_runs(
                    &mut canvas,
                    left,
                    y,
                    &[
                        ("Test successful, apply? ", Style::new().bold()),
                        ("(Y/n)", accent_style().bold()),
                    ],
                );
            }
            y += 2;
            for (i, label) in OPTIONS_SUCCESS.iter().enumerate() {
                if y >= body.bottom {
                    break;
                }
                let selected = state.selected_option == i;
                let label_style = if i == 0 {
                    if selected {
                        Style::new().bold()
                    } else {
                        Style::new()
                    }
                } else if selected {
                    Style::new()
                } else {
                    dim_style()
                };
                draw_option(&mut canvas, left, y, selected, label, label_style);
                y += 1;
            }
        }
        BrainTestStage::Failure { .. } => {
            if y < body.bottom {
                put_runs(
                    &mut canvas,
                    left,
                    y,
                    &[
                        ("Test failed, retry? ", bad_style().bold()),
                        ("(Y/n)", accent_style().bold()),
                    ],
                );
            }
            y += 2;
            for (i, label) in OPTIONS_FAILURE.iter().enumerate() {
                if y >= body.bottom {
                    break;
                }
                let selected = state.selected_option == i;
                let label_style = if i == 0 {
                    if selected {
                        Style::new().bold()
                    } else {
                        Style::new()
                    }
                } else if selected {
                    Style::new()
                } else {
                    dim_style()
                };
                draw_option(&mut canvas, left, y, selected, label, label_style);
                y += 1;
            }
        }
    }

    canvas
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERSION: &str = "0.1.0-dev";
    const COLS: usize = 100;
    const ROWS: usize = 40;

    fn request(persona: &str, harness: &str) -> BrainTestRequest {
        BrainTestRequest::new(persona, harness)
    }

    fn assert_rows(canvas: &Canvas, expected: &[(usize, &str)]) {
        for (y, line) in expected {
            assert_eq!(&canvas.line(*y), line, "row {y}");
        }
    }

    #[test]
    fn testing_frame_matches_the_ink_render() {
        let req = request("batman", "pi");
        let state = BrainTestState::testing();
        let canvas = render_brain_test(&req, &state, "⠋", VERSION, COLS, ROWS);
        assert_rows(
            &canvas,
            &[
                (
                    0,
                    " phantombot v0.1.0-dev ▸ brain ▸ batman ▸ test                                           testing...",
                ),
                (2, " Testing model configuration for batman (pi)"),
                (
                    3,
                    " Sending one turn through the harness to verify model routing and credentials.",
                ),
                (5, " ╭──────────────────────────╮"),
                (6, " │  ⠋ Test in progress....  │"),
                (7, " ╰──────────────────────────╯"),
                (10, " Awaiting response from model provider…"),
                (38, " ← esc Back"),
            ],
        );
        // Nothing between the footer and the bottom.
        assert_eq!(canvas.line(39), "");
    }

    #[test]
    fn success_frame_matches_the_ink_render() {
        let req = request("batman", "pi");
        let state = BrainTestState::probe_result(true, "I am ready to help.");
        let canvas = render_brain_test(&req, &state, "⠋", VERSION, COLS, ROWS);
        assert_rows(
            &canvas,
            &[
                (
                    0,
                    " phantombot v0.1.0-dev ▸ brain ▸ batman ▸ test                                               passed",
                ),
                (5, " ╭───────────────────────────────────╮"),
                (6, " │  ✓ Test succeeded                 │"),
                (7, " │    Response: I am ready to help.  │"),
                (8, " ╰───────────────────────────────────╯"),
                (11, " Test successful, apply? (Y/n)"),
                (13, " ▸ Yes, apply configuration"),
                (14, "   No, discard and keep previous"),
                (38, " ⇅ ↑↓ Select → ↵ Confirm ← esc Back"),
            ],
        );
    }

    #[test]
    fn the_status_colour_reports_the_probe_outcome() {
        let req = request("batman", "pi");
        // In flight the status keeps the dim bar treatment (black 30 on the
        // grey fill); a pass turns it green, a failure red.
        let testing = render_brain_test(&req, &BrainTestState::testing(), "⠋", VERSION, COLS, ROWS);
        let line = testing.ansi_line(0);
        assert!(line.contains(" testing...\x1b[0m") || line.contains(" testing..."));
        assert!(!line.contains("\x1b[0;32;100m"));
        assert!(!line.contains("\x1b[0;31;100m"));
        let passed = render_brain_test(
            &req,
            &BrainTestState::probe_result(true, "I am ready to help."),
            "⠋",
            VERSION,
            COLS,
            ROWS,
        );
        assert!(passed
            .ansi_line(0)
            .contains("\x1b[0;32;100m passed\x1b[0;30;100m "));
        let failed = render_brain_test(
            &req,
            &BrainTestState::probe_error("boom"),
            "⠋",
            VERSION,
            COLS,
            ROWS,
        );
        assert!(failed
            .ansi_line(0)
            .contains("\x1b[0;31;100m failed\x1b[0;30;100m "));
    }

    #[test]
    fn success_selection_moves_to_the_second_row() {
        let req = request("batman", "pi");
        let mut state = BrainTestState::probe_result(true, "I am ready to help.");
        let action = apply_key(&mut state, BrainTestKey::DownArrow);
        assert_eq!(action, Some(BrainTestAction::Select(1)));
        let canvas = render_brain_test(&req, &state, "⠋", VERSION, COLS, ROWS);
        assert_rows(
            &canvas,
            &[
                (13, "   Yes, apply configuration"),
                (14, " ▸ No, discard and keep previous"),
            ],
        );
    }

    #[test]
    fn failure_multiline_frame_matches_the_ink_render() {
        let req = request("batman", "native");
        let state = BrainTestState::probe_result(
            false,
            "pi exited with code 1\nstderr tail: No API key found for openrouter",
        );
        let canvas = render_brain_test(&req, &state, "⠋", VERSION, COLS, ROWS);
        assert_rows(
            &canvas,
            &[
                (
                    0,
                    " phantombot v0.1.0-dev ▸ brain ▸ batman ▸ test                                               failed",
                ),
                (2, " Testing model configuration for batman (native)"),
                (5, " ╭──────────────────────────────────────────────────╮"),
                (6, " │  ✗ Test failed                                   │"),
                (7, " │    pi exited with code 1                         │"),
                (8, " │    stderr tail: No API key found for openrouter  │"),
                (9, " ╰──────────────────────────────────────────────────╯"),
                (12, " Test failed, retry? (Y/n)"),
                (14, " ▸ Yes, retry setup & test"),
                (15, "   No, back to Configure"),
            ],
        );
    }

    #[test]
    fn success_detail_is_capped_at_80_chars_with_an_ellipsis() {
        let req = request("batman", "pi");
        let state = BrainTestState::probe_result(true, &"x".repeat(100));
        let canvas = render_brain_test(&req, &state, "⠋", VERSION, COLS, ROWS);
        let expected_detail = format!("{}…", "x".repeat(77));
        let line = canvas.line(7);
        assert!(line.contains(&expected_detail), "{line}");
        assert_eq!(line.chars().count(), 97);
    }

    #[test]
    fn success_detail_cap_counts_utf16_code_units() {
        // 41 astral chars = 82 UTF-16 units > 80 even though chars().count() is 41.
        let req = request("batman", "pi");
        let state = BrainTestState::probe_result(true, &"😀".repeat(41));
        let canvas = render_brain_test(&req, &state, "⠋", VERSION, COLS, ROWS);
        let line = canvas.line(7);
        // slice(0, 77) keeps 38 pairs (76 units) and cuts the 39th in half → U+FFFD.
        let expected_detail = format!("{}\u{FFFD}…", "😀".repeat(38));
        assert!(line.contains(&expected_detail), "{line}");
    }

    #[test]
    fn failure_detail_wraps_at_the_body_width() {
        let req = request("batman", "pi");
        let state = BrainTestState::probe_result(false, &"wa".repeat(75));
        let canvas = render_brain_test(&req, &state, "⠋", VERSION, COLS, ROWS);
        let expected_first = format!(" │    {}  │", "wa".repeat(45));
        let expected_second = format!(" │    {}{}  │", "wa".repeat(30), " ".repeat(30));
        assert_eq!(canvas.line(7), expected_first);
        assert_eq!(canvas.line(8), expected_second);
        assert_eq!(canvas.line(9).chars().count(), 99);
    }

    #[test]
    fn custom_title_and_description_override_the_defaults() {
        let mut req = request("batman", "pi");
        req.frame_title = Some(vec![
            "phantombot".to_string(),
            "brain".to_string(),
            "reload".to_string(),
        ]);
        req.description = Some("Custom description line.".to_string());
        let state = BrainTestState::probe_result(true, "ok");
        let canvas = render_brain_test(&req, &state, "⠋", VERSION, COLS, ROWS);
        assert_rows(
            &canvas,
            &[
                (
                    0,
                    " phantombot v0.1.0-dev ▸ brain ▸ reload                                                      passed",
                ),
                (3, " Custom description line."),
                (5, " ╭────────────────────╮"),
                (6, " │  ✓ Test succeeded  │"),
                (7, " │    Response: ok    │"),
                (8, " ╰────────────────────╯"),
            ],
        );
    }

    #[test]
    fn probe_result_fills_the_canned_defaults() {
        let ok = BrainTestState::probe_result(true, "");
        assert_eq!(
            ok.stage,
            BrainTestStage::Success {
                detail: "Model responded successfully.".to_string()
            }
        );
        let fail = BrainTestState::probe_result(false, "");
        assert_eq!(
            fail.stage,
            BrainTestStage::Failure {
                detail: "Probe returned an error with no details.".to_string()
            }
        );
        let err = BrainTestState::probe_error("boom");
        assert_eq!(
            err.stage,
            BrainTestStage::Failure {
                detail: "boom".to_string()
            }
        );
    }

    #[test]
    fn testing_escape_cancels_and_other_keys_do_nothing() {
        let mut state = BrainTestState::testing();
        assert_eq!(apply_key(&mut state, BrainTestKey::Char('y')), None);
        assert_eq!(apply_key(&mut state, BrainTestKey::Return), None);
        assert_eq!(
            apply_key(&mut state, BrainTestKey::Escape),
            Some(BrainTestAction::Answer(BrainTestResult::Failure {
                retry: false,
                detail: "Test cancelled by user".to_string()
            }))
        );
    }

    #[test]
    fn success_keys_apply_or_discard() {
        let mut state = BrainTestState::probe_result(true, "all good");
        assert_eq!(
            apply_key(&mut state, BrainTestKey::Char('y')),
            Some(BrainTestAction::Answer(BrainTestResult::Success {
                apply: true,
                detail: "all good".to_string()
            }))
        );
        assert_eq!(
            apply_key(&mut state, BrainTestKey::Char('N')),
            Some(BrainTestAction::Answer(BrainTestResult::Success {
                apply: false,
                detail: "all good".to_string()
            }))
        );
        assert_eq!(
            apply_key(&mut state, BrainTestKey::Escape),
            Some(BrainTestAction::Answer(BrainTestResult::Success {
                apply: false,
                detail: "all good".to_string()
            }))
        );
        // Down then Enter declines; up then Enter applies.
        assert_eq!(
            apply_key(&mut state, BrainTestKey::DownArrow),
            Some(BrainTestAction::Select(1))
        );
        assert_eq!(
            apply_key(&mut state, BrainTestKey::Return),
            Some(BrainTestAction::Answer(BrainTestResult::Success {
                apply: false,
                detail: "all good".to_string()
            }))
        );
        assert_eq!(
            apply_key(&mut state, BrainTestKey::LeftArrow),
            Some(BrainTestAction::Select(0))
        );
        assert_eq!(
            apply_key(&mut state, BrainTestKey::Return),
            Some(BrainTestAction::Answer(BrainTestResult::Success {
                apply: true,
                detail: "all good".to_string()
            }))
        );
    }

    #[test]
    fn failure_keys_retry_or_decline() {
        let mut state = BrainTestState::probe_result(false, "rate limit exceeded");
        assert_eq!(
            apply_key(&mut state, BrainTestKey::Char('Y')),
            Some(BrainTestAction::Answer(BrainTestResult::Failure {
                retry: true,
                detail: "rate limit exceeded".to_string()
            }))
        );
        assert_eq!(
            apply_key(&mut state, BrainTestKey::Escape),
            Some(BrainTestAction::Answer(BrainTestResult::Failure {
                retry: false,
                detail: "rate limit exceeded".to_string()
            }))
        );
        assert_eq!(
            apply_key(&mut state, BrainTestKey::RightArrow),
            Some(BrainTestAction::Select(1))
        );
        assert_eq!(
            apply_key(&mut state, BrainTestKey::Return),
            Some(BrainTestAction::Answer(BrainTestResult::Failure {
                retry: false,
                detail: "rate limit exceeded".to_string()
            }))
        );
        assert_eq!(
            apply_key(&mut state, BrainTestKey::UpArrow),
            Some(BrainTestAction::Select(0))
        );
        assert_eq!(
            apply_key(&mut state, BrainTestKey::Return),
            Some(BrainTestAction::Answer(BrainTestResult::Failure {
                retry: true,
                detail: "rate limit exceeded".to_string()
            }))
        );
    }

    #[test]
    fn spinner_frames_cycle() {
        assert_eq!(spinner_frame(0), "⠋");
        assert_eq!(spinner_frame(1), "⠙");
        assert_eq!(spinner_frame(10), "⠋");
        assert_eq!(spinner_frame(11), "⠙");
    }

    #[test]
    fn the_ansi_frame_styles_the_testing_screen() {
        let req = request("batman", "pi");
        let canvas = render_brain_test(&req, &BrainTestState::testing(), "⠋", VERSION, COLS, ROWS);
        // Headline bold with the persona accented, description dim.
        let head = canvas.ansi_line(2);
        assert!(
            head.contains("\x1b[0;1mTesting model configuration for \x1b[0;1;36mbatman"),
            "{head:?}"
        );
        assert!(head.contains("\x1b[0;1m (pi)"), "{head:?}");
        let desc = canvas.ansi_line(3);
        assert!(
            desc.contains("\x1b[0;90mSending one turn through the harness"),
            "{desc:?}"
        );
        // Accent border and spinner; the label is bold in the default colour.
        let top = canvas.ansi_line(5);
        assert!(top.contains("\x1b[0;36m╭"), "{top:?}");
        let row = canvas.ansi_line(6);
        assert!(row.contains("\x1b[0;36m⠋ "), "{row:?}");
        assert!(row.contains("\x1b[0;1mTest in progress...."), "{row:?}");
        // The waiting hint is dim.
        let hint = canvas.ansi_line(10);
        assert!(
            hint.contains("\x1b[0;90mAwaiting response from model provider…"),
            "{hint:?}"
        );
    }

    #[test]
    fn the_ansi_frame_styles_the_success_screen() {
        let req = request("batman", "pi");
        let state = BrainTestState::probe_result(true, "I am ready to help.");
        let canvas = render_brain_test(&req, &state, "⠋", VERSION, COLS, ROWS);
        // Green border, green bold glyph + label on the same run.
        let top = canvas.ansi_line(5);
        assert!(top.contains("\x1b[0;32m╭"), "{top:?}");
        let row = canvas.ansi_line(6);
        assert!(row.contains("\x1b[0;1;32m✓ Test succeeded"), "{row:?}");
        // "Response: " dim, the detail italic accent.
        let detail = canvas.ansi_line(7);
        assert!(detail.contains("\x1b[0;90mResponse: "), "{detail:?}");
        assert!(
            detail.contains("\x1b[0;3;36mI am ready to help."),
            "{detail:?}"
        );
        // Prompt bold with the accent shortcut; option 0 selected: accent
        // bold pointer, bold label, blackBright fill across pointer+label+pad.
        let prompt = canvas.ansi_line(11);
        assert!(
            prompt.contains("\x1b[0;1mTest successful, apply? \x1b[0;1;36m(Y/n)"),
            "{prompt:?}"
        );
        let first = canvas.ansi_line(13);
        assert!(first.contains("\x1b[0;1;36;100m▸"), "{first:?}");
        assert!(
            first.contains("\x1b[0;1;100mYes, apply configuration"),
            "{first:?}"
        );
        // Unselected option 1 carries the dim colour.
        let second = canvas.ansi_line(14);
        assert!(
            second.contains("\x1b[0;90mNo, discard and keep previous"),
            "{second:?}"
        );

        // Moving the selection swaps the fill to option 1, whose label has no
        // foreground colour (only the blackBright background).
        let mut moved = BrainTestState::probe_result(true, "I am ready to help.");
        apply_key(&mut moved, BrainTestKey::DownArrow);
        let canvas = render_brain_test(&req, &moved, "⠋", VERSION, COLS, ROWS);
        let first = canvas.ansi_line(13);
        assert!(!first.contains("100m"), "{first:?}");
        assert!(
            first.contains("Yes, apply configuration") && !first.contains("\x1b[0;1;100mYes"),
            "{first:?}"
        );
        let second = canvas.ansi_line(14);
        assert!(second.contains("\x1b[0;1;36;100m▸"), "{second:?}");
        assert!(
            second.contains("\x1b[0;100m No, discard and keep previous"),
            "{second:?}"
        );
    }

    #[test]
    fn the_ansi_frame_styles_the_failure_screen() {
        let req = request("batman", "native");
        let state = BrainTestState::probe_result(false, "boom");
        let canvas = render_brain_test(&req, &state, "⠋", VERSION, COLS, ROWS);
        let top = canvas.ansi_line(5);
        assert!(top.contains("\x1b[0;31m╭"), "{top:?}");
        let row = canvas.ansi_line(6);
        assert!(row.contains("\x1b[0;1;31m✗ Test failed"), "{row:?}");
        let detail = canvas.ansi_line(7);
        assert!(detail.contains("\x1b[0;33mboom"), "{detail:?}");
        let prompt = canvas.ansi_line(11);
        assert!(
            prompt.contains("\x1b[0;1;31mTest failed, retry? \x1b[0;1;36m(Y/n)"),
            "{prompt:?}"
        );
        let second = canvas.ansi_line(14);
        assert!(
            second.contains("\x1b[0;90mNo, back to Configure"),
            "{second:?}"
        );
    }
}
