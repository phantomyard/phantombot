//! Screen 4 — the vault (`src/tui/screens/Keys.tsx`), R8.
//!
//! Lists secret NAMES, never values: whether each is set and what uses it.
//! The `used by` column is the point of the screen: it turns "a list of
//! strings" into "which of your configured things is missing its credential",
//! so a configured-but-absent credential is a warning row rather than
//! silence. Setting a value (the masked prompt) is the caller's job; `↵`
//! asks for [`KeysAction::Set`] with the row's name and `x` for
//! [`KeysAction::Unset`].
//!
//! No frame in `app/tui-frames/` covers this screen: the recorded fixture has
//! no vault and no channels. The layout is ink-verified from the same fixture
//! shape instead (rows, columns, the wrapped warning block and the footer).

use std::cmp::Ordering;
use std::collections::HashMap;

use super::canvas::{Canvas, Style};
use super::frame::{draw_frame, FooterKey, FrameSpec};
use super::layout::{put_cell_styled, resolve_row, truncate};
use super::theme::*;

/// One native harness chain entry whose instance reads its own vault key
/// (`PHANTOMBOT_PI_API_KEY_PI_PRIMARY` / `_PI_FALLBACK`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeKey {
    pub id: String,
    pub name: String,
}

/// `PersonaSnapshot` fields the vault screen reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeysSnapshot {
    pub name: String,
    /// Configured channel names (`channelsFor`: "telegram", …).
    pub channels: Vec<String>,
    /// `nativeKeys`: every NATIVE chain entry, resolved to its instance key.
    pub native_keys: Vec<NativeKey>,
    /// `persona.memory.embedding?.provider`.
    pub embedding_provider: Option<String>,
    /// `persona.voiceProvider`.
    pub voice_provider: Option<String>,
    /// `persona.voiceKeyEnv` — the voice provider's key env override.
    pub voice_key_env: Option<String>,
    /// `persona.secretNames` — names stored in the vault (never values).
    pub secret_names: Vec<String>,
}

/// One credential a configured feature needs, and what needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedSecret {
    pub name: String,
    pub used_by: String,
}

/// One row of the vault table: stored OR expected, with its usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRow {
    pub name: String,
    pub set: bool,
    pub used_by: String,
}

/// The screen state: the cursor over [`key_rows`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeysState {
    pub cursor: i64,
}

/// The key class this screen's `useInput` reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeysKey {
    Escape,
    LeftArrow,
    UpArrow,
    DownArrow,
    Return,
    /// A printable chunk (Ink's `char` argument).
    Char(String),
    Other,
}

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeysAction {
    Back,
    Set(String),
    Unset(String),
}

/// Which secret does each configured thing need?
///
/// A REQUIRED but absent credential becomes a warning row rather than
/// silence. Every NATIVE chain entry is resolved through its instance type:
/// a native→native chain is stored as `pi-primary` / `pi-fallback`, each
/// reading its own key (`PHANTOMBOT_PI_API_KEY_PI_PRIMARY` / `_PI_FALLBACK`).
/// The embedded engine reads it from the vault per turn, so a missing one
/// needs a row to restore.
pub fn expected_secrets(persona: &KeysSnapshot) -> Vec<ExpectedSecret> {
    let mut out: Vec<ExpectedSecret> = Vec::new();
    if persona.channels.iter().any(|c| c == "telegram") {
        out.push(ExpectedSecret {
            name: "TELEGRAM_BOT_TOKEN".to_string(),
            used_by: "channel: telegram".to_string(),
        });
    }
    let mut seen: Vec<&str> = Vec::new();
    for key in &persona.native_keys {
        if seen.contains(&key.name.as_str()) {
            continue;
        }
        seen.push(&key.name);
        out.push(ExpectedSecret {
            name: key.name.clone(),
            used_by: if key.id == "native" {
                "harness: native".to_string()
            } else {
                format!("harness: {} (native)", key.id)
            },
        });
    }
    match persona.embedding_provider.as_deref() {
        Some("gemini") => out.push(ExpectedSecret {
            name: "GEMINI_API_KEY".to_string(),
            used_by: "embeddings".to_string(),
        }),
        Some("openai-compatible") => out.push(ExpectedSecret {
            name: "OPENAI_API_KEY".to_string(),
            used_by: "embeddings".to_string(),
        }),
        _ => {}
    }
    match persona.voice_provider.as_deref() {
        Some("elevenlabs") => out.push(ExpectedSecret {
            name: "ELEVENLABS_API_KEY".to_string(),
            used_by: "voice".to_string(),
        }),
        Some("openai-compatible") => out.push(ExpectedSecret {
            name: persona
                .voice_key_env
                .clone()
                .unwrap_or_else(|| "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY".to_string()),
            used_by: "voice".to_string(),
        }),
        _ => {}
    }
    out
}

