//! Screen — the confirmation (`src/tui/screens/Confirm.tsx`), R8.
//!
//! Every state-changing setting funnels through this screen instead of a
//! `@clack` panel: it states the consequence first (summary, wrapped detail,
//! the restart/long-running notes) and answers with the app's own keys —
//! `↵` continues, `esc` is the same answer as No.
//!
//! `danger` starts the cursor on No, and `confirmName` is the loudest consent
//! there is: the exact name typed by hand, which also suppresses the `y`
//! shortcut. The golden `app/tui-frames/remove-confirm.txt` (100x40) is the
//! contract.

use super::canvas::{Canvas, Color, Style};
use super::frame::{draw_frame, FooterKey, FrameSpec};
use super::layout::wrap_text;
use super::markdown;
use super::theme::*;

/// The longest prefix of `s` whose UTF-16 length is at most `units` — JS
/// `s.slice(0, units)`. A surrogate pair is never split: Rust strings hold no
/// lone surrogates, so a cut that would land mid-pair drops the whole char.
fn take_utf16(s: &str, units: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for c in s.chars() {
        let w = c.len_utf16();
        if used + w > units {
            break;
        }
        out.push(c);
        used += w;
    }
    out
}

/// What a confirm is ABOUT to do, stated on the screen (`Consequence` in
/// `src/tui/actions.ts`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Consequence {
    pub summary: Option<String>,
    pub detail: Option<String>,
    pub long_running: bool,
    pub restarts: bool,
}

/// The question: title, consequence, and the two consent strengtheners.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfirmRequest {
    pub title: String,
    pub consequence: Consequence,
    /// Starts the cursor on No and marks the header `irreversible`.
    pub danger: bool,
    /// When set, Yes stays inert until this exact string is typed.
    pub confirm_name: Option<String>,
}

impl ConfirmRequest {
    /// The cursor's starting row: danger starts on No.
    pub fn initial_index(&self) -> usize {
        if self.danger {
            1
        } else {
            0
        }
    }
}

/// The choices, in order; the value is the answer a confirm carries.
pub const CHOICES: [(&str, bool); 2] = [("Yes, apply it", true), ("No, leave it as it is", false)];

/// The screen's live state: cursor row and the typed confirmation text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfirmState {
    pub index: usize,
    pub typed: String,
}

impl ConfirmState {
    pub fn for_request(request: &ConfirmRequest) -> Self {
        ConfirmState {
            index: request.initial_index(),
            typed: String::new(),
        }
    }

    /// The name gate: no `confirmName`, or the typed text matches exactly.
    pub fn confirmed(&self, request: &ConfirmRequest) -> bool {
        match &request.confirm_name {
            None => true,
            Some(name) => &self.typed == name,
        }
    }
}

/// `useInput` key class for this screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmKey {
    Escape,
    UpArrow,
    DownArrow,
    LeftArrow,
    RightArrow,
    Return,
    Delete,
    /// A printable character with no ctrl/meta modifier.
    Char(char),
    Other,
}

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmAction {
    Answer(bool),
    /// Move the cursor to this row (the screen owns `state.index`).
    Cursor(usize),
    /// The typed confirmation text changed; nothing for the caller to do.
    Typed,
}

/// Apply one keypress exactly as `Confirm.tsx`'s `useInput` does, mutating
/// `state` in place. Returns `None` when the key does nothing (an unmet name
/// gate swallowing Enter, or an ignored character).
pub fn apply_key(
    state: &mut ConfirmState,
    request: &ConfirmRequest,
    key: ConfirmKey,
) -> Option<ConfirmAction> {
    if key == ConfirmKey::Escape {
        return Some(ConfirmAction::Answer(false));
    }
    if key == ConfirmKey::UpArrow || key == ConfirmKey::LeftArrow {
        state.index = 0;
        return Some(ConfirmAction::Cursor(0));
    }
    if key == ConfirmKey::DownArrow || key == ConfirmKey::RightArrow {
        state.index = 1;
        return Some(ConfirmAction::Cursor(1));
    }
    // With a typed-name gate, printable keys go INTO the name — `y` can no
    // longer shortcut, or a persona called "yes" could be accepted by accident.
    if request.confirm_name.is_some() {
        match key {
            ConfirmKey::Delete => {
                state.typed.pop();
                return Some(ConfirmAction::Typed);
            }
            ConfirmKey::Char(c) if c >= ' ' => {
                state.typed.push(c);
                let clamped: String = take_utf16(&state.typed, 64);
                state.typed = clamped;
                return Some(ConfirmAction::Typed);
            }
            _ => {}
        }
    }
    match key {
        ConfirmKey::Char('y') | ConfirmKey::Char('Y') if request.confirm_name.is_none() => {
            return Some(ConfirmAction::Answer(true));
        }
        ConfirmKey::Char('n') | ConfirmKey::Char('N') => {
            return Some(ConfirmAction::Answer(false));
        }
        ConfirmKey::Return => {
            let value = CHOICES[state.index.min(1)].1;
            // Yes with an unmet name gate is inert.
            if value && !state.confirmed(request) {
                return None;
            }
            return Some(ConfirmAction::Answer(value));
        }
        _ => {}
    }
    None
}

