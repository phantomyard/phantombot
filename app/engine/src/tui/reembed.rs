//! Screen — the re-embed job (`src/tui/screens/Reembed.tsx`), R8.
//!
//! Changing the embedding space is too long to block on, so it runs as a
//! VISIBLE job with a progress bar the user can leave and come back to. The
//! denominator MOVES: `total` is the number of chunks discovered so far, not a
//! final figure, so the bar is drawn from that honestly instead of a percentage
//! that would have to walk backwards.
//!
//! No frame in `app/tui-frames/` covers this screen; the rendered frames below
//! are pinned from a live Ink mount of `ReembedScreen` (100x40, write replayed
//! through the VT). The screen draws its frame at content height — App returns
//! `<ReembedScreen/>` outside the full-height box — so the footer follows the
//! body rather than sitting on the window's last row.

use super::canvas::Canvas;
use super::frame::{draw_frame, FooterKey, FrameSpec};
use super::layout::truncate_ellipsis;
use super::system::wrap_words;
use super::theme::*;

/// The live state of one re-embed job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReembedState {
    pub done: u64,
    pub total: u64,
    pub path: String,
    pub errors: u64,
    pub finished: bool,
    pub error: Option<String>,
}

/// A proportional bar, expressed in cells (`barCells`).
pub fn bar_cells(done: u64, total: u64, cells: usize) -> (usize, usize) {
    if total == 0 {
        return (0, cells);
    }
    let ratio = done as f64 / total as f64;
    let filled = (ratio * cells as f64).round().max(0.0) as usize;
    let filled = filled.min(cells);
    (filled, cells - filled)
}

/// The elapsed / eta / errors row (`elapsed ${humanDuration(elapsed)}…`).
pub fn elapsed_line(elapsed_ms: f64, done: u64, total: u64, errors: u64) -> String {
    let rate = if done > 0 {
        elapsed_ms / done as f64
    } else {
        0.0
    };
    let eta = if rate > 0.0 && total > done {
        (total - done) as f64 * rate
    } else {
        0.0
    };
    let eta_text = if eta > 0.0 {
        format!(" · eta {}", human_duration(eta))
    } else {
        String::new()
    };
    format!(
        "elapsed {}{eta_text} · {errors} errors",
        human_duration(elapsed_ms)
    )
}

const FOOTER: [FooterKey; 2] = [
    FooterKey {
        icon: Some(BADGE_BACKGROUND),
        key: "b",
        label: "Run in background",
    },
    FooterKey {
        icon: Some(BADGE_CANCEL),
        key: "ctrl+c",
        label: "Cancel (keeps what's done)",
    },
];

const KEEP_NOTE: &str =
    "Old vectors are kept until this finishes; recall stays on lexical in the meantime.";

const BAR_CELLS: usize = 40;

