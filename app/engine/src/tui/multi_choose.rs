//! Screen — the multi-select screen (`src/tui/screens/MultiChoose.tsx`), R8.
//!
//! Choose's toggle sibling: same rows and keys, plus space flips a row's
//! checkmark without moving the cursor and ↵ confirms the whole set. `esc`
//! resolves `undefined`, mirroring Choose — cancelling a picker must never
//! fall through to acting on whatever happened to be checked.

use std::collections::HashSet;

use super::canvas::Canvas;
use super::choose::ChooseOption;
use super::frame::{draw_frame, FooterKey, FrameSpec};
use super::layout::wrap_text;
use super::markdown;
use super::theme::*;

/// The question: title, options, the values checked on open and an optional
/// explanation block under the title (same contract as [`super::choose`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultiChooseRequest {
    pub title: String,
    pub options: Vec<ChooseOption>,
    /// The CURRENT selection, if any.
    pub initial: Vec<String>,
    pub description: Option<String>,
}

impl MultiChooseRequest {
    /// `checked` as the screen opens: a set over `initial`.
    pub fn initial_checked(&self) -> HashSet<String> {
        self.initial.iter().cloned().collect()
    }
}

/// The key class the screen reacts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiChooseKey {
    Escape,
    UpArrow,
    DownArrow,
    Return,
    Space,
    Other,
}

/// What a keypress asks the caller to do. `checked` is owned by the caller and
/// toggled in place by [`apply_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MultiChooseAction {
    Back,
    Cursor(usize),
    Answer(Vec<String>),
}

/// Apply one keypress exactly as `MultiChoose.tsx`'s `useStableInput` does.
///
/// `checked` is updated in place on Space. Return keeps the options' order,
/// not the toggle order — the readback matches what the user saw on screen.
pub fn apply_key(
    key: MultiChooseKey,
    cursor: usize,
    options: &[ChooseOption],
    checked: &mut HashSet<String>,
) -> Option<MultiChooseAction> {
    match key {
        MultiChooseKey::Escape => Some(MultiChooseAction::Back),
        MultiChooseKey::UpArrow => {
            let at = cursor.min(options.len().saturating_sub(1));
            Some(MultiChooseAction::Cursor(at.saturating_sub(1)))
        }
        MultiChooseKey::DownArrow => {
            let at = cursor.min(options.len().saturating_sub(1));
            let last = options.len().saturating_sub(1);
            Some(MultiChooseAction::Cursor((at + 1).min(last)))
        }
        MultiChooseKey::Return => Some(MultiChooseAction::Answer(
            options
                .iter()
                .filter(|o| checked.contains(&o.value))
                .map(|o| o.value.clone())
                .collect(),
        )),
        MultiChooseKey::Space => {
            let picked = options.get(cursor)?;
            if !checked.remove(&picked.value) {
                checked.insert(picked.value.clone());
            }
            None
        }
        MultiChooseKey::Other => None,
    }
}

const FOOTER_MOVE: FooterKey = FooterKey {
    icon: Some(BADGE_MOVE),
    key: "↑↓",
    label: "Move",
};
const FOOTER_TOGGLE: FooterKey = FooterKey {
    icon: Some(BADGE_MOVE),
    key: "space",
    label: "Toggle",
};
const FOOTER_CONTINUE: FooterKey = FooterKey {
    icon: Some(BADGE_CONTINUE),
    key: "↵",
    label: "Confirm",
};
const FOOTER_BACK: FooterKey = FooterKey {
    icon: Some(BADGE_BACK),
    key: "esc",
    label: "Back",
};

