//! Screen 3 — the settings screen for one phantom
//! (`src/tui/screens/PersonaDetail.tsx`), R8.
//!
//! One squared table: four selection/icon cells, a 16-column label, the
//! description cell and a right-aligned 13-column state badge, split into
//! three groups by horizontal rules (Autostart | Identity | Chat Channels).
//! The bottom telemetry block is the persona's `/status` reading. Rendered as
//! text into a [`Canvas`]; the goldens `app/tui-frames/configure.txt` and
//! `configure-identity-row.txt` (100x40) are the contract.

use super::canvas::Canvas;
use super::dashboard::scroll_window;
use super::frame::{draw_frame, rule, FooterKey, FrameSpec, FRAME_CHROME_ROWS};
use super::layout::truncate;
use super::theme::*;

/// Fixed geometry of a settings row, in terminal columns.
const BAR_COLS: usize = 4; // two selection bars: Selectable's glyph cell and
                           // MenuItem's bar cell, each 1 char + 1 margin
const ICON_COLS: usize = 2; // icon + its margin
const LABEL_COLS: usize = 16;
const BADGE_COLS: usize = 14; // marginLeft 1 + the fixed 13-column badge box

/// Row order on screen (the cursor walks this; rules are skipped).
const ROWS: [&str; 10] = [
    "autostart",
    "default",
    "release",
    "identity",
    "brain",
    "channels",
    "memory",
    "voice",
    "jev",
    "mcp",
];

const FOOTER: [FooterKey; 3] = [
    FooterKey {
        icon: Some(BADGE_MOVE),
        key: "↑↓",
        label: "Move",
    },
    FooterKey {
        icon: Some(BADGE_EDIT),
        key: "↵",
        label: "Edit",
    },
    FooterKey {
        icon: Some(BADGE_BACK),
        key: "esc",
        label: "Back",
    },
];

/// `PersonaSnapshot` fields the settings screen reads.
#[derive(Debug, Clone)]
pub struct ConfigureSnapshot {
    pub name: String,
    pub is_default: bool,
    pub autostart: bool,
    pub autostart_mode: Option<String>,
    /// `completeness.complete`: the persona is set up and ready to talk.
    pub complete: bool,
    pub release_channel: String,
    pub can_set_default: bool,
    pub can_set_release: bool,
    /// True when SOUL.md or IDENTITY.md is absent (the loader needs one).
    pub identity_missing: bool,
    pub brain_configured: bool,
    /// `resolvedHarness`: None when no harness binary resolved on PATH.
    pub resolved_harness: Option<String>,
    /// Registered MCP servers; `None` when the registry could not be read.
    pub mcp_servers: Option<usize>,
}

/// Everything the settings screen renders besides its own geometry.
pub struct ConfigureView<'a> {
    pub persona: &'a ConfigureSnapshot,
    /// The live `/status` reading; `None` = still gathering ("…" badges).
    pub status: Option<&'a [(String, String)]>,
    /// Index into [`ROWS`].
    pub cursor: usize,
    pub version: &'a str,
}

/// Terminal columns left for the description cell on one line.
fn description_width(columns: usize) -> usize {
    (columns.saturating_sub(BAR_COLS + ICON_COLS + LABEL_COLS + BADGE_COLS)).max(20)
}

/// Greedy word wrap at `width` columns, matching Ink's `Text` wrapping
/// (words break on spaces; a word longer than the width hard-splits).
pub fn wrap_description(desc: &str, width: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut col = 0usize;
    for word in desc.split_whitespace() {
        let mut piece: Vec<char> = word.chars().collect();
        while piece.len() > width {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                col = 0;
            }
            let head: String = piece.drain(..width).collect();
            out.push(head);
        }
        let piece: String = piece.into_iter().collect();
        let plen = piece.chars().count();
        if col == 0 {
            cur = piece;
            col = plen;
        } else if col + 1 + plen <= width {
            cur.push(' ');
            cur.push_str(&piece);
            col += 1 + plen;
        } else {
            out.push(std::mem::take(&mut cur));
            cur = piece;
            col = plen;
        }
    }
    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

