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

/// One guidance block under the title (`src/tui/components/personaQuestions.tsx`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskBlock {
    /// Body prose, wrapped at the body width in the foreground colour.
    Para(String),
    /// A dim footnote paragraph.
    Dim(String),
    /// The rounded example card (`ExampleBox`): an accent label and content
    /// rows inside a rounded border, padded two columns each side.
    Example { label: String, rows: Vec<String> },
}

/// The description slot: a plain string (the legacy dim text, box margin
/// below) or composed guidance blocks (the blocks carry their own margins).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskDescription {
    Plain(String),
    Blocks(Vec<AskBlock>),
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
        AskBlock::Para(
            "This is the name your phantom will be called — in chat conversations, in the phantoms list, and on disk. Choose something memorable and easy to type."
                .to_string(),
        ),
        AskBlock::Example {
            label: "✦ Examples".to_string(),
            rows: vec!["lena · study-buddy · ops-bot".to_string()],
        },
    ])
}

/// `identityDescription(name)`: the one-line identity guidance — the sentence
/// shape, the Examples card and the "change it later" footnote.
pub fn identity_description(name: &str) -> AskDescription {
    let who = if name.is_empty() { "…" } else { name };
    AskDescription::Blocks(vec![
        AskBlock::Para(format!(
            "The defining core sentence that shapes who this phantom is. It opens every conversation as \"You are {who}, ___\" and guides how it thinks, writes, and solves problems."
        )),
        AskBlock::Example {
            label: "✦ Examples".to_string(),
            rows: vec![
                "▸ a senior software engineer who cares about correctness and testing".to_string(),
                "▸ a patient tutor who explains complex technical concepts simply".to_string(),
                "▸ a concise editor who eliminates ambiguity and wasted words".to_string(),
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
        AskBlock::Para(format!(
            "You are configuring {name} ({identity}). How should {name} write and speak?"
        )),
        AskBlock::Dim("You can change the communication tone anytime in Configure.".to_string()),
    ])
}

/// `skillsDescription(name)`: the expertise picker guidance.
pub fn skills_description(name: &str) -> AskDescription {
    AskDescription::Blocks(vec![
        AskBlock::Para(format!(
            "What should {name} be good at? These seed the expertise section in IDENTITY.md — the grounding your phantom draws upon when answering."
        )),
        AskBlock::Dim(
            "Optional — press space to toggle, ↵ to confirm. Editable anytime in IDENTITY.md."
                .to_string(),
        ),
    ])
}

/// `ownerDescription(name)`: the owner-name guidance and Examples card.
pub fn owner_description(name: &str) -> AskDescription {
    AskDescription::Blocks(vec![
        AskBlock::Para(format!(
            "What should {name} call you? This defines who the phantom serves — it greets you by name, and knows who it takes direction from."
        )),
        AskBlock::Example {
            label: "✦ Examples".to_string(),
            rows: vec!["▸ Andrew".to_string(), "▸ Kate".to_string()],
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
    rows: &[String],
) -> usize {
    // Content wraps inside the card at the widest it may be: the body width
    // minus two border columns and two columns of padding each side.
    let max_content = width.saturating_sub(6).max(1);
    let mut lines: Vec<String> = Vec::new();
    for line in std::iter::once(label).chain(rows.iter().map(String::as_str)) {
        lines.extend(wrap_text(line, max_content));
    }
    let content = lines
        .iter()
        .map(|l| markdown::text_width(l))
        .max()
        .unwrap_or(0);
    let inner = content + 4;
    let bar: String = std::iter::repeat_n('─', inner).collect();

    // `ExampleBox`: `borderStyle="round" borderColor={theme.accent}`, the
    // label `color={theme.accent} bold`, the example rows foreground.
    let border = accent_style();
    canvas.put_styled(left, y, &format!("╭{bar}╮"), border);
    y += 1;
    for (i, line) in lines.iter().enumerate() {
        let pad = " ".repeat(content.saturating_sub(markdown::text_width(line)));
        let width = markdown::text_width("│") + markdown::text_width(&format!("  {line}{pad}  "));
        canvas.put_styled(left, y, "│", border);
        let style = if i == 0 {
            accent_style().bold()
        } else {
            Style::new()
        };
        canvas.put_styled(left + 1, y, &format!("  {line}{pad}  "), style);
        canvas.put_styled(left + width, y, "│", border);
        y += 1;
    }
    canvas.put_styled(left, y, &format!("╰{bar}╯"), border);
    y + 1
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

    match &request.description {
        Some(AskDescription::Plain(text)) => {
            // A string description is `<Text color={theme.dim}>`; the block
            // form carries its own node-level colours.
            for line in wrap_text(text, width) {
                if y >= body.bottom {
                    break;
                }
                canvas.put_styled(left, y, &line, dim_style());
                y += 1;
            }
            // A plain string description carries its own bottom margin 1.
            y += 1;
        }
        Some(AskDescription::Blocks(blocks)) => {
            for block in blocks {
                match block {
                    AskBlock::Para(text) | AskBlock::Dim(text) => {
                        let style = if matches!(block, AskBlock::Dim(_)) {
                            dim_style()
                        } else {
                            Style::new()
                        };
                        for line in wrap_text(text, width) {
                            if y >= body.bottom {
                                break;
                            }
                            canvas.put_styled(left, y, &line, style);
                            y += 1;
                        }
                    }
                    AskBlock::Example { label, rows: lines } => {
                        // ExampleBox: marginTop 1, marginBottom 1.
                        y += 1;
                        if y < body.bottom {
                            y = draw_example(&mut canvas, left, y, width, label, lines);
                        }
                        y += 1;
                    }
                }
            }
        }
        None => {}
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
        // Example rows keep the foreground; the first row's label is the
        // accent-bold caption, the rest of the card is foreground.
        assert!(ansi.contains("\x1b[0;1;36m  ✦ Examples"));
        assert!(ansi.contains("▸ a senior software engineer"));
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
