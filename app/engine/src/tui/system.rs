//! Screen 6 — the System screen (`src/tui/screens/System.tsx`), R8.
//!
//! The overview tab: the SERVICES table (daemon, heartbeat, tick) with the
//! cross-platform runtime state, the footnote and the key-hint footer.
//! Rendered as text into a [`Canvas`]; the golden
//! `app/tui-frames/system.txt` (100x40) is the contract.

use super::canvas::Canvas;
use super::frame::{draw_frame, rule, FooterKey, FrameSpec};
use super::layout::{put_cell, resolve_row};
use super::theme::*;

/// `SystemState` in `src/tui/systemSnapshot.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemState {
    Healthy,
    Running,
    Delayed,
    Failed,
    Unavailable,
}

impl SystemState {
    pub fn label(self) -> &'static str {
        match self {
            SystemState::Healthy => "healthy",
            SystemState::Running => "running",
            SystemState::Delayed => "delayed",
            SystemState::Failed => "failed",
            SystemState::Unavailable => "unavailable",
        }
    }

    /// The glyph the state column shows before the label.
    pub fn glyph(self) -> &'static str {
        match self {
            SystemState::Healthy | SystemState::Running => GLYPH_UP,
            SystemState::Unavailable => "—",
            SystemState::Delayed | SystemState::Failed => GLYPH_WARN,
        }
    }
}

/// One row of the SERVICES table (`ServiceMetric`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceMetric {
    pub id: String,
    pub state: SystemState,
    pub detail: String,
    pub last: Option<String>,
    pub next: Option<String>,
    pub runs: Option<u64>,
    pub failures: Option<u64>,
    pub history: Vec<u8>,
}

/// `SystemSnapshot` as the overview tab reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemSnapshot {
    pub services: Vec<ServiceMetric>,
    pub captured_at: String,
}

/// Column shares of the SERVICES table, in order: process 18, state 15,
/// detail 29, last 12, next 12, recent 14 percent.
const ROW_PCTS: [f64; 6] = [0.18, 0.15, 0.29, 0.12, 0.12, 0.14];

const HEADERS: [&str; 6] = ["process", "state", "detail", "last", "next", "recent"];

const FOOTER: [FooterKey; 2] = [
    FooterKey {
        icon: Some(BADGE_OPEN),
        key: "tab",
        label: "Logs",
    },
    FooterKey {
        icon: Some(BADGE_BACK),
        key: "esc",
        label: "Back",
    },
];

const NOTE: &str = "Unavailable metrics never block the terminal. Failed and delayed services remain visible until their runtime markers recover.";

/// `shortTime`: an ISO clock reading as HH:MM, or `—` when absent/unreadable.
pub fn short_time(value: Option<&str>) -> String {
    let Some(value) = value else {
        return "—".to_string();
    };
    let Some((_, rest)) = value.split_once('T') else {
        return "—".to_string();
    };
    let bytes = rest.as_bytes();
    if bytes.len() >= 5
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2] == b':'
        && bytes[3].is_ascii_digit()
        && bytes[4].is_ascii_digit()
    {
        rest[..5].to_string()
    } else {
        "—".to_string()
    }
}

/// `spark`: one block per history sample (`▇` up, `▁` down), `—` if none.
pub fn spark(history: &[u8]) -> String {
    if history.is_empty() {
        return "—".to_string();
    }
    history
        .iter()
        .map(|v| if *v != 0 { "▇" } else { "▁" })
        .collect()
}