/// How many rows a description occupies at the live body width.
pub fn description_lines(desc: &str, body_columns: usize) -> usize {
    wrap_description(desc, description_width(body_columns)).len()
}

/// The badge a probe line yields: verdict words come from the `/status`
/// value itself ("gemini embeddings OK", "telegram ERR (401 Unauthorized)").
fn probe_badge(value: Option<&str>, ok_label: &str) -> String {
    let Some(value) = value else {
        return "optional".to_string();
    };
    if value == "none" || value.starts_with("off") {
        return "optional".to_string();
    }
    if value.contains("no key") {
        return format!("{GLYPH_WARN} no key");
    }
    if value.contains("ERR") {
        return format!("{GLYPH_BAD} error");
    }
    if value.contains("WARN") {
        return format!("{GLYPH_WARN} warning");
    }
    format!("{GLYPH_OK} {ok_label}")
}

struct RowData {
    icon: &'static str,
    label: &'static str,
    desc: String,
    badge: String,
    height: usize,
}

enum Block {
    Rule,
    Row(RowData),
}

impl Block {
    fn height(&self) -> usize {
        match self {
            Block::Rule => 1,
            Block::Row(r) => r.height,
        }
    }
}

fn line<'a>(status: Option<&'a [(String, String)]>, key: &str) -> Option<&'a str> {
    status
        .and_then(|rows| rows.iter().find(|(label, _)| label == key))
        .map(|(_, value)| value.as_str())
}

fn row(
    icon: &'static str,
    label: &'static str,
    desc: &str,
    badge: String,
    body_columns: usize,
) -> RowData {
    RowData {
        icon,
        label,
        desc: desc.to_string(),
        badge,
        height: description_lines(desc, body_columns),
    }
}

