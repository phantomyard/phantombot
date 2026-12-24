//! Screen 2 — the dashboard (`src/tui/screens/Dashboard.tsx`), R8.
//!
//! The settings dashboard: the persona table (status, brain, channels, boot,
//! memory), the HOST block and the key-hint footer. Rendered as text into a
//! [`Canvas`]; the golden `app/tui-frames/dashboard.txt` (100x40) is the
//! contract.

use super::canvas::Canvas;
use super::frame::{draw_frame, rule, FooterKey, FrameSpec, FRAME_CHROME_ROWS};
use super::layout::{fit_pct_row, pct_row, put_cell};
use super::theme::*;

/// One row of the persona table.
#[derive(Debug, Clone)]
pub struct PersonaSnapshot {
    pub name: String,
    pub is_default: bool,
    pub autostart: bool,
    /// `completeness.complete`: the persona is set up and ready to talk.
    pub complete: bool,
    /// `resolvedHarness?.id ?? chain[0]` — the brain the table shows.
    pub brain: Option<String>,
    pub channels: Vec<String>,
    pub memory_db_bytes: Option<u64>,
}

/// Read-only host state the dashboard renders.
#[derive(Debug, Clone)]
pub struct HostSnapshot {
    pub version: String,
    /// `None` = unknown (the service manager gave no answer).
    pub service_active: Option<bool>,
    pub update_channel: String,
    pub default_persona: String,
    pub personas_dir: String,
    pub personas: Vec<PersonaSnapshot>,
}

/// The column shares of the persona table, in order: a 4-column lead-in plus
/// name 16, status 12, brain 16, channels 24, boot 10, memory 12, last 10.
const ROW_PCTS: [f64; 7] = [0.16, 0.12, 0.16, 0.24, 0.10, 0.12, 0.10];

const FOOTER: [FooterKey; 7] = [
    FooterKey {
        icon: Some(BADGE_CHAT),
        key: "↵",
        label: "Chat",
    },
    FooterKey {
        icon: Some(BADGE_SETTINGS),
        key: "c",
        label: "Configure",
    },
    FooterKey {
        icon: Some(BADGE_NEW),
        key: "n",
        label: "New",
    },
    FooterKey {
        icon: Some(BADGE_DOCTOR),
        key: "d",
        label: "Doctor",
    },
    FooterKey {
        icon: Some(BADGE_UNSET),
        key: "x",
        label: "Remove",
    },
    FooterKey {
        icon: Some(BADGE_LOGS),
        key: "S",
        label: "System",
    },
    FooterKey {
        icon: Some(BADGE_BACK),
        key: "esc",
        label: "Back",
    },
];

/// Which blocks of a tall screen fit in the window (`src/tui/scroll.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollWindow {
    pub start: usize,
    pub end: usize,
    pub above: usize,
    pub below: usize,
}

pub fn scroll_window(heights: &[usize], rows: usize, cursor: usize) -> ScrollWindow {
    let n = heights.len();
    if n == 0 {
        return ScrollWindow {
            start: 0,
            end: 0,
            above: 0,
            below: 0,
        };
    }
    let at = cursor.min(n - 1);
    let mut start = at;
    let mut end = at + 1;
    let mut used = heights[at];
    let mut grew_down = true;
    let mut grew_up = true;
    while grew_down || grew_up {
        grew_down = false;
        grew_up = false;
        if end < n && used + heights[end] <= rows {
            used += heights[end];
            end += 1;
            grew_down = true;
        }
        if start > 0 && used + heights[start - 1] <= rows {
            used += heights[start - 1];
            start -= 1;
            grew_up = true;
        }
    }
    ScrollWindow {
        start,
        end,
        above: start,
        below: n - end,
    }
}

fn status_line(host: &HostSnapshot) -> String {
    let mut parts = vec![format!("channel: {}", host.update_channel)];
    if let Some(active) = host.service_active {
        parts.push(if active {
            format!("{GLYPH_UP} running")
        } else {
            format!("{GLYPH_DOWN} stopped")
        });
    }
    parts.join(" · ")
}