/// Greedy word wrap at `width` columns (Ink's default `Text` wrapping).
pub fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        if cur.is_empty() {
            cur.push_str(word);
        } else if cur.chars().count() + 1 + word.chars().count() <= width {
            cur.push(' ');
            cur.push_str(word);
        } else {
            lines.push(std::mem::take(&mut cur));
            cur.push_str(word);
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Render the System screen's overview tab into a fresh `cols` x `rows`
/// canvas.
pub fn render_system_overview(
    snapshot: &SystemSnapshot,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let spec = FrameSpec {
        title: &["phantombot", "system", "overview"],
        status: Some(format!(
            "sampled {}",
            short_time(Some(&snapshot.captured_at))
        )),
        footer: &FOOTER,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    // SERVICES heading with the cross-platform note right-aligned.
    canvas.put(left, y, "SERVICES");
    let note = "cross-platform runtime state";
    let note_len = note.chars().count();
    canvas.put(left + width.saturating_sub(note_len), y, note);
    y += 1;
    rule(&mut canvas, &body, y);
    y += 1;

    // Column header row: shares of the body width, shrinking if they overflow.
    let bases: Vec<f64> = ROW_PCTS.iter().map(|p| width as f64 * p).collect();
    let slots = resolve_row(width as f64, &bases, true);
    for (slot, label) in slots.iter().zip(HEADERS.iter()) {
        put_cell(&mut canvas, left, y, *slot, label);
    }
    y += 1;
    rule(&mut canvas, &body, y);
    y += 1;

    // One row per service.
    for service in &snapshot.services {
        let state_text = format!("{} {}", service.state.glyph(), service.state.label());
        let texts = [
            service.id.clone(),
            state_text,
            service.detail.clone(),
            short_time(service.last.as_deref()),
            short_time(service.next.as_deref()),
            spark(&service.history),
        ];
        for (slot, text) in slots.iter().zip(texts.iter()) {
            put_cell(&mut canvas, left, y, *slot, text);
        }
        y += 1;
    }
    rule(&mut canvas, &body, y);
    y += 1;

    // Footnote, wrapped at the body width.
    for line in wrap_words(NOTE, width) {
        canvas.put(left, y, &line);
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

    fn fixture_snapshot() -> SystemSnapshot {
        let service =
            |id: &str, state: SystemState, detail: &str, history: Vec<u8>| ServiceMetric {
                id: id.to_string(),
                state,
                detail: detail.to_string(),
                last: None,
                next: None,
                runs: None,
                failures: None,
                history,
            };
        SystemSnapshot {
            captured_at: "2026-12-22T03:15:00.000Z".to_string(),
            services: vec![
                service(
                    "daemon",
                    SystemState::Failed,
                    "listener service stopped",
                    vec![],
                ),
                service(
                    "heartbeat",
                    SystemState::Unavailable,
                    "no fire marker",
                    vec![0],
                ),
                service("tick", SystemState::Unavailable, "no fire marker", vec![]),
            ],
        }
    }

    /// The golden header carries the `<TIME>` placeholder for the sampled
    /// clock reading (`sampled \d{1,2}:\d{2}(?: [AP]M)?` in the recorder).
    /// The placeholder is shorter than the reading it replaced, so its column
    /// alignment is not part of the golden: the title and the reading are.
    #[test]
    fn system_frame_matches_the_ink_golden() {
        let snapshot = fixture_snapshot();
        let canvas = render_system_overview(&snapshot, VERSION, 100, 40);
        let want: Vec<String> = golden("system")
            .into_iter()
            .map(|l| l.replace("<VERSION>", VERSION))
            .collect();

        // Row 0: the title matches exactly up to the status and the reading
        // sits right-aligned at the header edge.
        let want_head = &want[0];
        let at = want_head
            .find("sampled <TIME>")
            .expect("golden has sampled <TIME>");
        let actual = canvas.line(0);
        assert!(
            actual.starts_with(want_head[..at].trim_end()),
            "header title differs:\nactual: {actual}\nwant:   {want_head}"
        );
        assert!(
            actual.ends_with("sampled 03:15"),
            "sampled reading missing:\n{actual}"
        );
        assert_eq!(actual.chars().count(), 99);

        for y in 1..40 {
            assert_eq!(
                canvas.line(y),
                want.get(y).cloned().unwrap_or_default(),
                "row {y} differs from the recorded frame"
            );
        }
    }

    #[test]
    fn short_time_reads_iso_clock_and_marks_absent() {
        assert_eq!(short_time(Some("2026-12-22T03:15:00.000Z")), "03:15");
        assert_eq!(short_time(None), "—");
        assert_eq!(short_time(Some("not-a-date")), "—");
    }

    #[test]
    fn spark_maps_history_to_blocks() {
        assert_eq!(spark(&[]), "—");
        assert_eq!(spark(&[0]), "▁");
        assert_eq!(spark(&[1, 0, 1]), "▇▁▇");
    }

    #[test]
    fn state_glyphs_match_the_screen_mapping() {
        assert_eq!(SystemState::Healthy.glyph(), "●");
        assert_eq!(SystemState::Running.glyph(), "●");
        assert_eq!(SystemState::Delayed.glyph(), "⚠");
        assert_eq!(SystemState::Failed.glyph(), "⚠");
        assert_eq!(SystemState::Unavailable.glyph(), "—");
    }

    #[test]
    fn note_wraps_at_the_body_width() {
        let lines = wrap_words(NOTE, 98);
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            "Unavailable metrics never block the terminal. Failed and delayed services remain visible until"
        );
        assert_eq!(lines[1], "their runtime markers recover.");
    }

    #[test]
    fn service_rows_use_the_frame_column_shares() {
        let snapshot = fixture_snapshot();
        let canvas = render_system_overview(&snapshot, VERSION, 100, 40);
        let row = canvas.line(6);
        let cols: Vec<char> = row.chars().collect();
        // Body columns at 1 (left) + 0/18/32/61/73/84 of the 98-col body.
        let text =
            |start: usize, len: usize| -> String { cols[start..start + len].iter().collect() };
        assert_eq!(text(1, 6), "daemon");
        assert_eq!(cols[19], '⚠');
        assert_eq!(text(21, 6), "failed");
        assert_eq!(text(33, 24), "listener service stopped");
        assert_eq!(cols[62], '—');
        assert_eq!(cols[74], '—');
        assert_eq!(cols[85], '—');
    }
}
