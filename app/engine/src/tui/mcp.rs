//! Screen 6 — the persona's MCP servers (`src/tui/screens/Mcp.tsx`), R8.
//!
//! A registry list first, health second: the server table (server, transport,
//! auth, status) with a selected-row glyph, the empty-state hint and the
//! anchored detail panel for the row under the cursor. Rendered as text into a
//! [`Canvas`]; the golden `app/tui-frames/mcp-servers.txt` (100x40) is the
//! contract.

use super::canvas::{Canvas, Style};
use super::frame::{draw_frame, rule, FooterKey, FrameSpec};
use super::layout::{put_cell_styled, truncate, Slot};
use super::system::wrap_words;
use super::theme::*;

/// Probe state of one row; `unknown` = not probed yet, not "broken".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpProbeStatus {
    Unknown,
    Probing,
    Ok,
    Bad,
}

/// One row of the MCP server table (`McpServerRow`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerRow {
    pub name: String,
    pub transport: String,
    pub auth: Option<String>,
    /// Command line (stdio) or endpoint URL (http) — what the entry points at.
    pub target: Option<String>,
    pub tools: Option<u32>,
    pub status: McpProbeStatus,
    pub detail: Option<String>,
    /// Vault keys this entry references, shown in the delete confirm.
    pub secrets: Vec<String>,
}

/// `statusCell`: the status column text for one row.
pub fn status_cell(row: &McpServerRow) -> String {
    match row.status {
        McpProbeStatus::Probing => "probing…".to_string(),
        McpProbeStatus::Unknown => "— not probed".to_string(),
        McpProbeStatus::Ok => {
            format!(
                "{GLYPH_OK} {}",
                row.detail.as_deref().unwrap_or("reachable")
            )
        }
        McpProbeStatus::Bad => {
            format!(
                "{GLYPH_BAD} {}",
                row.detail.as_deref().unwrap_or("unreachable")
            )
        }
    }
}

/// `statusCell().colour`: probing and unknown are dim, ok green, bad red.
pub fn status_style(row: &McpServerRow) -> Style {
    match row.status {
        McpProbeStatus::Probing | McpProbeStatus::Unknown => dim_style(),
        McpProbeStatus::Ok => ok_style(),
        McpProbeStatus::Bad => bad_style(),
    }
}

/// `useInput` key class for this screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpKey {
    Escape,
    LeftArrow,
    UpArrow,
    DownArrow,
    Char(char),
    Other,
}

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAction {
    Back,
    /// Move the cursor to this index (the screen owns `cursor`).
    Cursor(i32),
    Test(String),
    TestAll,
    Delete(String),
}

/// `Math.min(cursor, Math.max(0, servers.length - 1))`.
pub fn effective_index(cursor: i32, len: usize) -> i32 {
    cursor.min((len as i32 - 1).max(0))
}

/// The row under the cursor, if the list is non-empty.
pub fn current_at(servers: &[McpServerRow], cursor: i32) -> Option<&McpServerRow> {
    let index = effective_index(cursor, servers.len());
    if index < 0 {
        return None;
    }
    servers.get(index as usize)
}

/// Apply one keypress exactly as `Mcp.tsx`'s `useInput` does.
pub fn apply_key(key: McpKey, servers: &[McpServerRow], cursor: i32) -> Option<McpAction> {
    let index = effective_index(cursor, servers.len());
    let current = current_at(servers, cursor);
    match key {
        McpKey::Escape | McpKey::LeftArrow => Some(McpAction::Back),
        McpKey::UpArrow => Some(McpAction::Cursor((index - 1).max(0))),
        McpKey::DownArrow => {
            let last = servers.len() as i32 - 1;
            Some(McpAction::Cursor((index + 1).min(last)))
        }
        McpKey::Char('t') => current.map(|row| McpAction::Test(row.name.clone())),
        McpKey::Char('a') => Some(McpAction::TestAll),
        McpKey::Char('d') => current.map(|row| McpAction::Delete(row.name.clone())),
        McpKey::Char(_) | McpKey::Other => None,
    }
}