/// Merge what is stored with what is expected, so gaps are visible. Sorted by
/// name the way the JS `localeCompare` orders env-var names.
pub fn key_rows(persona: &KeysSnapshot) -> Vec<KeyRow> {
    let mut by_name: HashMap<String, KeyRow> = HashMap::new();
    for name in &persona.secret_names {
        by_name.insert(
            name.clone(),
            KeyRow {
                name: name.clone(),
                set: true,
                used_by: String::new(),
            },
        );
    }
    for expected in expected_secrets(persona) {
        match by_name.get_mut(&expected.name) {
            Some(existing) => existing.used_by = expected.used_by,
            None => {
                by_name.insert(
                    expected.name.clone(),
                    KeyRow {
                        name: expected.name,
                        set: false,
                        used_by: expected.used_by,
                    },
                );
            }
        }
    }
    let mut rows: Vec<KeyRow> = by_name.into_values().collect();
    rows.sort_by(|a, b| locale_cmp(&a.name, &b.name));
    rows
}

/// Node's `localeCompare` over the characters a vault name uses (ICU root
/// order: underscore, dash, dot, digits, then letters case-insensitively,
/// with a lowercase character before its uppercase twin when the primary
/// comparison ties). Anything else falls back to its code point.
fn locale_cmp(a: &str, b: &str) -> Ordering {
    let left: Vec<char> = a.chars().collect();
    let right: Vec<char> = b.chars().collect();
    for (x, y) in left.iter().zip(right.iter()) {
        let order = locale_primary(*x).cmp(&locale_primary(*y));
        if order != Ordering::Equal {
            return order;
        }
    }
    if left.len() != right.len() {
        return left.len().cmp(&right.len());
    }
    for (x, y) in left.iter().zip(right.iter()) {
        let order = locale_case(*x).cmp(&locale_case(*y));
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

fn locale_primary(c: char) -> u32 {
    match c {
        '_' => 0,
        '-' => 1,
        '.' => 2,
        '0'..='9' => 3 + (c as u32 - '0' as u32),
        'a'..='z' => 13 + (c as u32 - 'a' as u32),
        'A'..='Z' => 13 + (c as u32 - 'A' as u32),
        _ => 1000 + c as u32,
    }
}

fn locale_case(c: char) -> u8 {
    if c.is_ascii_uppercase() {
        1
    } else {
        0
    }
}

fn row_at(rows: &[KeyRow], cursor: i64) -> Option<&KeyRow> {
    if cursor < 0 {
        return None;
    }
    rows.get(cursor as usize)
}

/// Apply one keypress exactly as `Keys.tsx`'s `useInput` does.
pub fn apply_key(state: &mut KeysState, rows: &[KeyRow], key: KeysKey) -> Option<KeysAction> {
    match key {
        KeysKey::Escape | KeysKey::LeftArrow => Some(KeysAction::Back),
        KeysKey::UpArrow => {
            state.cursor = (state.cursor - 1).max(0);
            None
        }
        KeysKey::DownArrow => {
            // `Math.min(rows.length - 1, c + 1)` — on an empty table a down
            // press lands on -1, as in the TS screen.
            state.cursor = (rows.len() as i64 - 1).min(state.cursor + 1);
            None
        }
        KeysKey::Return => row_at(rows, state.cursor).map(|r| KeysAction::Set(r.name.clone())),
        KeysKey::Char(text) if text == "x" => {
            row_at(rows, state.cursor).map(|r| KeysAction::Unset(r.name.clone()))
        }
        KeysKey::Char(_) | KeysKey::Other => None,
    }
}

const FOOTER_SET: FooterKey = FooterKey {
    icon: Some(BADGE_EDIT),
    key: "↵",
    label: "Set",
};
const FOOTER_UNSET: FooterKey = FooterKey {
    icon: Some(BADGE_UNSET),
    key: "x",
    label: "Unset",
};
const FOOTER_BACK: FooterKey = FooterKey {
    icon: Some(BADGE_BACK),
    key: "esc",
    label: "Back",
};

/// The three column shares of the vault table, in order: name, set, used by.
const COLUMN_PCTS: [f64; 2] = [0.46, 0.14];

fn columns(inner: f64) -> Vec<super::layout::Slot> {
    // name 46%, set 14%, used by takes the rest (flexGrow 1).
    let rest = (inner - inner * COLUMN_PCTS[0] - inner * COLUMN_PCTS[1]).max(0.0);
    let bases = [inner * COLUMN_PCTS[0], inner * COLUMN_PCTS[1], rest];
    resolve_row(inner, &bases, false)
}

/// Render the vault screen into a fresh `cols` x `rows` canvas.
pub fn render_keys(
    persona: &KeysSnapshot,
    state: &KeysState,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let key_rows = key_rows(persona);
    let missing: Vec<&str> = key_rows
        .iter()
        .filter(|r| !r.set)
        .map(|r| r.name.as_str())
        .collect();

    let footer = [FOOTER_SET, FOOTER_UNSET, FOOTER_BACK];
    let spec = FrameSpec {
        title: &["phantombot", &persona.name, "vault"],
        status: None,
        status_color: None,
        footer: &footer,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    // Header row: name 46% | set 14% | used by (flexGrow 1), all `theme.dim`.
    let head = columns(width as f64);
    put_cell_styled(&mut canvas, left, y, head[0], "name", dim_style());
    put_cell_styled(&mut canvas, left, y, head[1], "set", dim_style());
    put_cell_styled(&mut canvas, left, y, head[2], "used by", dim_style());
    y += 1;

    // Rows: a Selectable row is [glyph + margin][content], and the content's
    // percentage columns resolve against the remaining width without shrink.
    let inner = width.saturating_sub(2);
    let row_cols = columns(inner as f64);
    for (i, row) in key_rows.iter().enumerate() {
        if y >= body.bottom {
            break;
        }
        let selected = state.cursor == i as i64;
        canvas.put_styled(
            left,
            y,
            if selected { GLYPH_SELECTED } else { " " },
            selectable_pointer_style(selected),
        );
        // `bold={selected} color={selected ? "whiteBright" : undefined}` —
        // an unselected name carries NO fg colour, so it renders in the
        // terminal's default colour (`row_label_style(false)` would write
        // `white`, which is only right for Choose/Confirm/SearchList).
        let name_style = if selected {
            row_label_style(true)
        } else {
            Style::new()
        };
        put_cell_styled(&mut canvas, left + 2, y, row_cols[0], &row.name, name_style);
        // `color={row.set ? theme.ok : theme.warn}`.
        put_cell_styled(
            &mut canvas,
            left + 2,
            y,
            row_cols[1],
            if row.set { GLYPH_OK } else { GLYPH_BAD },
            if row.set { ok_style() } else { warn_style() },
        );
        put_cell_styled(
            &mut canvas,
            left + 2,
            y,
            row_cols[2],
            &row.used_by,
            dim_style(),
        );
        // Selectable's fill spans the full row (`fullWidth`) UNDER the text
        // it already styled.
        if selected {
            canvas.paint_bg(left, y, width, COLOR_ROW);
        }
        y += 1;
    }

    if !missing.is_empty() {
        y += 1; // marginTop 1
        let text = format!(
            "{GLYPH_WARN}  {} — configured but not set. That feature will be skipped.",
            missing.join(", ")
        );
        for line in wrap_ink_text(&text, width) {
            if y >= body.bottom {
                break;
            }
            canvas.put_styled(left, y, &truncate(&line, width), warn_style());
            y += 1;
        }
    }

    y += 1; // marginTop 1
    if y < body.bottom {
        canvas.put_styled(
            left,
            y,
            &truncate(
                "Values are never displayed. Setting one prompts in a masked field.",
                width,
            ),
            dim_style(),
        );
    }

    canvas
}

/// Column width of a glyph the way wrap-ansi measures text (`string-width`
/// 7.2.0): the symbol glyphs that render double-width in a terminal take two
/// cells (`⚠ ⚙ ↕ ▶ ✖ ✉`), everything else the TUI prints takes one.
///
/// Local copy of the parked `layout::wrap_ink_text` helper stack; move to
/// `layout` once the shared layout changes land (#954).
fn symbol_width(c: char) -> usize {
    match c {
        '⚠' | '⚙' | '↕' | '▶' | '✖' | '✉' => 2,
        _ => 1,
    }
}

/// Visible column width of `text` under [`symbol_width`].
fn column_width(text: &str) -> usize {
    text.chars().map(symbol_width).sum()
}

/// Break a word that does not fit on a row, character by character
/// (`wrapWord` in wrap-ansi).
fn wrap_long_word(rows: &mut Vec<String>, word: &str, columns: usize) {
    let chars: Vec<char> = word.chars().collect();
    let mut visible = rows.last().map(|r| column_width(r)).unwrap_or(0);
    for (index, &character) in chars.iter().enumerate() {
        let width = symbol_width(character);
        if visible + width <= columns {
            if let Some(last) = rows.last_mut() {
                last.push(character);
            }
        } else {
            rows.push(character.to_string());
            visible = 0;
        }
        visible += width;
        if visible == columns && index < chars.len() - 1 {
            rows.push(String::new());
            visible = 0;
        }
    }
}

/// wrap-ansi in Ink's `<Text>` configuration: `trim: false, hard: true`.
///
/// Words are split on single spaces and rejoined greedily; because trimming is
/// off, a row that already fills the width (`rowWidth >= columns`) starts the
/// next row with a space, and a row that overflows carries the break space as
/// a trailing space instead. Plain text only (no ANSI escapes).
fn wrap_ansi_hard(text: &str, columns: usize) -> Vec<String> {
    let columns = columns.max(1);
    let mut rows: Vec<String> = vec![String::new()];
    for (index, word) in text.split(' ').enumerate() {
        let mut row_width = rows.last().map(|r| column_width(r)).unwrap_or(0);
        if index != 0 {
            if row_width >= columns {
                rows.push(String::new());
                row_width = 0;
            }
            if let Some(last) = rows.last_mut() {
                last.push(' ');
            }
            row_width += 1;
        }
        let word_width = column_width(word);
        if word_width > columns {
            wrap_long_word(&mut rows, word, columns);
            continue;
        }
        if row_width + word_width > columns && row_width > 0 && word_width > 0 {
            rows.push(String::new());
        }
        if let Some(last) = rows.last_mut() {
            last.push_str(word);
        }
    }
    rows
}

/// Wrap `text` the way Ink renders a wrapped `<Text>` node.
///
/// Ink wraps twice: the Yoga measure pass wraps at the container width and
/// reports the widest line measured with string-width 8 (where every symbol
/// in [`symbol_width`] is ONE column), then the render pass re-wraps the
/// original text at that measured width.
fn wrap_ink_text(text: &str, width: usize) -> Vec<String> {
    let first = wrap_ansi_hard(text, width);
    let measured = first
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0)
        .max(1);
    wrap_ansi_hard(text, measured)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERSION: &str = "0.1.0-dev";

    fn alice() -> KeysSnapshot {
        KeysSnapshot {
            name: "alice".to_string(),
            channels: vec!["telegram".to_string()],
            native_keys: vec![NativeKey {
                id: "native".to_string(),
                name: "PHANTOMBOT_PI_API_KEY".to_string(),
            }],
            embedding_provider: Some("gemini".to_string()),
            voice_provider: Some("elevenlabs".to_string()),
            voice_key_env: None,
            secret_names: vec![
                "PHANTOMBOT_PI_API_KEY".to_string(),
                "GITHUB_TOKEN".to_string(),
            ],
        }
    }

    fn carol() -> KeysSnapshot {
        KeysSnapshot {
            name: "carol".to_string(),
            channels: vec!["telegram".to_string()],
            native_keys: vec![
                NativeKey {
                    id: "pi-primary".to_string(),
                    name: "PHANTOMBOT_PI_API_KEY_PI_PRIMARY".to_string(),
                },
                NativeKey {
                    id: "pi-fallback".to_string(),
                    name: "PHANTOMBOT_PI_API_KEY_PI_FALLBACK".to_string(),
                },
                NativeKey {
                    id: "native".to_string(),
                    name: "PHANTOMBOT_PI_API_KEY".to_string(),
                },
            ],
            embedding_provider: Some("openai-compatible".to_string()),
            voice_provider: Some("openai-compatible".to_string()),
            voice_key_env: Some("MY_VOICE_KEY".to_string()),
            secret_names: vec![
                "CUSTOM_A".to_string(),
                "CUSTOM_B".to_string(),
                "CUSTOM_C".to_string(),
                "PHANTOMBOT_PI_API_KEY_PI_FALLBACK".to_string(),
            ],
        }
    }

    #[test]
    fn expected_secrets_mirror_the_configured_features() {
        let out = expected_secrets(&alice());
        assert_eq!(
            out,
            vec![
                ExpectedSecret {
                    name: "TELEGRAM_BOT_TOKEN".to_string(),
                    used_by: "channel: telegram".to_string(),
                },
                ExpectedSecret {
                    name: "PHANTOMBOT_PI_API_KEY".to_string(),
                    used_by: "harness: native".to_string(),
                },
                ExpectedSecret {
                    name: "GEMINI_API_KEY".to_string(),
                    used_by: "embeddings".to_string(),
                },
                ExpectedSecret {
                    name: "ELEVENLABS_API_KEY".to_string(),
                    used_by: "voice".to_string(),
                },
            ]
        );
    }

    #[test]
    fn a_native_to_native_chain_expects_both_instance_keys() {
        let out = expected_secrets(&carol());
        let names: Vec<&str> = out.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"PHANTOMBOT_PI_API_KEY_PI_PRIMARY"));
        assert!(names.contains(&"PHANTOMBOT_PI_API_KEY_PI_FALLBACK"));
        assert!(names.contains(&"PHANTOMBOT_PI_API_KEY"));
        let fallback = out
            .iter()
            .find(|e| e.name == "PHANTOMBOT_PI_API_KEY_PI_FALLBACK")
            .unwrap();
        assert_eq!(fallback.used_by, "harness: pi-fallback (native)");
        let voice = out.iter().find(|e| e.used_by == "voice").unwrap();
        assert_eq!(voice.name, "MY_VOICE_KEY");
        let embeddings = out.iter().find(|e| e.used_by == "embeddings").unwrap();
        assert_eq!(embeddings.name, "OPENAI_API_KEY");
    }

    #[test]
    fn the_voice_key_defaults_when_no_env_override_is_configured() {
        let mut p = alice();
        p.voice_provider = Some("openai-compatible".to_string());
        p.voice_key_env = None;
        let voice = expected_secrets(&p)
            .into_iter()
            .find(|e| e.used_by == "voice")
            .unwrap();
        assert_eq!(voice.name, "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY");
    }

    #[test]
    fn key_rows_merge_stored_and_expected_and_sort_by_name() {
        let rows = key_rows(&alice());
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "ELEVENLABS_API_KEY",
                "GEMINI_API_KEY",
                "GITHUB_TOKEN",
                "PHANTOMBOT_PI_API_KEY",
                "TELEGRAM_BOT_TOKEN",
            ]
        );
        let pi = rows
            .iter()
            .find(|r| r.name == "PHANTOMBOT_PI_API_KEY")
            .unwrap();
        assert!(pi.set);
        assert_eq!(pi.used_by, "harness: native");
        let gemini = rows.iter().find(|r| r.name == "GEMINI_API_KEY").unwrap();
        assert!(!gemini.set);
        let github = rows.iter().find(|r| r.name == "GITHUB_TOKEN").unwrap();
        assert!(github.set);
        assert_eq!(github.used_by, "");
    }

    #[test]
    fn key_rows_order_matches_js_localecompare() {
        // From Node: ["A_B","A-B","AB","a1","A1"].sort((a,b)=>a.localeCompare(b))
        // gives ["A_B","A-B","a1","A1","AB"] … pinned against the oracle below.
        let mut names = ["AB", "A_B", "A-B", "a1", "A1"];
        names.sort_by(|a, b| locale_cmp(a, b));
        assert_eq!(names, ["A_B", "A-B", "a1", "A1", "AB"]);
    }

    #[test]
    fn arrows_clamp_and_enter_asks_to_set_or_unset() {
        let rows = key_rows(&alice());
        let mut state = KeysState::default();
        assert_eq!(state.cursor, 0);

        assert_eq!(apply_key(&mut state, &rows, KeysKey::UpArrow), None);
        assert_eq!(state.cursor, 0);

        assert_eq!(
            apply_key(&mut state, &rows, KeysKey::Return),
            Some(KeysAction::Set("ELEVENLABS_API_KEY".to_string()))
        );
        assert_eq!(
            apply_key(&mut state, &rows, KeysKey::Char("x".to_string())),
            Some(KeysAction::Unset("ELEVENLABS_API_KEY".to_string()))
        );

        apply_key(&mut state, &rows, KeysKey::DownArrow);
        assert_eq!(state.cursor, 1);
        for _ in 0..10 {
            apply_key(&mut state, &rows, KeysKey::DownArrow);
        }
        assert_eq!(state.cursor, 4);

        assert_eq!(
            apply_key(&mut state, &rows, KeysKey::Escape),
            Some(KeysAction::Back)
        );
        assert_eq!(
            apply_key(&mut state, &rows, KeysKey::LeftArrow),
            Some(KeysAction::Back)
        );
    }

    #[test]
    fn an_empty_vault_has_no_actions_and_cursor_can_go_negative() {
        let snapshot = KeysSnapshot::default();
        let rows = key_rows(&snapshot);
        assert!(rows.is_empty());
        let mut state = KeysState::default();
        assert_eq!(apply_key(&mut state, &rows, KeysKey::Return), None);
        assert_eq!(
            apply_key(&mut state, &rows, KeysKey::Char("x".to_string())),
            None
        );
        apply_key(&mut state, &rows, KeysKey::DownArrow);
        assert_eq!(state.cursor, -1);
    }

    #[test]
    fn suggestions_match_other_letters() {
        let rows = key_rows(&alice());
        let mut state = KeysState::default();
        assert_eq!(
            apply_key(&mut state, &rows, KeysKey::Char("X".to_string())),
            None
        );
        assert_eq!(
            apply_key(&mut state, &rows, KeysKey::Char("a".to_string())),
            None
        );
        assert_eq!(
            apply_key(&mut state, &rows, KeysKey::Char("xy".to_string())),
            None
        );
    }

    // The rendered frames below are recorded from a live Ink mount of
    // `KeysScreen` (100x40, write replayed through the VT), so the column
    // starts, the wrapped warning block and the footer are pinned to what
    // Ink actually prints.
    fn assert_rows(canvas: &Canvas, expected: &[(usize, &str)]) {
        for (y, line) in expected {
            assert_eq!(&canvas.line(*y), line, "row {y}");
        }
    }

    #[test]
    fn alice_frame_matches_the_ink_render() {
        let snapshot = alice();
        let canvas = render_keys(&snapshot, &KeysState::default(), VERSION, 100, 40);
        assert_rows(
            &canvas,
            &[
                (0, " phantombot v0.1.0-dev ▸ alice ▸ vault"),
                (1, ""),
                (2, " name                                         set           used by"),
                (3, " ▸ ELEVENLABS_API_KEY                          ✗             voice"),
                (4, "   GEMINI_API_KEY                              ✗             embeddings"),
                (5, "   GITHUB_TOKEN                                ✓"),
                (6, "   PHANTOMBOT_PI_API_KEY                       ✓             harness: native"),
                (7, "   TELEGRAM_BOT_TOKEN                          ✗             channel: telegram"),
                (8, ""),
                (9, " ⚠  ELEVENLABS_API_KEY, GEMINI_API_KEY, TELEGRAM_BOT_TOKEN — configured but not set. That feature"),
                (10, "  will be skipped."),
                (11, ""),
                (12, " Values are never displayed. Setting one prompts in a masked field."),
                (38, " ✎ ↵ Set ✗ x Unset ← esc Back"),
            ],
        );
    }

    #[test]
    fn carol_frame_matches_the_ink_render() {
        let snapshot = carol();
        let canvas = render_keys(&snapshot, &KeysState::default(), VERSION, 100, 40);
        assert_rows(
            &canvas,
            &[
                (0, " phantombot v0.1.0-dev ▸ carol ▸ vault"),
                (2, " name                                         set           used by"),
                (3, " ▸ CUSTOM_A                                    ✓"),
                (4, "   CUSTOM_B                                    ✓"),
                (5, "   CUSTOM_C                                    ✓"),
                (6, "   MY_VOICE_KEY                                ✗             voice"),
                (7, "   OPENAI_API_KEY                              ✗             embeddings"),
                (8, "   PHANTOMBOT_PI_API_KEY                       ✗             harness: native"),
                (9, "   PHANTOMBOT_PI_API_KEY_PI_FALLBACK           ✓             harness: pi-fallback (native)"),
                (10, "   PHANTOMBOT_PI_API_KEY_PI_PRIMARY            ✗             harness: pi-primary (native)"),
                (11, "   TELEGRAM_BOT_TOKEN                          ✗             channel: telegram"),
                (12, ""),
                (13, " ⚠  MY_VOICE_KEY, OPENAI_API_KEY, PHANTOMBOT_PI_API_KEY, PHANTOMBOT_PI_API_KEY_PI_PRIMARY,"),
                (14, "  TELEGRAM_BOT_TOKEN — configured but not set. That feature will be skipped."),
                (15, ""),
                (16, " Values are never displayed. Setting one prompts in a masked field."),
                (38, " ✎ ↵ Set ✗ x Unset ← esc Back"),
            ],
        );
    }

    #[test]
    fn the_ansi_frame_styles_the_vault_table() {
        let canvas = render_keys(&alice(), &KeysState::default(), VERSION, 100, 40);
        // Column headers are dim.
        let head = canvas.ansi_line(2);
        assert!(head.contains("\x1b[0;90mname"));
        assert!(head.contains("\x1b[0;90mset"));
        assert!(head.contains("\x1b[0;90mused by"));
        // The selected row: the full-width blackBright fill, the accent bold
        // pointer, the bold whiteBright name, the warn glyph and the dim use.
        let selected = canvas.ansi_line(3);
        assert!(selected.contains("\x1b[0;1;36;100m▸"));
        assert!(selected.contains("\x1b[0;1;97;100mELEVENLABS_API_KEY"));
        assert!(selected.contains("\x1b[0;33;100m✗"));
        assert!(selected.contains("\x1b[0;90;100mvoice"));
        // The fill reaches the right edge of the body (the row ends styled).
        assert!(selected.ends_with(" \x1b[0m"));
        // An unselected set row: the name is the terminal default colour (no
        // fg SGR, Ink's `color={undefined}`), green ok glyph, dim use.
        let set_row = canvas.ansi_line(6);
        assert!(set_row.contains("\x1b[0m PHANTOMBOT_PI_API_KEY"));
        assert!(!set_row.contains("0;37m"));
        assert!(set_row.contains("\x1b[0;32m✓"));
        assert!(set_row.contains("\x1b[0;90mharness: native"));
        // The missing-credentials block is warn, the hint line dim.
        assert!(canvas.ansi_line(9).contains("\x1b[0;33m⚠"));
        assert!(canvas
            .ansi_line(12)
            .contains("\x1b[0;90mValues are never displayed."));
    }

    #[test]
    fn bob_frame_matches_the_ink_render() {
        let snapshot = KeysSnapshot {
            name: "bob".to_string(),
            ..Default::default()
        };
        let canvas = render_keys(&snapshot, &KeysState::default(), VERSION, 100, 40);
        assert_rows(
            &canvas,
            &[
                (0, " phantombot v0.1.0-dev ▸ bob ▸ vault"),
                (
                    2,
                    " name                                         set           used by",
                ),
                (3, ""),
                (
                    4,
                    " Values are never displayed. Setting one prompts in a masked field.",
                ),
                (38, " ✎ ↵ Set ✗ x Unset ← esc Back"),
            ],
        );
    }
}