/// Render the multi-select screen into a fresh `cols` x `rows` canvas.
///
/// Mirrors `MultiChoose.tsx`: title, optional wrapped description, then
/// `marginTop 1` and the option rows — selection pointer, `[✓]`/`[ ]`
/// checkbox, label and optional dim `(hint)`.
pub fn render_multi_choose(
    request: &MultiChooseRequest,
    cursor: usize,
    checked: &HashSet<String>,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let footer = [FOOTER_MOVE, FOOTER_TOGGLE, FOOTER_CONTINUE, FOOTER_BACK];
    let spec = FrameSpec {
        title: &["configure", "choose"],
        status: None,
        footer: &footer,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    canvas.put(left, y, &request.title);
    y += 1;

    if let Some(description) = &request.description {
        for line in wrap_text(description, width) {
            if y >= body.bottom {
                break;
            }
            canvas.put(left, y, &line);
            y += 1;
        }
    }

    // marginTop 1 on the option list.
    y += 1;
    for (i, option) in request.options.iter().enumerate() {
        if y >= body.bottom {
            break;
        }
        let selected = i == cursor;
        let on = checked.contains(&option.value);
        canvas.put(left, y, if selected { GLYPH_SELECTED } else { " " });
        let mut x = left + 2;
        let box_text = if on { "[✓]" } else { "[ ]" };
        canvas.put(x, y, box_text);
        x += markdown::text_width(box_text);
        // Box marginRight 1 between the checkbox and the label.
        x += 1;
        canvas.put(x, y, &option.label);
        x += markdown::text_width(&option.label);
        if let Some(hint) = &option.hint {
            let text = format!(" ({hint})");
            canvas.put(x, y, &text);
        }
        y += 1;
    }

    canvas
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERSION: &str = "0.1.0-dev";

    fn options() -> Vec<ChooseOption> {
        vec![
            ChooseOption {
                value: "engineering".to_string(),
                label: "Engineering".to_string(),
                hint: None,
            },
            ChooseOption {
                value: "writing".to_string(),
                label: "Writing".to_string(),
                hint: Some("docs and prose".to_string()),
            },
            ChooseOption {
                value: "research".to_string(),
                label: "Research".to_string(),
                hint: None,
            },
        ]
    }

    fn request(initial: &[&str]) -> MultiChooseRequest {
        MultiChooseRequest {
            title: "What should alice be good at?".to_string(),
            options: options(),
            initial: initial.iter().map(|s| s.to_string()).collect(),
            description: Some("Seed the expertise section in IDENTITY.md.".to_string()),
        }
    }

    #[test]
    fn renders_pointers_checkboxes_and_hints() {
        let req = request(&["writing"]);
        let checked = req.initial_checked();
        let canvas = render_multi_choose(&req, 1, &checked, VERSION, 100, 40);
        let frame: Vec<String> = (0..40).map(|y| canvas.line(y)).collect();
        let title_row = frame
            .iter()
            .position(|l| l.contains("phantombot v"))
            .unwrap();
        let body_start = title_row + 2;
        assert_eq!(frame[body_start], " What should alice be good at?");
        assert_eq!(
            frame[body_start + 1],
            " Seed the expertise section in IDENTITY.md."
        );
        // marginTop 1 then the three rows.
        assert_eq!(frame[body_start + 2].trim_end(), "");
        assert_eq!(frame[body_start + 3].trim_end(), "   [ ] Engineering");
        assert_eq!(
            frame[body_start + 4].trim_end(),
            " ▸ [✓] Writing (docs and prose)"
        );
        assert_eq!(frame[body_start + 5].trim_end(), "   [ ] Research");
        // Footer matches the Ink frame: Move, Toggle, Confirm, Back.
        assert_eq!(
            frame[38],
            " ⇅ ↑↓ Move ⇅ space Toggle → ↵ Confirm ← esc Back"
        );
    }

    #[test]
    fn space_toggles_without_moving_the_cursor() {
        let mut checked = HashSet::new();
        let opts = options();
        assert_eq!(
            apply_key(MultiChooseKey::Space, 0, &opts, &mut checked),
            None
        );
        assert!(checked.contains("engineering"));
        assert_eq!(
            apply_key(MultiChooseKey::Space, 0, &opts, &mut checked),
            None
        );
        assert!(!checked.contains("engineering"));
        // Out-of-range cursor: nothing to toggle.
        assert_eq!(
            apply_key(MultiChooseKey::Space, 9, &opts, &mut checked),
            None
        );
        assert!(checked.is_empty());
    }

    #[test]
    fn return_keeps_option_order_not_toggle_order() {
        let mut checked = HashSet::new();
        let opts = options();
        apply_key(MultiChooseKey::Space, 2, &opts, &mut checked);
        apply_key(MultiChooseKey::Space, 0, &opts, &mut checked);
        assert_eq!(
            apply_key(MultiChooseKey::Return, 2, &opts, &mut checked),
            Some(MultiChooseAction::Answer(vec![
                "engineering".to_string(),
                "research".to_string(),
            ]))
        );
    }

    #[test]
    fn arrows_clamp_and_escape_backs_out() {
        let mut checked = HashSet::new();
        let opts = options();
        assert_eq!(
            apply_key(MultiChooseKey::Escape, 1, &opts, &mut checked),
            Some(MultiChooseAction::Back)
        );
        assert_eq!(
            apply_key(MultiChooseKey::UpArrow, 0, &opts, &mut checked),
            Some(MultiChooseAction::Cursor(0))
        );
        assert_eq!(
            apply_key(MultiChooseKey::UpArrow, 2, &opts, &mut checked),
            Some(MultiChooseAction::Cursor(1))
        );
        assert_eq!(
            apply_key(MultiChooseKey::DownArrow, 2, &opts, &mut checked),
            Some(MultiChooseAction::Cursor(2))
        );
        assert_eq!(
            apply_key(MultiChooseKey::DownArrow, 1, &opts, &mut checked),
            Some(MultiChooseAction::Cursor(2))
        );
        assert_eq!(
            apply_key(MultiChooseKey::Other, 1, &opts, &mut checked),
            None
        );
    }

    #[test]
    fn empty_options_answer_nothing_and_cannot_toggle() {
        let mut checked = HashSet::new();
        assert_eq!(
            apply_key(MultiChooseKey::Return, 0, &[], &mut checked),
            Some(MultiChooseAction::Answer(vec![]))
        );
        assert_eq!(apply_key(MultiChooseKey::Space, 0, &[], &mut checked), None);
        assert!(checked.is_empty());
        let req = MultiChooseRequest {
            title: "Empty".to_string(),
            options: vec![],
            initial: vec![],
            description: None,
        };
        let canvas = render_multi_choose(&req, 0, &checked, VERSION, 100, 40);
        assert!(canvas.line(2).contains("Empty"));
    }

    #[test]
    fn wide_labels_advance_the_hint_by_columns() {
        let req = MultiChooseRequest {
            title: "Pick".to_string(),
            description: None,
            options: vec![ChooseOption {
                value: "jp".to_string(),
                label: "日本語".to_string(),
                hint: Some("hint".to_string()),
            }],
            initial: vec![],
        };
        let canvas = render_multi_choose(&req, 0, &HashSet::new(), VERSION, 100, 40);
        assert_eq!(canvas.line(4).trim_end(), " ▸ [ ] 日本語    (hint)");
    }
}