const FOOTER: [FooterKey; 3] = [
    FooterKey {
        icon: Some(BADGE_MOVE),
        key: "↑↓",
        label: "Select",
    },
    FooterKey {
        icon: Some(BADGE_CONTINUE),
        key: "↵",
        label: "Continue",
    },
    FooterKey {
        icon: Some(BADGE_BACK),
        key: "esc",
        label: "Back",
    },
];

/// Render the confirmation into a fresh `cols` x `rows` canvas.
///
/// Mirrors `Confirm.tsx`: bold title, `marginTop 1` summary, `marginTop 1`
/// dim detail wrapped at the body width, the restart/long-running notes, the
/// typed-name gate line and the two choices with the selection pointer.
pub fn render_confirm(
    request: &ConfirmRequest,
    state: &ConfirmState,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let spec = FrameSpec {
        title: &["confirm"],
        status: request.danger.then(|| "irreversible".to_string()),
        status_color: None,
        footer: &FOOTER,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    // `<Text bold color={danger ? theme.warn : undefined}>{title}</Text>`
    let title_style = if request.danger {
        warn_style().bold()
    } else {
        Style::new().bold()
    };
    canvas.put_styled(left, y, &request.title, title_style);
    y += 1;

    if let Some(summary) = &request.consequence.summary {
        // marginTop 1
        y += 1;
        canvas.put_styled(left, y, summary, accent_style());
        y += 1;
    }

    if let Some(detail) = &request.consequence.detail {
        // marginTop 1
        y += 1;
        for line in wrap_text(detail, width) {
            if y >= body.bottom {
                break;
            }
            canvas.put_styled(left, y, &line, dim_style());
            y += 1;
        }
    }

    // notes: restarts first, then longRunning — each its own row, no margin.
    if request.consequence.restarts {
        if y < body.bottom {
            canvas.put_styled(
                left,
                y,
                "The service restarts as part of this.",
                dim_style(),
            );
        }
        y += 1;
    }
    if request.consequence.long_running {
        if y < body.bottom {
            canvas.put_styled(
                left,
                y,
                "This takes a while; progress is shown as it runs.",
                dim_style(),
            );
        }
        y += 1;
    }

    if let Some(name) = &request.confirm_name {
        // marginTop 1
        y += 1;
        if y < body.bottom {
            // `<Text color={theme.warn}>type </Text><Text bold color={theme.warn}>{name}</Text>`
            // `<Text color={theme.warn}> to confirm: </Text><Text bold>{typed}</Text>`
            // `<Text bold color={confirmed ? theme.ok : theme.accent}>▌</Text>`
            let confirmed = state.confirmed(request);
            let warn = warn_style();
            let mut x = left;
            canvas.put_styled(x, y, "type ", warn);
            x += markdown::text_width("type ");
            canvas.put_styled(x, y, name, warn.bold());
            x += markdown::text_width(name);
            canvas.put_styled(x, y, " to confirm: ", warn);
            x += markdown::text_width(" to confirm: ");
            canvas.put_styled(x, y, &state.typed, Style::new().bold());
            x += markdown::text_width(&state.typed);
            let caret = if confirmed {
                ok_style().bold()
            } else {
                accent_style().bold()
            };
            canvas.put_styled(x, y, "▌", caret);
        }
        y += 1;
    }

    // marginTop 1 before the choices.
    y += 1;
    let at = state.index.min(1);
    for (i, (label, _)) in CHOICES.iter().enumerate() {
        if y >= body.bottom {
            break;
        }
        let selected = i == at;
        canvas.put_styled(
            left,
            y,
            if selected { GLYPH_SELECTED } else { " " },
            selectable_pointer_style(selected),
        );
        canvas.put_styled(left + 2, y, label, row_label_style(selected));
        if selected {
            // `Selectable` fills the whole row box — pointer, its margin, the
            // label and the box's paddingRight — with `blackBright`.
            canvas.paint_bg(left, y, markdown::text_width(label) + 3, Color::BlackBright);
        }
        y += 1;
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

    /// `describePersonaRemoval("bob", false)` from `src/tui/actions.ts`.
    fn remove_bob_request() -> ConfirmRequest {
        ConfirmRequest {
            title: "Remove bob from this host?".to_string(),
            danger: true,
            confirm_name: Some("bob".to_string()),
            consequence: Consequence {
                summary: Some(
                    "bob's directory moves to personas-archive/; its engine auth is cleared"
                        .to_string(),
                ),
                detail: Some(
                    "The phantom goes quiet on this host: its persona directory is archived \
(timestamped, restorable later via persona --import), its per-persona engine credential \
store (pi-native/personas/bob) is removed so a persona re-created under this name starts clean\
, and the daemon restarts without it. Its channels and heartbeat timers stop with it."
                        .to_string(),
                ),
                long_running: false,
                restarts: true,
            },
        }
    }

    #[test]
    fn remove_confirm_frame_matches_the_ink_golden() {
        let req = remove_bob_request();
        let state = ConfirmState::for_request(&req);
        let canvas = render_confirm(&req, &state, VERSION, 100, 40);
        let want: Vec<String> = golden("remove-confirm")
            .into_iter()
            .map(|l| l.replace("<VERSION>", VERSION))
            .collect();
        for y in 0..40 {
            assert_eq!(
                canvas.line(y),
                want.get(y).cloned().unwrap_or_default(),
                "row {y} differs from the recorded remove-confirm frame"
            );
        }
    }

    #[test]
    fn the_ansi_frame_styles_the_danger_confirm() {
        let req = remove_bob_request();
        let state = ConfirmState::for_request(&req);
        let canvas = render_confirm(&req, &state, VERSION, 100, 40);
        let ansi = canvas.ansi_screen();
        // `<Text bold color={danger ? theme.warn : undefined}>` title.
        assert!(ansi.contains("\x1b[0;1;33mRemove bob from this host?"));
        // Summary in `theme.accent`, detail and notes in `theme.dim`.
        assert!(ansi.contains("\x1b[0;36mbob's directory moves"));
        assert!(ansi.contains("\x1b[0;90mThe phantom goes quiet"));
        assert!(ansi.contains("\x1b[0;90mThe service restarts as part of this."));
        // The selected "No" row: accent bold pointer on the `Selectable`
        // blackBright fill, label bold whiteBright; "Yes" is plain white.
        let no = canvas.ansi_line(15);
        assert!(no.contains("\x1b[0;1;36;100m▸"));
        assert!(no.contains("\x1b[0;1;97;100mNo, leave it as it is"));
        assert!(canvas.ansi_line(14).contains("\x1b[0;37mYes, apply it"));
        // No escape ever changes a character the golden holds.
        for y in 0..40 {
            assert_eq!(
                crate::tui::canvas::strip_ansi(&canvas.ansi_line(y)).trim_end(),
                canvas.line(y),
                "row {y} changed text under the ANSI frame"
            );
        }
    }

    #[test]
    fn the_typed_gate_line_is_warn_with_a_bold_caret_that_turns_ok() {
        let req = remove_bob_request();
        let mut state = ConfirmState::for_request(&req);
        for c in "bob".chars() {
            apply_key(&mut state, &req, ConfirmKey::Char(c));
        }
        let row = render_confirm(&req, &state, VERSION, 100, 40);
        let row = row.ansi_line(12);
        assert!(row.contains("\x1b[0;33mtype \x1b[0;1;33mbob\x1b[0;33m to confirm: \x1b[0;1mbob"));
        assert!(row.starts_with(" \x1b[0;33mtype"));
        // The gate is met, so the caret is `theme.ok` green.
        assert!(row.ends_with("\x1b[0;1;32m▌\x1b[0m"));
    }

    #[test]
    fn danger_starts_on_no_and_plain_starts_on_yes() {
        let req = remove_bob_request();
        assert_eq!(ConfirmState::for_request(&req).index, 1);
        let mut plain = req.clone();
        plain.danger = false;
        assert_eq!(ConfirmState::for_request(&plain).index, 0);
        let canvas = render_confirm(&req, &ConfirmState::for_request(&req), VERSION, 100, 40);
        assert_eq!(canvas.line(14), "   Yes, apply it");
        assert_eq!(canvas.line(15), " ▸ No, leave it as it is");
    }

    #[test]
    fn typed_name_renders_and_gates_yes() {
        let req = remove_bob_request();
        let mut state = ConfirmState::for_request(&req);
        assert!(!state.confirmed(&req));
        // y is swallowed into the name while the gate is set.
        assert_eq!(
            apply_key(&mut state, &req, ConfirmKey::Char('y')),
            Some(ConfirmAction::Typed)
        );
        assert_eq!(state.typed, "y");
        // Moving to Yes and pressing Enter is inert until the name matches.
        apply_key(&mut state, &req, ConfirmKey::UpArrow);
        assert_eq!(state.index, 0);
        assert_eq!(apply_key(&mut state, &req, ConfirmKey::Return), None);
        // Delete backspaces; typing the exact name unlocks Yes.
        apply_key(&mut state, &req, ConfirmKey::Delete);
        assert_eq!(state.typed, "");
        for c in "bob".chars() {
            apply_key(&mut state, &req, ConfirmKey::Char(c));
        }
        assert!(state.confirmed(&req));
        let canvas = render_confirm(&req, &state, VERSION, 100, 40);
        assert_eq!(canvas.line(12), " type bob to confirm: bob▌");
        assert_eq!(
            apply_key(&mut state, &req, ConfirmKey::Return),
            Some(ConfirmAction::Answer(true))
        );
    }

    #[test]
    fn escape_and_n_decline_and_y_accepts_without_a_name_gate() {
        let req = ConfirmRequest {
            title: "Set alice as the default phantom?".to_string(),
            consequence: Consequence::default(),
            danger: false,
            confirm_name: None,
        };
        let mut state = ConfirmState::for_request(&req);
        assert_eq!(
            apply_key(&mut state, &req, ConfirmKey::Escape),
            Some(ConfirmAction::Answer(false))
        );
        assert_eq!(
            apply_key(&mut state, &req, ConfirmKey::Char('n')),
            Some(ConfirmAction::Answer(false))
        );
        assert_eq!(
            apply_key(&mut state, &req, ConfirmKey::Char('y')),
            Some(ConfirmAction::Answer(true))
        );
        // The gate-free screen draws no typed-name line.
        let canvas = render_confirm(&req, &state, VERSION, 100, 40);
        let rows: Vec<String> = (0..40).map(|y| canvas.line(y)).collect();
        assert!(!rows.iter().any(|r| r.contains("to confirm")));
    }

    #[test]
    fn typed_name_is_clamped_to_64_characters() {
        let req = remove_bob_request();
        let mut state = ConfirmState::for_request(&req);
        for _ in 0..80 {
            apply_key(&mut state, &req, ConfirmKey::Char('a'));
        }
        assert_eq!(state.typed.chars().count(), 64);
    }

    #[test]
    fn arrow_keys_pin_the_cursor_to_the_two_choices() {
        let req = remove_bob_request();
        let mut state = ConfirmState::for_request(&req);
        assert_eq!(
            apply_key(&mut state, &req, ConfirmKey::LeftArrow),
            Some(ConfirmAction::Cursor(0))
        );
        assert_eq!(state.index, 0);
        assert_eq!(
            apply_key(&mut state, &req, ConfirmKey::RightArrow),
            Some(ConfirmAction::Cursor(1))
        );
        assert_eq!(state.index, 1);
        assert_eq!(
            apply_key(&mut state, &req, ConfirmKey::DownArrow),
            Some(ConfirmAction::Cursor(1))
        );
    }

    #[test]
    fn typed_name_clamp_counts_utf16_units() {
        let emoji = "\u{1F600}";
        let s = format!("{}{}", "a".repeat(63), emoji);
        assert_eq!(take_utf16(&s, 64), "a".repeat(63));
        let s2 = format!("{}{}", "a".repeat(64), emoji);
        assert_eq!(take_utf16(&s2, 64), "a".repeat(64));
        assert_eq!(take_utf16(emoji, 2), emoji);
        assert_eq!(take_utf16(emoji, 1), "");
    }
}