/// The ten settings rows, grouped in screen order, with the two rules.
fn build_blocks(
    p: &ConfigureSnapshot,
    status: Option<&[(String, String)]>,
    body_columns: usize,
) -> Vec<Block> {
    let gathering = status.is_none();
    let mut blocks: Vec<Block> = Vec::new();

    // The AUTOSTART group — sits FIRST (whether/how the phantom starts with
    // the machine is settled before who it is or who it talks to).
    let autostart_desc = if p.is_default {
        "start with the machine: off, at login, or at boot"
    } else {
        "start at login with the daemon"
    };
    let autostart_badge = if p.is_default {
        if p.autostart {
            p.autostart_mode
                .clone()
                .unwrap_or_else(|| "login".to_string())
        } else {
            "off".to_string()
        }
    } else if p.autostart {
        "on".to_string()
    } else {
        "off".to_string()
    };
    blocks.push(Block::Row(row(
        "⏻",
        "Autostart",
        autostart_desc,
        autostart_badge,
        body_columns,
    )));
    blocks.push(Block::Row(row(
        "★",
        "Default",
        if p.can_set_default {
            "the host default; owns /update and /restart"
        } else {
            "the only phantom on this host, so it is the default"
        },
        if p.is_default { "yes" } else { "no" }.to_string(),
        body_columns,
    )));
    blocks.push(Block::Row(row(
        "⇅",
        "Release Channel",
        if p.can_set_release {
            "host update ring; stable lags, preview tracks main"
        } else {
            "host-only setting; run the TUI as the host operator to change it"
        },
        p.release_channel.clone(),
        body_columns,
    )));

    blocks.push(Block::Rule);

    // The IDENTITY group — who the phantom is and what powers it.
    blocks.push(Block::Row(row(
        "◐",
        "Identity",
        "the persona files that define who this phantom is",
        if p.identity_missing {
            "required".to_string()
        } else {
            format!("{GLYPH_OK} configured")
        },
        body_columns,
    )));
    let brain_badge = if gathering {
        "…".to_string()
    } else if !p.brain_configured {
        "required".to_string()
    } else if p.resolved_harness.is_some() {
        format!("{GLYPH_OK} configured")
    } else {
        format!("{GLYPH_BAD} not found")
    };
    blocks.push(Block::Row(row(
        "◉",
        "Brain",
        "which model and harness power this phantom",
        brain_badge,
        body_columns,
    )));

    blocks.push(Block::Rule);

    // The CHAT CHANNELS group — who it talks to, what it remembers, how it
    // sounds.
    let channel_parts: Vec<&str> = ["telegram", "acp"]
        .iter()
        .filter_map(|k| line(status, k))
        .filter(|s| !s.is_empty())
        .collect();
    let channels_badge = if gathering {
        "…".to_string()
    } else if channel_parts.iter().any(|s| s.contains("ERR")) {
        format!("{GLYPH_BAD} error")
    } else if !channel_parts.is_empty() {
        format!("{GLYPH_OK} configured")
    } else {
        "optional".to_string()
    };
    blocks.push(Block::Row(row(
        "◎",
        "Chat Channels",
        "the chat surfaces this phantom answers on",
        channels_badge,
        body_columns,
    )));
    let probe = |key: &str, ok: &str| -> String {
        if gathering {
            "…".to_string()
        } else {
            probe_badge(line(status, key), ok)
        }
    };
    blocks.push(Block::Row(row(
        "◆",
        "Memory",
        "the long-term memory database",
        probe("memory", "healthy"),
        body_columns,
    )));
    blocks.push(Block::Row(row(
        "◈",
        "Voice",
        "spoken replies, text-to-speech",
        probe("voice", "configured"),
        body_columns,
    )));
    // The description the height estimate uses is the one the screen paints
    // ("recommended…"); the TSX measures with "optional…" — both wrap to the
    // same row count at the recorded width.
    blocks.push(Block::Row(row(
        "◍",
        "Decision Model",
        "recommended typed-decision model for the judge and brain-swap router",
        probe("decision model", "configured"),
        body_columns,
    )));
    let mcp_badge = match p.mcp_servers {
        None => "…".to_string(),
        Some(0) => "optional".to_string(),
        Some(n) => format!("{GLYPH_OK} {n}"),
    };
    blocks.push(Block::Row(row(
        "⬡",
        "MCP Servers",
        "external tool servers this phantom can call",
        mcp_badge,
        body_columns,
    )));

    blocks
}

fn put_right(canvas: &mut Canvas, x: usize, y: usize, width: usize, text: &str) {
    let clipped = truncate(text, width);
    let len = clipped.chars().count();
    canvas.put(x + width.saturating_sub(len), y, &clipped);
}