/// Render the dashboard into a fresh `cols` x `rows` canvas.
pub fn render_dashboard(host: &HostSnapshot, cols: usize, rows: usize, cursor: usize) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let spec = FrameSpec {
        title: &["phantombot", "settings"],
        status: Some(status_line(host)),
        status_color: None,
        footer: &FOOTER,
    };
    let body = draw_frame(&mut canvas, rows, &spec, &host.version);
    let left = body.left;
    let width = body.width;
    let n = host.personas.len();
    let mut y = body.top;

    // PHANTOMS heading + the count on the right.
    canvas.put(left, y, "PHANTOMS");
    let count = format!("{n} on this host");
    let count_len = count.chars().count();
    canvas.put(left + width - count_len.min(width), y, &count);
    y += 1;
    rule(&mut canvas, &body, y);
    y += 1;

    // Column header row: lead-in 4 + the seven cells, shrinking to the body.
    let header_slots = pct_row(width as f64, 4.0, &ROW_PCTS);
    let labels = [
        "", "name", "status", "brain", "channels", "boot", "memory", " ",
    ];
    for (slot, label) in header_slots.iter().zip(labels.iter()) {
        put_cell(&mut canvas, left, y, *slot, label);
    }
    y += 1;
    rule(&mut canvas, &body, y);
    y += 1;

    // Persona rows. The table is a Selectable (stretch-to-fit, paddingRight
    // 1): pointer, a one-column margin box, then percentage cells of 97.
    let budget = rows
        .saturating_sub(1)
        .saturating_sub(14 + FRAME_CHROME_ROWS)
        .max(1);
    let heights = vec![1usize; n];
    let view = scroll_window(&heights, budget, cursor);
    if n == 0 {
        // Dashboard.tsx renders this line in place of the persona rows on a
        // fresh host (or one with every phantom archived).
        canvas.put(left, y, "No phantoms yet — press n to make one.");
        y += 1;
    } else {
        for (i, p) in host
            .personas
            .iter()
            .enumerate()
            .take(view.end)
            .skip(view.start)
        {
            let selected = i == cursor;
            canvas.put(left, y, if selected { GLYPH_SELECTED } else { " " });
            let cells = fit_pct_row((width - 1) as f64, &ROW_PCTS);
            let brain = p.brain.clone().unwrap_or_else(|| "—".to_string());
            let status = if p.complete {
                format!("{GLYPH_OK} ready")
            } else {
                format!("{GLYPH_WARN} setup")
            };
            let channels = p.channels.join(", ");
            let boot = if p.autostart || p.is_default {
                GLYPH_OK
            } else {
                GLYPH_BAD
            };
            let memory = human_bytes(p.memory_db_bytes);
            let last = if p.is_default { "default" } else { "" };
            let texts = [
                p.name.as_str(),
                status.as_str(),
                brain.as_str(),
                channels.as_str(),
                boot,
                memory.as_str(),
                last,
            ];
            for (slot, text) in cells.iter().zip(texts.iter()) {
                put_cell(&mut canvas, left + 4, y, *slot, text);
            }
            y += 1;
        }
    }
    if view.above > 0 || view.below > 0 {
        let mark = format!(
            "{}{}",
            if view.above > 0 {
                format!("▲ {} above  ", view.above)
            } else {
                String::new()
            },
            if view.below > 0 {
                format!("▼ {} below", view.below)
            } else {
                String::new()
            }
        );
        canvas.put(left, y, &mark);
        y += 1;
    }
    rule(&mut canvas, &body, y);
    y += 1;

    // HOST block, separated by one blank row.
    y += 1;
    canvas.put(left, y, "HOST");
    y += 1;
    let host_slots = pct_row(width as f64, 0.0, &[0.24, 0.26, 0.16, 0.34]);
    let service = match host.service_active {
        None => "unknown".to_string(),
        Some(true) => format!("{GLYPH_UP} running"),
        Some(false) => format!("{GLYPH_DOWN} stopped"),
    };
    let row1 = [
        "channel",
        host.update_channel.as_str(),
        "version",
        host.version.as_str(),
    ];
    let row2 = [
        "service",
        service.as_str(),
        "default",
        host.default_persona.as_str(),
    ];
    for (slot, text) in host_slots.iter().skip(1).zip(row1.iter()) {
        put_cell(&mut canvas, left, y, *slot, text);
    }
    y += 1;
    for (slot, text) in host_slots.iter().skip(1).zip(row2.iter()) {
        put_cell(&mut canvas, left, y, *slot, text);
    }
    y += 1;
    let dir_slots = pct_row(width as f64, 0.0, &[0.24, 0.76]);
    let dir_row = ["personas dir", host.personas_dir.as_str()];
    for (slot, text) in dir_slots.iter().skip(1).zip(dir_row.iter()) {
        put_cell(&mut canvas, left, y, *slot, text);
    }

    canvas
}

/// The dashboard's cursor, as `Dashboard.tsx` keeps it (`useState(0)`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DashboardState {
    pub cursor: i64,
}