/// Render the re-embed job screen into a fresh `cols` x `rows` canvas.
///
/// `elapsed_ms` is `Date.now() - startedAt` in the TS component, passed in so
/// the render is pure.
pub fn render_reembed(
    space: &str,
    state: &ReembedState,
    elapsed_ms: f64,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let width = cols.saturating_sub(2);

    // Lay the body out first so the frame can be drawn at content height.
    let mut y = 2usize;
    let bar_y = y;
    y += 2; // marginTop 1 on the elapsed row
    let elapsed_y = y;
    y += 1;
    let path_y = y;
    y += 1;
    y += 1; // marginTop 1 on the old-vectors note
    let note_lines = wrap_words(KEEP_NOTE, width);
    let note_y = y;
    y += note_lines.len();

    let error_lines = match &state.error {
        Some(e) if !e.is_empty() => {
            y += 1; // marginTop 1 on the error row
            let lines = wrap_words(e, width);
            let error_y = y;
            y += lines.len();
            Some((error_y, lines))
        }
        _ => None,
    };

    // The reserved notice row sits at `y`; the footer one below it.
    let footer_row = y + 1;
    let spec = FrameSpec {
        title: &["re-embedding"],
        status: Some(space.to_string()),
        status_color: None,
        footer: &FOOTER,
    };
    let body = draw_frame(&mut canvas, footer_row.saturating_add(2), &spec, version);
    let left = body.left;

    // The bar: `theme.accent` filled run, `theme.dim` empty run, plain counter.
    let (filled, empty) = bar_cells(state.done, state.total, BAR_CELLS);
    canvas.put_styled(left, bar_y, &"█".repeat(filled), accent_style());
    canvas.put_styled(left + filled, bar_y, &"░".repeat(empty), dim_style());
    canvas.put(
        left + filled + empty,
        bar_y,
        &format!(
            "   {} / {}",
            human_count(Some(state.done)),
            human_count(Some(state.total))
        ),
    );

    canvas.put_styled(
        left,
        elapsed_y,
        &elapsed_line(elapsed_ms, state.done, state.total, state.errors),
        dim_style(),
    );
    canvas.put_styled(
        left,
        path_y,
        &truncate_ellipsis(&state.path, width),
        dim_style(),
    );
    for (i, line) in note_lines.iter().enumerate() {
        canvas.put_styled(left, note_y + i, line, dim_style());
    }
    if let Some((error_y, lines)) = error_lines {
        for (i, line) in lines.iter().enumerate() {
            canvas.put_styled(left, error_y + i, line, bad_style());
        }
    }
    canvas
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERSION: &str = "0.1.0-dev";
    const SPACE: &str = "openai/text-embedding-3-small";

    fn mid() -> ReembedState {
        ReembedState {
            done: 1234,
            total: 5678,
            path: "/home/u/.local/share/phantombot/memory-index/alice.sqlite".to_string(),
            errors: 2,
            finished: false,
            error: None,
        }
    }

    fn assert_rows(canvas: &Canvas, expected: &[(usize, &str)]) {
        for (y, line) in expected {
            assert_eq!(&canvas.line(*y), line, "row {y}");
        }
    }

    #[test]
    fn mid_job_frame_matches_the_ink_render() {
        let canvas = render_reembed(SPACE, &mid(), 161_000.0, VERSION, 100, 40);
        assert_rows(
            &canvas,
            &[
                (0, " phantombot v0.1.0-dev ▸ re-embedding                                 openai/text-embedding-3-small"),
                (1, ""),
                (2, " █████████░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░   1,234 / 5,678"),
                (3, ""),
                (4, " elapsed 2m 41s · eta 9m 40s · 2 errors"),
                (5, " /home/u/.local/share/phantombot/memory-index/alice.sqlite"),
                (6, ""),
                (7, " Old vectors are kept until this finishes; recall stays on lexical in the meantime."),
                (8, ""),
                (9, " ⇥ b Run in background ✗ ctrl+c Cancel (keeps what's done)"),
            ],
        );
        // The screen is content-height: nothing below the footer.
        for y in 10..40 {
            assert_eq!(canvas.line(y), "", "row {y} should be blank");
        }
    }

    #[test]
    fn zero_total_has_an_empty_bar_and_no_eta() {
        let state = ReembedState {
            done: 0,
            total: 0,
            path: "/a/b.sqlite".to_string(),
            errors: 0,
            finished: false,
            error: None,
        };
        let canvas = render_reembed(SPACE, &state, 161_000.0, VERSION, 100, 40);
        assert_rows(
            &canvas,
            &[
                (2, " ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░   0 / 0"),
                (4, " elapsed 2m 41s · 0 errors"),
                (5, " /a/b.sqlite"),
                (
                    9,
                    " ⇥ b Run in background ✗ ctrl+c Cancel (keeps what's done)",
                ),
            ],
        );
    }

    #[test]
    fn finished_job_fills_the_bar_and_drops_the_eta() {
        let mut state = mid();
        state.done = 5678;
        state.errors = 0;
        state.finished = true;
        let canvas = render_reembed(SPACE, &state, 161_000.0, VERSION, 100, 40);
        assert_rows(
            &canvas,
            &[
                (
                    2,
                    " ████████████████████████████████████████   5,678 / 5,678",
                ),
                (4, " elapsed 2m 41s · 0 errors"),
                (
                    9,
                    " ⇥ b Run in background ✗ ctrl+c Cancel (keeps what's done)",
                ),
            ],
        );
    }

    #[test]
    fn error_job_wraps_the_path_pushes_the_footer_and_shows_the_error() {
        let state = ReembedState {
            done: 10,
            total: 40,
            path: format!(
                "/a/very/long/path/that/keeps/going/{}.sqlite",
                "x".repeat(120)
            ),
            errors: 3,
            finished: false,
            error: Some("openai API key rejected (401)".to_string()),
        };
        let canvas = render_reembed(SPACE, &state, 161_000.0, VERSION, 100, 40);
        let long = format!(
            " /a/very/long/path/that/keeps/going/{}…",
            "x".repeat(97 - "/a/very/long/path/that/keeps/going/".len())
        );
        assert_rows(
            &canvas,
            &[
                (2, " ██████████░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░   10 / 40"),
                (4, " elapsed 2m 41s · eta 8m 03s · 3 errors"),
                (5, &long),
                (7, " Old vectors are kept until this finishes; recall stays on lexical in the meantime."),
                (8, ""),
                (9, " openai API key rejected (401)"),
                (10, ""),
                (11, " ⇥ b Run in background ✗ ctrl+c Cancel (keeps what's done)"),
            ],
        );
        assert_eq!(canvas.line(5).chars().count(), 99);
    }

    #[test]
    fn the_ansi_frame_styles_the_reembed_job() {
        let canvas = render_reembed(SPACE, &mid(), 161_000.0, VERSION, 100, 40);
        // Filled bar cells are accent, the remaining cells dim, the counter
        // plain.
        let bar = canvas.ansi_line(2);
        assert!(bar.contains("\x1b[0;36m█████████\x1b[0;90m░░░░░░░░░"));
        assert!(bar.contains("\x1b[0m   1,234 / 5,678"));
        // Elapsed/eta/errors, the path and the keep note are dim.
        assert!(canvas
            .ansi_line(4)
            .contains("\x1b[0;90melapsed 2m 41s · eta 9m 40s · 2 errors"));
        assert!(canvas
            .ansi_line(5)
            .contains("\x1b[0;90m/home/u/.local/share/phantombot/memory-index/alice.sqlite"));
        assert!(canvas
            .ansi_line(7)
            .contains("\x1b[0;90mOld vectors are kept until this finishes"));
        // The error row is bad (red); the footer keeps its bar palette.
        let errored = ReembedState {
            error: Some("openai API key rejected (401)".to_string()),
            ..mid()
        };
        let canvas = render_reembed(SPACE, &errored, 161_000.0, VERSION, 100, 40);
        assert!(canvas
            .ansi_line(9)
            .contains("\x1b[0;31mopenai API key rejected (401)"));
        assert!(canvas.ansi_line(11).contains("\x1b[0;30;100m"));
    }

    #[test]
    fn bar_cells_rounds_and_clamps_like_ts() {
        assert_eq!(bar_cells(1234, 5678, 40), (9, 31));
        assert_eq!(bar_cells(0, 0, 40), (0, 40));
        assert_eq!(bar_cells(5678, 5678, 40), (40, 0));
        assert_eq!(bar_cells(10, 40, 40), (10, 30));
        assert_eq!(bar_cells(5, 10, 3), (2, 1));
        // A total that lags behind `done` cannot overflow the bar.
        assert_eq!(bar_cells(9, 8, 40), (40, 0));
    }
}