/// Render the settings screen into a fresh `cols` x `rows` canvas.
pub fn render_configure(view: &ConfigureView, cols: usize, rows: usize) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let p = view.persona;
    let status_line = if p.complete {
        format!("{GLYPH_UP} ready")
    } else {
        format!("{GLYPH_WARN} not ready")
    };
    let spec = FrameSpec {
        title: &["phantombot", p.name.as_str()],
        status: Some(status_line),
        status_color: None,
        footer: &FOOTER,
    };
    let body = draw_frame(&mut canvas, rows, &spec, view.version);
    let left = body.left;
    let width = body.width;
    let body_columns = cols.saturating_sub(2);
    let desc_width = description_width(body_columns);

    let status_rows: &[(String, String)] = view.status.unwrap_or(&[]);
    let status_lines = match view.status {
        Some(rows) => rows.len(),
        None => 1,
    };

    let blocks = build_blocks(p, view.status, body_columns);
    let heights: Vec<usize> = blocks.iter().map(|b| b.height()).collect();

    let cursor = view.cursor.min(ROWS.len() - 1);
    let rules_above = if cursor < 3 {
        0
    } else if cursor < 5 {
        1
    } else {
        2
    };
    let cursor_block = cursor + rules_above;

    // Chrome: the two "more" markers (2), the rule under the header (1), the
    // framed header itself (4), the rule under the rows (1) and the STATUS
    // block (margin 1 + heading 1 + one line per status row = N + 2).
    let budget = rows
        .saturating_sub(1)
        .saturating_sub(12 + status_lines + FRAME_CHROME_ROWS)
        .max(1);
    let window = scroll_window(&heights, budget, cursor_block);

    let mut y = body.top;

    // Framed header: rule, dim column labels, rule.
    rule(&mut canvas, &body, y);
    y += 1;
    canvas.put(left + 6, y, "setting");
    canvas.put(left + 22, y, "description");
    put_right(&mut canvas, left + width - 13, y, 13, "state");
    y += 1;
    rule(&mut canvas, &body, y);
    y += 1;

    let above_text = if window.above > 0 {
        format!("▲ {} more above", window.above)
    } else {
        " ".to_string()
    };
    canvas.put(left, y, &above_text);
    y += 1;

    let badge_x = left + width - 13;
    for block in &blocks[window.start..window.end] {
        match block {
            Block::Rule => rule(&mut canvas, &body, y),
            Block::Row(r) => {
                let selected = ROWS[cursor] == r.label_key();
                if selected {
                    canvas.put(left, y, GLYPH_SELECTED);
                }
                canvas.put(left + 4, y, r.icon);
                canvas.put(left + 6, y, &truncate(r.label, LABEL_COLS));
                for (i, line) in wrap_description(&r.desc, desc_width).iter().enumerate() {
                    canvas.put(left + 22, y + i, &truncate(line, desc_width));
                }
                put_right(&mut canvas, badge_x, y, 13, &r.badge);
            }
        }
        y += block.height();
    }

    // The bottom telemetry block is pinned to the bottom of the body: below
    // marker, rule, then STATUS (marginTop 1).
    let bottom_height = 4 + status_lines;
    let bottom_y = body.bottom.saturating_sub(bottom_height);
    let below_text = if window.below > 0 {
        format!("▼ {} more below", window.below)
    } else {
        " ".to_string()
    };
    canvas.put(left, bottom_y, &below_text);
    rule(&mut canvas, &body, bottom_y + 1);
    canvas.put(left, bottom_y + 3, "STATUS");
    if view.status.is_none() {
        canvas.put(left, bottom_y + 4, "gathering…");
    } else {
        for (i, (label, detail)) in status_rows.iter().enumerate() {
            let ly = bottom_y + 4 + i;
            canvas.put(left, ly, GLYPH_OK);
            canvas.put(left + 2, ly, &truncate(label, 14));
            canvas.put(left + 16, ly, &truncate(detail, width.saturating_sub(16)));
        }
    }

    canvas
}

impl RowData {
    /// The ROWS key this row paints (labels map 1:1 to the key order).
    fn label_key(&self) -> &'static str {
        match self.label {
            "Autostart" => "autostart",
            "Default" => "default",
            "Release Channel" => "release",
            "Identity" => "identity",
            "Brain" => "brain",
            "Chat Channels" => "channels",
            "Memory" => "memory",
            "Voice" => "voice",
            "Decision Model" => "jev",
            _ => "mcp",
        }
    }
}

/// Screens this one leads to (`type Target` in `PersonaDetail.tsx`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigureTarget {
    Memory,
    Voice,
    Jev,
    Mcp,
}

/// The key class this screen's `useInput` reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigureKey {
    Escape,
    LeftArrow,
    UpArrow,
    DownArrow,
    Return,
    Other,
}

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigureAction {
    Back,
    EditIdentity,
    ChangeBrain,
    ChangeChannels,
    ChangeAutostart,
    MakeDefault,
    ToggleRelease,
    Open(ConfigureTarget),
}

/// The cursor the settings rows are walked with (`useState(0)`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigureState {
    pub cursor: usize,
}