/// The key class this screen's `useInput` reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DashboardKey {
    Escape,
    UpArrow,
    DownArrow,
    Return,
    /// A printable chunk (Ink's `char` argument).
    Char(String),
    Other,
}

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DashboardAction {
    Back,
    Chat(String),
    Configure(String),
    New,
    System,
    Doctor(String),
    Remove(String),
}

/// The persona row the cursor sits on; `None` on an empty host.
fn current_persona(personas: &[PersonaSnapshot], cursor: i64) -> Option<&PersonaSnapshot> {
    usize::try_from(cursor).ok().and_then(|i| personas.get(i))
}

/// Apply one keypress exactly as `Dashboard.tsx`'s `useInput` does.
pub fn apply_key(
    state: &mut DashboardState,
    personas: &[PersonaSnapshot],
    key: DashboardKey,
) -> Option<DashboardAction> {
    match key {
        DashboardKey::Escape => Some(DashboardAction::Back),
        DashboardKey::UpArrow => {
            state.cursor = (state.cursor - 1).max(0);
            None
        }
        DashboardKey::DownArrow => {
            // `Math.min(personas.length - 1, c + 1)` — on an empty host a
            // down press lands on -1, as in the TS screen.
            state.cursor = (personas.len() as i64 - 1).min(state.cursor + 1);
            None
        }
        DashboardKey::Return => {
            current_persona(personas, state.cursor).map(|p| DashboardAction::Chat(p.name.clone()))
        }
        DashboardKey::Char(text) if text == "c" => current_persona(personas, state.cursor)
            .map(|p| DashboardAction::Configure(p.name.clone())),
        DashboardKey::Char(text) if text == "n" => Some(DashboardAction::New),
        DashboardKey::Char(text) if text == "S" => Some(DashboardAction::System),
        DashboardKey::Char(text) if text == "d" => {
            current_persona(personas, state.cursor).map(|p| DashboardAction::Doctor(p.name.clone()))
        }
        DashboardKey::Char(text) if text == "x" => {
            current_persona(personas, state.cursor).map(|p| DashboardAction::Remove(p.name.clone()))
        }
        DashboardKey::Char(_) | DashboardKey::Other => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn golden(name: &str) -> Vec<String> {
        let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../app/tui-frames")
            .join(format!("{name}.txt"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        text.split('\n').map(|s| s.to_string()).collect()
    }

    fn fixture_host(root: &str) -> HostSnapshot {
        let persona = |name: &str, is_default: bool| PersonaSnapshot {
            name: name.to_string(),
            is_default,
            autostart: is_default,
            complete: false,
            brain: Some("claude".to_string()),
            channels: vec!["cli only".to_string()],
            memory_db_bytes: Some(212_992),
        };
        HostSnapshot {
            version: "0.1.0-dev".to_string(),
            service_active: Some(false),
            update_channel: "stable".to_string(),
            default_persona: "alice".to_string(),
            personas_dir: format!("{root}/data/phantombot/personas"),
            personas: vec![persona("alice", true), persona("bob", false)],
        }
    }

    #[test]
    fn arrow_keys_walk_the_persona_rows_and_clamp_at_the_edges() {
        let host = fixture_host("/tmp/pb-tui-AAAAAA");
        let mut state = DashboardState::default();
        assert_eq!(
            apply_key(&mut state, &host.personas, DashboardKey::UpArrow),
            None
        );
        assert_eq!(state.cursor, 0);
        assert_eq!(
            apply_key(&mut state, &host.personas, DashboardKey::DownArrow),
            None
        );
        assert_eq!(state.cursor, 1);
        // `Math.min(personas.length - 1, c + 1)` holds on the last row.
        assert_eq!(
            apply_key(&mut state, &host.personas, DashboardKey::DownArrow),
            None
        );
        assert_eq!(state.cursor, 1);
        assert_eq!(
            apply_key(&mut state, &host.personas, DashboardKey::UpArrow),
            None
        );
        assert_eq!(state.cursor, 0);
    }

    #[test]
    fn down_on_an_empty_host_lands_on_minus_one_like_the_ts_screen() {
        let mut state = DashboardState::default();
        assert_eq!(apply_key(&mut state, &[], DashboardKey::DownArrow), None);
        assert_eq!(state.cursor, -1);
        // No row under the cursor: the row-bound keys do nothing.
        assert_eq!(apply_key(&mut state, &[], DashboardKey::Return), None);
        assert_eq!(
            apply_key(&mut state, &[], DashboardKey::Char("c".to_string())),
            None
        );
    }

    #[test]
    fn esc_leaves_and_the_footer_keys_act_on_the_cursor_row() {
        let host = fixture_host("/tmp/pb-tui-AAAAAA");
        let mut state = DashboardState::default();
        assert_eq!(
            apply_key(&mut state, &host.personas, DashboardKey::Escape),
            Some(DashboardAction::Back)
        );
        assert_eq!(
            apply_key(&mut state, &host.personas, DashboardKey::Return),
            Some(DashboardAction::Chat("alice".to_string()))
        );
        assert_eq!(
            apply_key(
                &mut state,
                &host.personas,
                DashboardKey::Char("c".to_string())
            ),
            Some(DashboardAction::Configure("alice".to_string()))
        );
        assert_eq!(
            apply_key(
                &mut state,
                &host.personas,
                DashboardKey::Char("d".to_string())
            ),
            Some(DashboardAction::Doctor("alice".to_string()))
        );
        assert_eq!(
            apply_key(
                &mut state,
                &host.personas,
                DashboardKey::Char("x".to_string())
            ),
            Some(DashboardAction::Remove("alice".to_string()))
        );
        assert_eq!(
            apply_key(
                &mut state,
                &host.personas,
                DashboardKey::Char("n".to_string())
            ),
            Some(DashboardAction::New)
        );
        assert_eq!(
            apply_key(
                &mut state,
                &host.personas,
                DashboardKey::Char("S".to_string())
            ),
            Some(DashboardAction::System)
        );
        // After a move the keys follow the cursor to the next row.
        assert_eq!(
            apply_key(&mut state, &host.personas, DashboardKey::DownArrow),
            None
        );
        assert_eq!(
            apply_key(&mut state, &host.personas, DashboardKey::Return),
            Some(DashboardAction::Chat("bob".to_string()))
        );
        // Anything else is ignored.
        assert_eq!(
            apply_key(
                &mut state,
                &host.personas,
                DashboardKey::Char("s".to_string())
            ),
            None
        );
        assert_eq!(
            apply_key(&mut state, &host.personas, DashboardKey::Other),
            None
        );
    }

    #[test]
    fn dashboard_empty_host_prompts_to_create_a_phantom() {
        let root = "/tmp/pb-tui-AAAAAA";
        let mut host = fixture_host(root);
        host.personas.clear();
        let canvas = render_dashboard(&host, 100, 40, 0);
        let screen = canvas.screen();
        assert!(
            screen.contains("No phantoms yet — press n to make one."),
            "empty host must show the create prompt:\n{screen}"
        );
        // The prompt sits on the first row after the header rule and the
        // following rule closes the table (same geometry as Dashboard.tsx).
        let rows: Vec<&str> = screen.lines().collect();
        let prompt = rows
            .iter()
            .position(|l| l.contains("No phantoms yet"))
            .expect("prompt row");
        assert!(
            rows[prompt + 1].trim_start().starts_with('─'),
            "rule must follow the prompt:\n{screen}"
        );
        // No persona rows: neither phantom is listed (the HOST block still
        // names the configured default, which is not a row).
        assert!(!screen.contains("setup"));
    }

    #[test]
    fn dashboard_frame_matches_the_ink_golden() {
        let root = "/tmp/pb-tui-AAAAAA";
        let host = fixture_host(root);
        let canvas = render_dashboard(&host, 100, 40, 0);
        let want: Vec<String> = golden("dashboard")
            .into_iter()
            .map(|l| l.replace("<VERSION>", "0.1.0-dev").replace("<ROOT>", root))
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
    fn the_ansi_frame_keeps_the_golden_text_under_the_bar_styling() {
        let root = "/tmp/pb-tui-AAAAAA";
        let host = fixture_host(root);
        let canvas = render_dashboard(&host, 100, 40, 0);
        let want: Vec<String> = golden("dashboard")
            .into_iter()
            .map(|l| l.replace("<VERSION>", "0.1.0-dev").replace("<ROOT>", root))
            .collect();
        // The header and footer bars carry the fill and the bar palette; the
        // text under the SGR runs is the golden, character for character.
        let head = canvas.ansi_line(0);
        assert!(head.contains("\x1b[0;1;34;100mphantombot"));
        assert!(head.contains("\x1b[0;30;100m"));
        let footer = canvas.ansi_line(38);
        assert!(footer.contains("\x1b[0;30;100m"));
        for y in 0..40 {
            let plain = crate::tui::canvas::strip_ansi(&canvas.ansi_line(y));
            assert_eq!(
                plain.trim_end(),
                want.get(y).cloned().unwrap_or_default().trim_end(),
                "row {y} differs under the ANSI frame"
            );
        }
    }
}