const FOOTER: [FooterKey; 5] = [
    FooterKey {
        icon: Some(BADGE_MOVE),
        key: "↑↓",
        label: "Move",
    },
    FooterKey {
        icon: Some(BADGE_TEST),
        key: "t",
        label: "Test",
    },
    FooterKey {
        icon: Some(BADGE_RUN),
        key: "a",
        label: "Test all",
    },
    FooterKey {
        icon: Some(BADGE_UNSET),
        key: "d",
        label: "Delete",
    },
    FooterKey {
        icon: Some(BADGE_BACK),
        key: "esc",
        label: "Back",
    },
];

const EMPTY_HINT: &str =
    "No MCP servers registered. `phantombot mcp help` walks through adding one.";

/// Render the MCP servers screen into a fresh `cols` x `rows` canvas.
pub fn render_mcp(
    persona_name: &str,
    servers: &[McpServerRow],
    cursor: i32,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let spec = FrameSpec {
        title: &["phantombot", persona_name, "mcp"],
        status: None,
        status_color: None,
        footer: &FOOTER,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    // Table header: a 2-column lead-in then fixed server/transport/auth boxes
    // and the status column filling the rest.
    rule(&mut canvas, &body, y);
    y += 1;
    let col = |x: usize, w: usize| Slot { x, width: w };
    let server_slot = col(2, 18);
    let transport_slot = col(20, 10);
    let auth_slot = col(30, 10);
    let status_slot = col(40, width.saturating_sub(40));
    put_cell_styled(&mut canvas, left, y, server_slot, "server", dim_style());
    put_cell_styled(
        &mut canvas,
        left,
        y,
        transport_slot,
        "transport",
        dim_style(),
    );
    put_cell_styled(&mut canvas, left, y, auth_slot, "auth", dim_style());
    put_cell_styled(&mut canvas, left, y, status_slot, "status", dim_style());
    y += 1;
    rule(&mut canvas, &body, y);
    y += 1;

    // Bottom-anchored detail panel for the row under the cursor.
    let current = current_at(servers, cursor);
    let detail_rows = current
        .map(|row| 2 + usize::from(!row.secrets.is_empty()))
        .unwrap_or(0);
    let detail_y = body.bottom.saturating_sub(detail_rows);

    if servers.is_empty() {
        for line in wrap_words(EMPTY_HINT, width) {
            if y >= detail_y {
                break;
            }
            canvas.put_styled(left, y, &truncate(&line, width), dim_style());
            y += 1;
        }
    } else {
        let index = effective_index(cursor, servers.len());
        for (i, row) in servers.iter().enumerate() {
            if y >= detail_y {
                break;
            }
            let selected = i as i32 == index;
            canvas.put_styled(
                left,
                y,
                if selected { GLYPH_SELECTED } else { " " },
                selectable_pointer_style(selected),
            );
            // `bold={i === index} color={i === index ? "whiteBright" : undefined}`
            // — an unselected server name carries NO fg colour.
            let name_style = if selected {
                row_label_style(true)
            } else {
                Style::new()
            };
            put_cell_styled(&mut canvas, left, y, server_slot, &row.name, name_style);
            put_cell_styled(
                &mut canvas,
                left,
                y,
                transport_slot,
                &row.transport,
                dim_style(),
            );
            put_cell_styled(
                &mut canvas,
                left,
                y,
                auth_slot,
                row.auth.as_deref().unwrap_or("none"),
                dim_style(),
            );
            put_cell_styled(
                &mut canvas,
                left,
                y,
                status_slot,
                &status_cell(row),
                status_style(row),
            );
            // Selectable's `fullWidth` fill spans the row UNDER the text.
            if selected {
                canvas.paint_bg(left, y, width, COLOR_ROW);
            }
            y += 1;
        }
    }

    if let Some(row) = current {
        let panel_y = detail_y;
        rule(&mut canvas, &body, panel_y);
        canvas.put_styled(
            left,
            panel_y + 1,
            &truncate(row.target.as_deref().unwrap_or(""), width),
            dim_style(),
        );
        if !row.secrets.is_empty() {
            let vault = format!("vault: {}", row.secrets.join(", "));
            canvas.put_styled(left, panel_y + 2, &truncate(&vault, width), dim_style());
        }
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

    fn row(
        name: &str,
        transport: &str,
        auth: Option<&str>,
        status: McpProbeStatus,
    ) -> McpServerRow {
        McpServerRow {
            name: name.to_string(),
            transport: transport.to_string(),
            auth: auth.map(|s| s.to_string()),
            target: None,
            tools: None,
            status,
            detail: None,
            secrets: vec![],
        }
    }

    #[test]
    fn mcp_frame_matches_the_ink_golden() {
        let canvas = render_mcp("alice", &[], 0, VERSION, 100, 40);
        let want: Vec<String> = golden("mcp-servers")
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
    fn the_ansi_frame_styles_the_mcp_table() {
        let mut first = row("github", "stdio", Some("token"), McpProbeStatus::Ok);
        first.target = Some("npx -y @modelcontextprotocol/server-github".to_string());
        first.secrets = vec!["GITHUB_TOKEN".to_string()];
        let servers = vec![
            first,
            row("docs", "http", None, McpProbeStatus::Bad),
            row("notes", "stdio", Some("token"), McpProbeStatus::Probing),
        ];
        let canvas = render_mcp("alice", &servers, 0, VERSION, 100, 40);

        // Column headers are dim (`theme.dim`).
        let head = canvas.ansi_line(3);
        assert!(head.contains("\x1b[0;90mserver"));
        assert!(head.contains("\x1b[0;90mtransport"));
        assert!(head.contains("\x1b[0;90mauth"));
        assert!(head.contains("\x1b[0;90mstatus"));

        // The selected row: full-width blackBright fill, accent bold pointer,
        // bold whiteBright name, dim transport/auth, green ok status.
        let selected = canvas.ansi_line(5);
        assert!(selected.contains("\x1b[0;1;36;100m▸"));
        assert!(selected.contains("\x1b[0;1;97;100mgithub"));
        assert!(selected.contains("\x1b[0;90;100mstdio"));
        assert!(selected.contains("\x1b[0;90;100mtoken"));
        assert!(selected.contains("\x1b[0;32;100m✓ reachable"));
        assert!(selected.ends_with(" \x1b[0m"));

        // An unselected name carries NO fg colour (`Mcp.tsx:127`
        // `color={i === index ? "whiteBright" : undefined}`), with the red bad
        // status and dim transport/auth.
        let bad = canvas.ansi_line(6);
        assert!(bad.contains("\x1b[0m docs"));
        assert!(!bad.contains("0;37m"));
        assert!(bad.contains("\x1b[0;90mhttp"));
        assert!(bad.contains("\x1b[0;90mnone"));
        assert!(bad.contains("\x1b[0;31m✗ unreachable"));

        // Unknown/probing are dim.
        assert!(canvas.ansi_line(7).contains("\x1b[0;90mprobing…"));

        // The detail panel (target + vault) is dim.
        assert!(canvas
            .ansi_line(35)
            .contains("\x1b[0;90mnpx -y @modelcontextprotocol/server-github"));
        assert!(canvas
            .ansi_line(36)
            .contains("\x1b[0;90mvault: GITHUB_TOKEN"));
    }

    #[test]
    fn status_cell_labels_each_probe_state() {
        let mut r = row("github", "stdio", None, McpProbeStatus::Unknown);
        assert_eq!(status_cell(&r), "— not probed");
        r.status = McpProbeStatus::Probing;
        assert_eq!(status_cell(&r), "probing…");
        r.status = McpProbeStatus::Ok;
        assert_eq!(status_cell(&r), "✓ reachable");
        r.detail = Some("12 tools".to_string());
        assert_eq!(status_cell(&r), "✓ 12 tools");
        r.status = McpProbeStatus::Bad;
        r.detail = None;
        assert_eq!(status_cell(&r), "✗ unreachable");
        r.detail = Some("timed out".to_string());
        assert_eq!(status_cell(&r), "✗ timed out");
    }

    #[test]
    fn keys_map_to_actions_like_the_screen() {
        let servers = vec![
            row("github", "stdio", Some("token"), McpProbeStatus::Ok),
            row("docs", "http", None, McpProbeStatus::Unknown),
        ];
        assert_eq!(
            apply_key(McpKey::Escape, &servers, 0),
            Some(McpAction::Back)
        );
        assert_eq!(
            apply_key(McpKey::LeftArrow, &servers, 0),
            Some(McpAction::Back)
        );
        assert_eq!(
            apply_key(McpKey::UpArrow, &servers, 0),
            Some(McpAction::Cursor(0))
        );
        assert_eq!(
            apply_key(McpKey::DownArrow, &servers, 1),
            Some(McpAction::Cursor(1))
        );
        assert_eq!(
            apply_key(McpKey::Char('t'), &servers, 1),
            Some(McpAction::Test("docs".to_string()))
        );
        assert_eq!(
            apply_key(McpKey::Char('a'), &servers, 0),
            Some(McpAction::TestAll)
        );
        assert_eq!(
            apply_key(McpKey::Char('d'), &servers, 0),
            Some(McpAction::Delete("github".to_string()))
        );
        assert_eq!(apply_key(McpKey::Char('q'), &servers, 0), None);
        // A key that is not one of the MCP shortcuts at all (the host key map
        // sends a paste chunk here).
        assert_eq!(apply_key(McpKey::Other, &servers, 0), None);

        // An empty list has no current row: t/d do nothing, a still probes all.
        assert_eq!(apply_key(McpKey::Char('t'), &[], 0), None);
        assert_eq!(apply_key(McpKey::Char('d'), &[], 0), None);
        assert_eq!(
            apply_key(McpKey::Char('a'), &[], 0),
            Some(McpAction::TestAll)
        );
    }

    #[test]
    fn cursor_clamps_past_the_end_after_a_delete() {
        let servers = vec![row("github", "stdio", None, McpProbeStatus::Ok)];
        assert_eq!(effective_index(5, servers.len()), 0);
        assert_eq!(
            current_at(&servers, 5).map(|r| r.name.as_str()),
            Some("github")
        );
        assert_eq!(effective_index(0, 0), 0);
        assert!(current_at(&[], 0).is_none());
    }

    #[test]
    fn server_rows_align_with_the_header_columns() {
        let mut first = row("github", "stdio", Some("token"), McpProbeStatus::Ok);
        first.target = Some("npx -y @modelcontextprotocol/server-github".to_string());
        first.secrets = vec!["GITHUB_TOKEN".to_string()];
        let servers = vec![first, row("docs", "http", None, McpProbeStatus::Unknown)];
        let canvas = render_mcp("alice", &servers, 0, VERSION, 100, 40);
        let cols: Vec<char> = canvas.line(3).chars().collect();
        // Header: server at 3, transport at 21, auth at 31, status at 41.
        assert_eq!(cols[3..9].iter().collect::<String>(), "server");
        assert_eq!(cols[21..30].iter().collect::<String>(), "transport");
        assert_eq!(cols[31..35].iter().collect::<String>(), "auth");
        assert_eq!(cols[41..47].iter().collect::<String>(), "status");

        let first_row: Vec<char> = canvas.line(5).chars().collect();
        assert_eq!(first_row[1], '▸');
        assert_eq!(first_row[3..9].iter().collect::<String>(), "github");
        assert_eq!(first_row[21..26].iter().collect::<String>(), "stdio");
        assert_eq!(first_row[31..36].iter().collect::<String>(), "token");
        assert_eq!(first_row[41], '✓');
        let second_row: Vec<char> = canvas.line(6).chars().collect();
        assert_eq!(second_row[1], ' ');
        assert_eq!(second_row[3..7].iter().collect::<String>(), "docs");
        assert_eq!(second_row[31..35].iter().collect::<String>(), "none");
        assert_eq!(second_row[41], '—');

        // Detail panel is anchored to the bottom of the body: rule at 34,
        // the target at 35, then the vault line in the last body row (36).
        assert!(canvas.line(34).starts_with(" ─"));
        assert_eq!(
            canvas.line(35),
            " npx -y @modelcontextprotocol/server-github"
        );
        assert_eq!(canvas.line(36), " vault: GITHUB_TOKEN");
        assert_eq!(canvas.line(37), "");
    }
}