/// `press(row)` — the row a Return lands on, given the two host gates.
fn press_row(row: &str, can_set_default: bool, can_set_release: bool) -> Option<ConfigureAction> {
    match row {
        "identity" => Some(ConfigureAction::EditIdentity),
        "brain" => Some(ConfigureAction::ChangeBrain),
        "channels" => Some(ConfigureAction::ChangeChannels),
        "autostart" => Some(ConfigureAction::ChangeAutostart),
        // greyed out — a lone phantom IS the default, nothing to do
        "default" => can_set_default.then_some(ConfigureAction::MakeDefault),
        // greyed out — a persona agent may not move the host's ring
        "release" => can_set_release.then_some(ConfigureAction::ToggleRelease),
        "memory" => Some(ConfigureAction::Open(ConfigureTarget::Memory)),
        "voice" => Some(ConfigureAction::Open(ConfigureTarget::Voice)),
        "jev" => Some(ConfigureAction::Open(ConfigureTarget::Jev)),
        "mcp" => Some(ConfigureAction::Open(ConfigureTarget::Mcp)),
        _ => None,
    }
}

/// Apply one keypress exactly as `PersonaDetail.tsx`'s `useInput` does.
///
/// The Default and Release rows' gates come off the snapshot the screen was
/// painted from — the same values the rows render with — so the two cannot
/// disagree about a row being greyed. `None` (the snapshot has not loaded)
/// leaves both gates off: nothing is pressable on a screen that is not drawn.
pub fn apply_key(
    state: &mut ConfigureState,
    persona: Option<&ConfigureSnapshot>,
    key: ConfigureKey,
) -> Option<ConfigureAction> {
    match key {
        ConfigureKey::Escape | ConfigureKey::LeftArrow => Some(ConfigureAction::Back),
        ConfigureKey::UpArrow => {
            state.cursor = state.cursor.saturating_sub(1);
            None
        }
        ConfigureKey::DownArrow => {
            state.cursor = (ROWS.len() - 1).min(state.cursor + 1);
            None
        }
        ConfigureKey::Return => {
            let row = ROWS[state.cursor.min(ROWS.len() - 1)];
            let (can_set_default, can_set_release) = match persona {
                Some(p) => (p.can_set_default, p.can_set_release),
                None => (false, false),
            };
            press_row(row, can_set_default, can_set_release)
        }
        ConfigureKey::Other => None,
    }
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

    fn fixture_persona() -> ConfigureSnapshot {
        ConfigureSnapshot {
            name: "alice".to_string(),
            is_default: true,
            autostart: true,
            autostart_mode: Some("login".to_string()),
            complete: false,
            release_channel: "stable".to_string(),
            can_set_default: true,
            can_set_release: true,
            identity_missing: false,
            brain_configured: true,
            resolved_harness: None,
            mcp_servers: Some(0),
        }
    }

    /// The two row gates on a snapshot (`canSetDefault`/`canSetRelease` in
    /// `App.tsx` are host readings the snapshot carries).
    fn gates(can_set_default: bool, can_set_release: bool) -> ConfigureSnapshot {
        ConfigureSnapshot {
            can_set_default,
            can_set_release,
            ..fixture_persona()
        }
    }

    fn fixture_status() -> Vec<(String, String)> {
        [
            ("phantom", format!("alice · v{VERSION}")),
            ("channel", "stable".to_string()),
            ("chain", "claude".to_string()),
            ("models", "claude: opus".to_string()),
            (
                "memory",
                "okf active (local keyword + link-graph)".to_string(),
            ),
            ("voice", "none".to_string()),
            ("dreaming", "OK (nothing pending)".to_string()),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_string(), b))
        .collect()
    }

    fn render_at(cursor: usize) -> Canvas {
        let p = fixture_persona();
        let status = fixture_status();
        let view = ConfigureView {
            persona: &p,
            status: Some(&status),
            cursor,
            version: VERSION,
        };
        render_configure(&view, 100, 40)
    }

    fn assert_matches_golden(canvas: &Canvas, name: &str) {
        let want: Vec<String> = golden(name)
            .into_iter()
            .map(|l| l.replace("<VERSION>", VERSION))
            .collect();
        for y in 0..40 {
            assert_eq!(
                canvas.line(y),
                want.get(y).cloned().unwrap_or_default(),
                "{name}: row {y} differs from the recorded frame"
            );
        }
    }

    #[test]
    fn configure_frame_matches_the_ink_golden() {
        assert_matches_golden(&render_at(0), "configure");
    }

    #[test]
    fn configure_identity_row_frame_matches_the_ink_golden() {
        assert_matches_golden(&render_at(3), "configure-identity-row");
    }

    #[test]
    fn wrapping_description_occupies_two_rows_at_the_recorded_width() {
        assert_eq!(description_width(98), 62);
        assert_eq!(
            description_lines(
                "optional typed-decision model for the judge and brain-swap router",
                98
            ),
            2
        );
        assert_eq!(
            description_lines(
                "recommended typed-decision model for the judge and brain-swap router",
                98
            ),
            2
        );
        assert_eq!(description_lines("the long-term memory database", 98), 1);
        let lines = wrap_description(
            "recommended typed-decision model for the judge and brain-swap router",
            62,
        );
        assert_eq!(
            lines,
            vec![
                "recommended typed-decision model for the judge and brain-swap".to_string(),
                "router".to_string()
            ]
        );
    }

    #[test]
    fn long_words_hard_split_at_the_width() {
        let lines = wrap_description("aaaaaaaaaa bb", 5);
        assert_eq!(
            lines,
            vec!["aaaaa".to_string(), "aaaaa".to_string(), "bb".to_string()]
        );
    }

    #[test]
    fn probe_badges_read_the_status_words() {
        assert_eq!(probe_badge(None, "healthy"), "optional");
        assert_eq!(probe_badge(Some("none"), "configured"), "optional");
        assert_eq!(probe_badge(Some("off (keyword)"), "configured"), "optional");
        assert_eq!(probe_badge(Some("gemini no key"), "configured"), "⚠ no key");
        assert_eq!(
            probe_badge(Some("telegram ERR (401 Unauthorized)"), "configured"),
            "✗ error"
        );
        assert_eq!(
            probe_badge(Some("voice WARN slow"), "configured"),
            "⚠ warning"
        );
        assert_eq!(
            probe_badge(Some("okf active (local keyword + link-graph)"), "healthy"),
            "✓ healthy"
        );
    }

    #[test]
    fn gathering_status_renders_placeholders_and_one_line() {
        let p = fixture_persona();
        let view = ConfigureView {
            persona: &p,
            status: None,
            cursor: 0,
            version: VERSION,
        };
        let canvas = render_configure(&view, 100, 40);
        let text = canvas.screen();
        assert!(text.contains("gathering…"));
        // Brain / Chat Channels / Memory / Voice / Decision Model / MCP read "…"
        let brain = canvas.line(11);
        assert!(brain.ends_with('…'), "brain badge: {brain}");
        let channels = canvas.line(13);
        assert!(channels.ends_with('…'), "channels badge: {channels}");
        assert!(!text.contains("healthy"));
    }

    #[test]
    fn short_window_scrolls_the_blocks_around_the_cursor() {
        let p = fixture_persona();
        let status = fixture_status();
        // Cursor on MCP Servers (last row): blocks above must scroll out.
        let view = ConfigureView {
            persona: &p,
            status: Some(&status),
            cursor: 9,
            version: VERSION,
        };
        let canvas = render_configure(&view, 100, 22);
        let text = canvas.screen();
        assert!(text.contains("▲ "), "expected an above marker:\n{text}");
        assert!(text.contains("MCP Servers"), "cursor row must stay visible");
        assert!(!text.contains("Autostart"), "top rows must scroll out");
    }

    #[test]
    fn cursor_rules_above_mapping_lands_on_the_right_block() {
        // Cursor index in ROWS → block index (3 autostart rows, rule, 2
        // identity rows, rule, 5 channels rows).
        let rules_above = |cursor: usize| {
            if cursor < 3 {
                0
            } else if cursor < 5 {
                1
            } else {
                2
            }
        };
        assert_eq!(2 + rules_above(2), 2); // Release Channel
        assert_eq!(3 + rules_above(3), 4); // Identity (block 4 = after the rule)
        assert_eq!(4 + rules_above(4), 5); // Brain
        assert_eq!(5 + rules_above(5), 7); // Chat Channels
        assert_eq!(9 + rules_above(9), 11); // MCP Servers (last block)
    }
    #[test]
    fn arrows_walk_the_rows_and_clamp_at_both_ends() {
        let mut state = ConfigureState::default();
        assert_eq!(
            apply_key(&mut state, Some(&gates(true, true)), ConfigureKey::UpArrow),
            None
        );
        assert_eq!(state.cursor, 0);
        assert_eq!(
            apply_key(
                &mut state,
                Some(&gates(true, true)),
                ConfigureKey::DownArrow
            ),
            None
        );
        assert_eq!(state.cursor, 1);
        for _ in 0..20 {
            apply_key(
                &mut state,
                Some(&gates(true, true)),
                ConfigureKey::DownArrow,
            );
        }
        assert_eq!(state.cursor, ROWS.len() - 1);
        assert_eq!(
            apply_key(&mut state, Some(&gates(true, true)), ConfigureKey::UpArrow),
            None
        );
        assert_eq!(state.cursor, ROWS.len() - 2);
    }

    #[test]
    fn esc_and_left_leave_the_screen() {
        let mut state = ConfigureState::default();
        assert_eq!(
            apply_key(&mut state, Some(&gates(true, true)), ConfigureKey::Escape),
            Some(ConfigureAction::Back)
        );
        assert_eq!(
            apply_key(
                &mut state,
                Some(&gates(true, true)),
                ConfigureKey::LeftArrow
            ),
            Some(ConfigureAction::Back)
        );
    }

    #[test]
    fn return_presses_the_row_the_cursor_sits_on() {
        let mut state = ConfigureState::default();
        let mut pressed = Vec::new();
        for i in 0..ROWS.len() {
            state.cursor = i;
            pressed.push(apply_key(
                &mut state,
                Some(&gates(true, true)),
                ConfigureKey::Return,
            ));
        }
        assert_eq!(
            pressed,
            vec![
                Some(ConfigureAction::ChangeAutostart),
                Some(ConfigureAction::MakeDefault),
                Some(ConfigureAction::ToggleRelease),
                Some(ConfigureAction::EditIdentity),
                Some(ConfigureAction::ChangeBrain),
                Some(ConfigureAction::ChangeChannels),
                Some(ConfigureAction::Open(ConfigureTarget::Memory)),
                Some(ConfigureAction::Open(ConfigureTarget::Voice)),
                Some(ConfigureAction::Open(ConfigureTarget::Jev)),
                Some(ConfigureAction::Open(ConfigureTarget::Mcp)),
            ]
        );
    }

    #[test]
    fn the_default_and_release_rows_are_greyed_out_without_the_host_gate() {
        let mut state = ConfigureState {
            cursor: ROWS.iter().position(|r| *r == "default").unwrap(),
        };
        assert_eq!(
            apply_key(&mut state, Some(&gates(false, true)), ConfigureKey::Return),
            None
        );
        state.cursor = ROWS.iter().position(|r| *r == "release").unwrap();
        assert_eq!(
            apply_key(&mut state, Some(&gates(true, false)), ConfigureKey::Return),
            None
        );
        // The rows either side still act.
        state.cursor = ROWS.iter().position(|r| *r == "channels").unwrap();
        assert_eq!(
            apply_key(&mut state, Some(&gates(false, false)), ConfigureKey::Return),
            Some(ConfigureAction::ChangeChannels)
        );
        assert_eq!(
            apply_key(&mut state, Some(&gates(true, true)), ConfigureKey::Other),
            None
        );
    }
}
