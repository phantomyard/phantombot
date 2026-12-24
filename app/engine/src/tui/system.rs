//! Screen 6 — the System screen (`src/tui/screens/System.tsx`), R8.
//!
//! The overview tab: the SERVICES table (daemon, heartbeat, tick) with the
//! cross-platform runtime state, the footnote and the key-hint footer.
//! Rendered as text into a [`Canvas`]; the golden
//! `app/tui-frames/system.txt` (100x40) is the contract.

use super::canvas::{Canvas, Style};
use super::frame::{
    draw_footer_hints, draw_frame, rule, FooterHint, FooterKey, FrameSpec, FRAME_CHROME_ROWS,
};
use super::layout::{pct_row, put_cell_styled, resolve_row, truncate_ellipsis, wrap_text};
use super::log_buffer::LogLine;
use super::log_sources::LogSource;
use super::log_viewport::{max_offset, nudge_offset, tail_viewport};
use super::markdown::text_width;
use super::theme::*;
use crate::cli::js_number_string;
use crate::js;
use crate::localtime;
use crate::paths;
use crate::timer_health;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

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

/// The persona fields `systemSnapshot()` reads from `PersonaSnapshot`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotPersona {
    pub name: String,
    pub is_default: bool,
    pub autostart: bool,
    /// `memory.dbPath`: the persona's memory sqlite, where `tasks` and
    /// `task_runs` live.
    pub memory_db_path: String,
}

/// The host fields `systemSnapshot()` reads from `HostSnapshot`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemHostSnapshot {
    /// `None` = the service manager gave no answer.
    pub service_active: Option<bool>,
    pub personas: Vec<SnapshotPersona>,
}

/// `taskSummary`: the soonest `next_run_at` across personas, the error count
/// and the recent ok/error history (oldest first) of the last 12 runs.
struct TaskSummary {
    next: Option<String>,
    failures: u64,
    history: Vec<u8>,
}

fn task_summary(host: &SystemHostSnapshot) -> TaskSummary {
    let mut next: Option<String> = None;
    let mut failures: u64 = 0;
    let mut history: Vec<u8> = Vec::new();
    for persona in &host.personas {
        let path = Path::new(&persona.memory_db_path);
        if !path.exists() {
            continue;
        }
        let Ok(conn) = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            continue;
        };
        // Missing/old task tables are unavailable data, never a broken TUI.
        // `next` is applied as soon as the tasks query succeeds — before the
        // task_runs read — so a missing task_runs table does not discard it,
        // matching the TS where the assignment sits between the two queries.
        let Ok(at) = conn.query_row::<Option<String>, _, _>(
            "SELECT MIN(next_run_at) AS at FROM tasks WHERE active = 1",
            [],
            |r| r.get(0),
        ) else {
            continue;
        };
        if let Some(at) = at {
            if !at.is_empty() && next.as_deref().is_none_or(|n| at.as_str() < n) {
                next = Some(at);
            }
        }
        let statuses = (|| -> rusqlite::Result<Vec<String>> {
            let mut stmt =
                conn.prepare("SELECT status FROM task_runs ORDER BY fired_at DESC LIMIT 12")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<String>>>()
        })();
        let Ok(statuses) = statuses else { continue };
        failures += statuses.iter().filter(|s| s.as_str() == "error").count() as u64;
        for status in statuses.iter().rev() {
            history.push(if status == "ok" { 1 } else { 0 });
        }
    }
    let len = history.len();
    if len > 12 {
        history.drain(..len - 12);
    }
    TaskSummary {
        next,
        failures,
        history,
    }
}

/// `systemSnapshot` (`src/tui/systemSnapshot.ts`) against the host's XDG
/// state dir.
pub fn system_snapshot(host: &SystemHostSnapshot, now_ms: f64) -> SystemSnapshot {
    system_snapshot_in(host, now_ms, &paths::xdg_state_home().join("phantombot"))
}

/// `systemSnapshot` against an explicit state dir (where the timer markers
/// live) so the builder can be tested off the host.
pub fn system_snapshot_in(
    host: &SystemHostSnapshot,
    now_ms: f64,
    state_dir: &Path,
) -> SystemSnapshot {
    let heartbeats: Vec<timer_health::TimerLastFired> = host
        .personas
        .iter()
        .filter(|p| p.autostart)
        .map(|p| {
            timer_health::load_persona_heartbeat_last_fired_in(
                state_dir,
                &p.name,
                p.is_default,
                now_ms,
            )
        })
        .collect();
    let mut heartbeat_age: Option<f64> = None;
    let mut heartbeat_runs: u64 = 0;
    for h in &heartbeats {
        if let Some(age) = h.age_minutes {
            heartbeat_age = Some(match heartbeat_age {
                Some(oldest) => oldest.max(age),
                None => 0.0_f64.max(age),
            });
        }
        heartbeat_runs += h.runs.unwrap_or(0);
    }
    let heartbeat_last = heartbeats
        .iter()
        .filter_map(|h| h.iso.as_deref())
        .filter(|iso| !iso.is_empty())
        .min()
        .map(str::to_string);
    let tick = timer_health::load_last_fired(&state_dir.join("tick.last-fired"), now_ms);
    let tasks = task_summary(host);

    let daemon = ServiceMetric {
        id: "daemon".to_string(),
        state: match host.service_active {
            None => SystemState::Unavailable,
            Some(true) => SystemState::Running,
            Some(false) => SystemState::Failed,
        },
        detail: match host.service_active {
            None => "service state unavailable".to_string(),
            Some(true) => "listener service active".to_string(),
            Some(false) => "listener service stopped".to_string(),
        },
        last: None,
        next: None,
        runs: None,
        failures: None,
        history: Vec::new(),
    };

    let heartbeat = ServiceMetric {
        id: "heartbeat".to_string(),
        state: match heartbeat_age {
            None => SystemState::Unavailable,
            Some(age) if age > timer_health::HEARTBEAT_STALE_MINUTES => SystemState::Delayed,
            Some(_) => SystemState::Healthy,
        },
        detail: match heartbeat_age {
            None => "no fire marker".to_string(),
            Some(age) => format!(
                "{}m since oldest served persona fired",
                js_number_string(age)
            ),
        },
        last: heartbeat_last,
        next: None,
        // `heartbeatRuns || undefined`: a zero total is omitted.
        runs: if heartbeat_runs > 0 {
            Some(heartbeat_runs)
        } else {
            None
        },
        failures: None,
        history: heartbeats
            .iter()
            .map(|h| match h.age_minutes {
                Some(age) if age <= timer_health::HEARTBEAT_STALE_MINUTES => 1,
                _ => 0,
            })
            .collect(),
    };

    let tick_metric = ServiceMetric {
        id: "tick".to_string(),
        state: match tick.age_minutes {
            None => SystemState::Unavailable,
            Some(age) if age > timer_health::TICK_STALE_MINUTES => SystemState::Delayed,
            Some(_) if tasks.failures > 0 => SystemState::Failed,
            Some(_) => SystemState::Healthy,
        },
        detail: match tick.age_minutes {
            None => "no fire marker".to_string(),
            Some(age) => format!("{}m since scheduler fired", js_number_string(age)),
        },
        last: tick.iso,
        next: tasks.next,
        runs: tick.runs,
        failures: Some(tasks.failures),
        history: tasks.history,
    };

    SystemSnapshot {
        services: vec![daemon, heartbeat, tick_metric],
        captured_at: js::iso(now_ms),
    }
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

/// `shortTime`: the reading as local wall-clock `hh:mm AM/PM`
/// (`toLocaleTimeString` with hour and minute), or `—` when absent/unreadable.
/// Date parsing follows [`js::parse_iso`]'s forms.
pub fn short_time(value: Option<&str>) -> String {
    let Some(value) = value else {
        return "—".to_string();
    };
    let Some(ms) = js::parse_iso(value) else {
        return "—".to_string();
    };
    localtime::clock_local(ms as i64)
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
/// `stateColor` in `System.tsx`: the state cell's colour per runtime state.
fn state_style(state: SystemState) -> Style {
    match state {
        SystemState::Healthy | SystemState::Running => ok_style(),
        SystemState::Delayed => warn_style(),
        SystemState::Failed => bad_style(),
        SystemState::Unavailable => dim_style(),
    }
}

/// `LEVEL_COLOR` in `System.tsx`: the level cell's colour per log level.
fn level_style(level: &str) -> Style {
    match level {
        "error" => bad_style(),
        "warn" => warn_style(),
        "info" => ok_style(),
        _ => dim_style(),
    }
}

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
        status_color: None,
        footer: &FOOTER,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    // SERVICES heading with the cross-platform note right-aligned.
    canvas.put_styled(left, y, "SERVICES", accent_style().bold());
    let note = "cross-platform runtime state";
    let note_len = note.chars().count();
    canvas.put_styled(left + width.saturating_sub(note_len), y, note, dim_style());
    y += 1;
    rule(&mut canvas, &body, y);
    y += 1;

    // Column header row: shares of the body width, shrinking if they overflow.
    let bases: Vec<f64> = ROW_PCTS.iter().map(|p| width as f64 * p).collect();
    let slots = resolve_row(width as f64, &bases, true);
    for (slot, label) in slots.iter().zip(HEADERS.iter()) {
        put_cell_styled(&mut canvas, left, y, *slot, label, dim_style());
    }
    y += 1;
    rule(&mut canvas, &body, y);
    y += 1;

    // One row per service.
    for service in &snapshot.services {
        let state_text = format!("{} {}", service.state.glyph(), service.state.label());
        // The detail cell is `<Text wrap="truncate">`: a value wider than the
        // column is cut with an ellipsis, never run into the next column.
        let detail = truncate_ellipsis(&one_row(&service.detail), slots[2].width);
        let texts = [
            service.id.clone(),
            state_text,
            detail,
            short_time(service.last.as_deref()),
            short_time(service.next.as_deref()),
            spark(&service.history),
        ];
        let spark_style = if service.failures.unwrap_or(0) > 0 {
            bad_style()
        } else {
            ok_style()
        };
        let styles = [
            Style::new().bold(),
            state_style(service.state),
            dim_style(),
            Style::new(),
            Style::new(),
            spark_style,
        ];
        for ((slot, text), style) in slots.iter().zip(texts.iter()).zip(styles.iter()) {
            put_cell_styled(&mut canvas, left, y, *slot, text, *style);
        }
        y += 1;
    }
    rule(&mut canvas, &body, y);
    y += 1;

    // Footnote, wrapped at the body width.
    for line in wrap_words(NOTE, width) {
        canvas.put_styled(left, y, &line, dim_style());
        y += 1;
    }

    canvas
}

/// Which tab the System screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SystemTab {
    #[default]
    Overview,
    Logs,
}

impl SystemTab {
    pub fn label(self) -> &'static str {
        match self {
            SystemTab::Overview => "overview",
            SystemTab::Logs => "logs",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            SystemTab::Overview => SystemTab::Logs,
            SystemTab::Logs => SystemTab::Overview,
        }
    }
}

/// `LogTimeRange` in `src/tui/screens/System.tsx`: how far back the log pane
/// looks. `All` is the default (#478): the pane reads durable sources where
/// the interesting line is usually older than the last hour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogTimeRange {
    M15,
    H1,
    H24,
    #[default]
    All,
}

impl LogTimeRange {
    pub fn label(self) -> &'static str {
        match self {
            LogTimeRange::M15 => "15m",
            LogTimeRange::H1 => "1h",
            LogTimeRange::H24 => "24h",
            LogTimeRange::All => "all",
        }
    }

    /// The window in milliseconds; `None` for `all` (JS `Infinity`).
    pub fn window_ms(self) -> Option<f64> {
        match self {
            LogTimeRange::M15 => Some(900_000.0),
            LogTimeRange::H1 => Some(3_600_000.0),
            LogTimeRange::H24 => Some(86_400_000.0),
            LogTimeRange::All => None,
        }
    }

    /// The next stop on `t` — `times = ["15m", "1h", "24h", "all"]`.
    pub fn next(self) -> Self {
        match self {
            LogTimeRange::M15 => LogTimeRange::H1,
            LogTimeRange::H1 => LogTimeRange::H24,
            LogTimeRange::H24 => LogTimeRange::All,
            LogTimeRange::All => LogTimeRange::M15,
        }
    }
}

/// `LogFilters` in `System.tsx`: the four selectors the log pane applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFilters {
    pub r#type: String,
    pub persona: String,
    pub time: LogTimeRange,
    pub text: String,
}

/// `filterLogs` in `System.tsx`: keep the lines matching every filter.
///
/// `now_ms` is the clock the time window is measured against; a line newer
/// than `now_ms` (clock skew) stays in the window, as in TS.
pub fn filter_logs(lines: &[LogLine], filters: &LogFilters, now_ms: f64) -> Vec<LogLine> {
    let needle = filters.text.to_lowercase();
    let window = filters.time.window_ms();
    lines
        .iter()
        .filter(|line| {
            (filters.r#type == "all" || line.r#type.as_deref() == Some(filters.r#type.as_str()))
                && (filters.persona == "all"
                    || line.persona.as_deref() == Some(filters.persona.as_str()))
                && match window {
                    Some(ms) => now_ms - line.at as f64 <= ms,
                    None => true,
                }
                && (needle.is_empty()
                    || format!("{} {}", line.msg, line.raw)
                        .to_lowercase()
                        .contains(&needle))
        })
        .cloned()
        .collect()
}

/// The `types` selector values (`["all", ...new Set(lines.map((l) =>
/// l.type).filter(Boolean))]`), in first-seen order.
pub fn log_types(lines: &[LogLine]) -> Vec<String> {
    let mut types = vec!["all".to_string()];
    for line in lines {
        if let Some(kind) = line.r#type.as_deref().filter(|kind| !kind.is_empty()) {
            if !types.iter().any(|seen| seen == kind) {
                types.push(kind.to_string());
            }
        }
    }
    types
}

/// The System screen's `useState` set (`System.tsx`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemLogState {
    pub tab: SystemTab,
    pub r#type: String,
    pub persona: String,
    pub time: LogTimeRange,
    pub text: String,
    pub search_focused: bool,
    pub source_idx: usize,
    /// Bumped by `r`; the host re-reads the source per value.
    pub reloads: u64,
    /// Lines above the tail; 0 = following the newest line.
    pub offset: i64,
}

impl Default for SystemLogState {
    fn default() -> Self {
        SystemLogState {
            tab: SystemTab::Overview,
            r#type: "all".to_string(),
            persona: "all".to_string(),
            time: LogTimeRange::All,
            text: String::new(),
            search_focused: false,
            source_idx: 0,
            reloads: 0,
            offset: 0,
        }
    }
}

impl SystemLogState {
    /// The filters the state currently names.
    pub fn filters(&self) -> LogFilters {
        LogFilters {
            r#type: self.r#type.clone(),
            persona: self.persona.clone(),
            time: self.time,
            text: self.text.clone(),
        }
    }
}

/// `bodyRows` in `System.tsx`: reserve the two scroll-marker rows only when
/// there is something to hide, so a stream that fits uses the whole window.
pub fn body_rows(filtered_len: usize, rows: i64) -> i64 {
    if filtered_len as i64 > rows {
        (rows - 2).max(1)
    } else {
        rows
    }
}

/// The key class this screen's `useInput` reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemKey {
    Escape,
    Tab,
    UpArrow,
    DownArrow,
    PageUp,
    PageDown,
    Home,
    End,
    Backspace,
    /// `key.delete` — reported apart from Backspace on some terminals; both
    /// erase the last character here, as in Ink.
    Delete,
    /// `key.return` (Enter).
    Return,
    /// A printable chunk (Ink's `char` argument) with Ink's `ctrl`/`meta`
    /// flags, which the screen ignores for text entry.
    Char {
        ch: String,
        ctrl: bool,
        meta: bool,
    },
    Other,
}

/// What a keypress asks the host to do. Everything else the handler does is
/// state mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemAction {
    Back,
    TabChanged(SystemTab),
}

/// What the screen's `useInput` closure reads from the render scope.
pub struct SystemKeyContext<'a> {
    /// `bodyRows` at the current render (see [`body_rows`]).
    pub body_rows: i64,
    /// `filtered.length` at the current render.
    pub filtered_len: i64,
    /// The `types` selector values (see [`log_types`]).
    pub types: &'a [String],
    /// `["all", ...props.personas]`.
    pub personas: &'a [String],
    /// `sources.length`.
    pub source_count: usize,
}

/// The next value on a cycling selector (`list[(list.indexOf(cur) + 1) %
/// list.length]`): a value not in the list lands on index 0, as `indexOf`
/// returns -1. `None` when the list is empty.
fn cycle(list: &[String], current: &str) -> Option<String> {
    if list.is_empty() {
        return None;
    }
    let index = list
        .iter()
        .position(|value| value == current)
        .map(|i| i as i64)
        .unwrap_or(-1);
    let next = ((index + 1).rem_euclid(list.len() as i64)) as usize;
    Some(list[next].clone())
}

/// Apply one keypress exactly as `System.tsx`'s `useInput` does.
///
/// The TS screen resets its scroll offset in a `useEffect` keyed on
/// `[source, type, persona, time, text, reloads]` — which only re-runs when a
/// value actually changes (React bails out of a same-value update). The
/// assignments below carry that reset with them, and skip it on the
/// same-value cases.
pub fn apply_key(
    state: &mut SystemLogState,
    key: SystemKey,
    ctx: &SystemKeyContext<'_>,
) -> Option<SystemAction> {
    // Scroll first, and before the search branch: arrows and page keys carry
    // no character, so a user mid-search still expects to look back through
    // the stream.
    if state.tab == SystemTab::Logs {
        let page = (ctx.body_rows - 1).max(1);
        match &key {
            SystemKey::UpArrow => {
                state.offset = nudge_offset(state.offset, 1, ctx.filtered_len, ctx.body_rows);
                return None;
            }
            SystemKey::DownArrow => {
                state.offset = nudge_offset(state.offset, -1, ctx.filtered_len, ctx.body_rows);
                return None;
            }
            SystemKey::PageUp => {
                state.offset = nudge_offset(state.offset, page, ctx.filtered_len, ctx.body_rows);
                return None;
            }
            SystemKey::PageDown => {
                state.offset = nudge_offset(state.offset, -page, ctx.filtered_len, ctx.body_rows);
                return None;
            }
            SystemKey::Home => {
                state.offset = max_offset(ctx.filtered_len, ctx.body_rows);
                return None;
            }
            SystemKey::End => {
                state.offset = 0;
                return None;
            }
            _ => {}
        }
    }
    // The focused search box owns the rest of the keyboard until Esc.
    if state.tab == SystemTab::Logs && state.search_focused {
        match key {
            SystemKey::Escape => state.search_focused = false,
            SystemKey::Backspace | SystemKey::Delete => {
                // `slice(0, -1)` drops one UTF-16 unit; pop drops one scalar.
                if state.text.pop().is_some() {
                    state.offset = 0;
                }
            }
            SystemKey::Char { ch, ctrl, meta } if !ctrl && !meta && !ch.is_empty() => {
                state.text.push_str(&ch);
                state.offset = 0;
            }
            _ => {}
        }
        return None;
    }
    match &key {
        SystemKey::Escape => return Some(SystemAction::Back),
        SystemKey::Tab => {
            state.tab = state.tab.toggled();
            return Some(SystemAction::TabChanged(state.tab));
        }
        SystemKey::Char { ch, .. } if ch == "o" || ch == "l" => {
            state.tab = state.tab.toggled();
            return Some(SystemAction::TabChanged(state.tab));
        }
        _ => {}
    }
    if state.tab != SystemTab::Logs {
        return None;
    }
    match key {
        SystemKey::Char { ch, .. } if ch == "/" => state.search_focused = true,
        SystemKey::Char { ch, .. } if ch == "v" => {
            if let Some(next) = cycle(ctx.types, &state.r#type) {
                if next != state.r#type {
                    state.r#type = next;
                    state.offset = 0;
                }
            }
        }
        SystemKey::Char { ch, .. } if ch == "p" => {
            if let Some(next) = cycle(ctx.personas, &state.persona) {
                if next != state.persona {
                    state.persona = next;
                    state.offset = 0;
                }
            }
        }
        SystemKey::Char { ch, .. } if ch == "t" => {
            state.time = state.time.next();
            state.offset = 0;
        }
        SystemKey::Char { ch, .. } if ch == "s" => {
            let next = if ctx.source_count > 0 {
                (state.source_idx + 1) % ctx.source_count
            } else {
                0
            };
            if next != state.source_idx {
                state.source_idx = next;
                state.offset = 0;
            }
        }
        SystemKey::Char { ch, .. } if ch == "r" => {
            state.reloads += 1;
            state.offset = 0;
        }
        SystemKey::Backspace | SystemKey::Delete => {
            if state.text.pop().is_some() {
                state.offset = 0;
            }
        }
        SystemKey::Char { ch, ctrl, meta } if !ctrl && !meta => {
            state.text.push_str(&ch);
            state.offset = 0;
        }
        _ => {}
    }
    None
}

/// The log pane's `timeOf`: local wall-clock `HH:MM:SS`.
fn time_of(at: i64) -> String {
    localtime::local_clock_hms(at)
}

/// The row budget the log pane gives its line window
/// (`viewportRows(size, 9 + frameChromeRows())` in `System.tsx`).
fn log_view_rows(rows: usize) -> usize {
    rows.saturating_sub(1)
        .saturating_sub(9 + FRAME_CHROME_ROWS)
        .max(1)
}

/// One footer hint formatted the way the key-hint bar prints it.
fn hint(icon: &str, key: &str, label: &str) -> FooterHint {
    FooterHint {
        icon: Some(icon.to_string()),
        key: key.to_string(),
        label: label.to_string(),
    }
}

/// The log pane's hint bar: the eight hints `System.tsx` lists, each
/// formatted `icon key label ` — they print LIVE values (source, type,
/// persona, time, scroll), so the bar is assembled here rather than as a
/// static [`FooterKey`] list and painted with the bar palette.
fn logs_hints(state: &SystemLogState, source_id: &str, following: bool) -> Vec<FooterHint> {
    let mut footer = Vec::new();
    footer.push(hint(
        BADGE_OPEN,
        if state.search_focused { "type" } else { "/" },
        if state.search_focused {
            "Search (esc done)"
        } else {
            "Search"
        },
    ));
    footer.push(hint(BADGE_HISTORY, "s", &format!("Source {source_id}")));
    footer.push(hint(BADGE_CHANGE, "v", &format!("Type {}", state.r#type)));
    footer.push(hint(
        BADGE_PHANTOMS,
        "p",
        &format!("Persona {}", state.persona),
    ));
    footer.push(hint(
        BADGE_HISTORY,
        "t",
        &format!("Time {}", state.time.label()),
    ));
    footer.push(hint(BADGE_CHANGE, "r", "Reload"));
    footer.push(hint(
        BADGE_HISTORY,
        "↑↓ pgup/pgdn",
        if following {
            "Scroll"
        } else {
            "Scroll (end = live)"
        },
    ));
    footer.push(hint(BADGE_BACK, "esc", "Back"));
    footer
}

/// The width of the level cell in a log row (`Box width={6}`).
const LEVEL_COLS: usize = 6;
/// The persona cell's share of the row (`Box width="14%"`).
const PERSONA_PCT: f64 = 0.14;
/// The time cell: `HH:MM:SS` plus the space the screen puts before the level.
const TIME_COLS: usize = 9;

/// Collapse embedded line breaks to ` ⏎ ` so a value stored in a cell cannot
/// open a second terminal row (`Frame.tsx`'s notice slot does the same:
/// `replace(/[\r\n\u2028\u2029]+/g, " ⏎ ")`). Log messages, personas,
/// locations and commands can all carry one.
fn one_row(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_break = false;
    for ch in text.chars() {
        if matches!(ch, '\r' | '\n' | '\u{2028}' | '\u{2029}') {
            if !in_break {
                out.push_str(" ⏎ ");
            }
            in_break = true;
        } else {
            in_break = false;
            out.push(ch);
        }
    }
    out
}

/// Render the System screen's logs tab (`tab === "logs"` in `System.tsx`)
/// into a fresh `cols` x `rows` canvas.
///
/// `lines` is the stream the source read; the filters in `state` and the
/// scroll `offset` are applied here the way the screen applies them, so the
/// status reading, the scroll markers and the visible slice can never
/// disagree with each other.
#[allow(clippy::too_many_arguments)]
pub fn render_system_logs(
    source: &LogSource,
    lines: &[LogLine],
    state: &SystemLogState,
    loading: bool,
    now_ms: f64,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let filtered = filter_logs(lines, &state.filters(), now_ms);
    let view_rows = log_view_rows(rows);
    let body_rows = body_rows(filtered.len(), view_rows as i64);
    let view = tail_viewport(filtered.len() as i64, body_rows, state.offset);
    let visible = &filtered[view.start..view.end];

    let mut status = format!(
        "{} · {}/{} · {}",
        source.label,
        filtered.len(),
        lines.len(),
        if view.following {
            "following".to_string()
        } else {
            format!("paused {} from live", view.below)
        }
    );
    if loading {
        status.push_str(" · reading…");
    }
    let spec = FrameSpec {
        title: &["phantombot", "system", "logs"],
        status: Some(status),
        status_color: None,
        footer: &[],
    };
    let mut canvas = Canvas::new(cols, rows);
    let body = draw_frame(&mut canvas, rows, &spec, version);

    draw_footer_hints(
        &mut canvas,
        rows,
        &logs_hints(state, source.id.as_str(), view.following),
    );

    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    // LOGS heading with the filter reading right-aligned.
    canvas.put_styled(left, y, "LOGS", accent_style().bold());
    let needle = if state.text.is_empty() {
        "—".to_string()
    } else {
        one_row(&state.text)
    };
    let filter = format!(
        "filter: {} {}",
        needle,
        if state.search_focused {
            "◂ typing"
        } else {
            "(/ to search)"
        }
    );
    // The needle is user-typed, so it can be longer than the row; clip it to
    // the columns left of the heading's own space so it never writes over
    // `LOGS` or past the body edge (Ink's `overflow="hidden"`).
    let filter_room = width.saturating_sub("LOGS".len() + 2).max(1);
    let filter = truncate_ellipsis(&filter, filter_room);
    let filter_len = text_width(&filter);
    canvas.put_styled(
        left + width.saturating_sub(filter_len),
        y,
        &filter,
        dim_style(),
    );
    y += 1;

    // Where the bytes live, always shown (`glyph.up` leads the row). Data text
    // is flattened to one row and cut with an ellipsis, the way Ink's
    // `wrap="truncate"` renders it.
    let location = one_row(&format!("{} {}", GLYPH_UP, source.location));
    if y < body.bottom {
        canvas.put_styled(left, y, &truncate_ellipsis(&location, width), dim_style());
    }
    y += 1;
    if !source.command.is_empty() && y < body.bottom {
        let command = one_row(&format!("  full stream: {}", source.command));
        canvas.put_styled(left, y, &truncate_ellipsis(&command, width), dim_style());
        y += 1;
    }
    if y < body.bottom {
        rule(&mut canvas, &body, y);
        y += 1;
    }

    if view.above > 0 && y < body.bottom {
        let marker = format!("▲ {} older — ↑/pgup, home for oldest", view.above);
        canvas.put_styled(left, y, &truncate_ellipsis(&marker, width), dim_style());
        y += 1;
    }

    if filtered.is_empty() {
        if y < body.bottom {
            let text = if loading {
                "Reading…".to_string()
            } else {
                format!(
                    "No lines from {} match these filters. 's' cycles source, 't' widens the time window.",
                    source.id.as_str()
                )
            };
            // Ink word-wraps the hint onto as many rows as the body holds.
            for row in wrap_text(&one_row(&text), width) {
                if y >= body.bottom {
                    break;
                }
                canvas.put_styled(left, y, &row, dim_style());
                y += 1;
            }
        }
    } else {
        // A log row: the clock (9), the level (6), the persona (14% of the
        // body) and the message filling the rest.
        //
        // Deliberate difference from the TypeScript box tree: the clock and
        // level cells keep their fixed widths here. Ink lets them shrink and
        // wrap onto a second row when the message is wide (`01:04:2` / `5`);
        // the window counts one row per line, so keeping them fixed reads
        // better and matches the row budget.
        let slots = pct_row(
            width as f64,
            (TIME_COLS + LEVEL_COLS) as f64,
            &[PERSONA_PCT],
        );
        let persona_slot = slots[1];
        let msg_x = left + persona_slot.x + persona_slot.width;
        let msg_w = width.saturating_sub(persona_slot.x + persona_slot.width);
        for line in visible {
            if y >= body.bottom {
                break;
            }
            canvas.put_styled(left, y, &format!("{} ", time_of(line.at)), dim_style());
            canvas.put_styled(
                left + TIME_COLS,
                y,
                &truncate_ellipsis(&one_row(&line.level), LEVEL_COLS),
                level_style(&line.level),
            );
            canvas.put_styled(
                left + persona_slot.x,
                y,
                &truncate_ellipsis(
                    &one_row(line.persona.as_deref().unwrap_or("host")),
                    persona_slot.width,
                ),
                dim_style(),
            );
            canvas.put(msg_x, y, &truncate_ellipsis(&one_row(&line.msg), msg_w));
            y += 1;
        }
    }

    if view.below > 0 && y < body.bottom {
        let marker = format!("▼ {} newer — ↓/pgdn, end to follow live", view.below);
        canvas.put_styled(left, y, &truncate_ellipsis(&marker, width), warn_style());
    }

    canvas
}

#[cfg(test)]
mod tests {
    use super::super::frame::footer_hint_text;
    use super::super::layout::truncate;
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
        let reading = short_time(Some(&snapshot.captured_at));
        assert!(
            actual.ends_with(&format!("sampled {reading}")),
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
    fn short_time_reads_local_clock_and_marks_absent() {
        let reading = short_time(Some("2026-12-22T03:15:00.000Z"));
        assert_eq!(
            reading,
            localtime::clock_local(js::parse_iso("2026-12-22T03:15:00.000Z").unwrap() as i64)
        );
        assert_eq!(reading.len(), 8, "{reading}");
        assert!(
            reading.ends_with(" AM") || reading.ends_with(" PM"),
            "{reading}"
        );
        assert_eq!(short_time(None), "—");
        assert_eq!(short_time(Some("")), "—");
        assert_eq!(short_time(Some("not-a-date")), "—");
        assert_eq!(
            short_time(Some("2026-12-22")),
            short_time(Some("2026-12-22T00:00:00Z"))
        );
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

    /// 2026-12-22T12:00:00.000Z.
    const NOW: f64 = 1_797_940_800_000.0;
    const MINUTE: f64 = 60_000.0;

    fn persona(name: &str, autostart: bool, db: &str) -> SnapshotPersona {
        SnapshotPersona {
            name: name.to_string(),
            is_default: false,
            autostart,
            memory_db_path: db.to_string(),
        }
    }

    fn by_id<'a>(snapshot: &'a SystemSnapshot, id: &str) -> &'a ServiceMetric {
        snapshot
            .services
            .iter()
            .find(|s| s.id == id)
            .unwrap_or_else(|| panic!("no service {id}"))
    }

    #[test]
    fn daemon_state_tracks_service_active() {
        let dir = tempfile::tempdir().unwrap();
        for (active, state, detail) in [
            (Some(true), SystemState::Running, "listener service active"),
            (Some(false), SystemState::Failed, "listener service stopped"),
            (None, SystemState::Unavailable, "service state unavailable"),
        ] {
            let host = SystemHostSnapshot {
                service_active: active,
                personas: vec![],
            };
            let snap = system_snapshot_in(&host, NOW, dir.path());
            let daemon = by_id(&snap, "daemon");
            assert_eq!(daemon.state, state);
            assert_eq!(daemon.detail, detail);
            assert!(daemon.last.is_none() && daemon.next.is_none());
            assert!(daemon.runs.is_none() && daemon.failures.is_none());
            assert!(daemon.history.is_empty());
            assert_eq!(snap.captured_at, "2026-12-22T12:00:00.000Z");
        }
    }

    #[test]
    fn no_markers_reads_unavailable_for_both_timers() {
        let dir = tempfile::tempdir().unwrap();
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![persona("ada", true, "/nonexistent/memory.sqlite")],
        };
        let snap = system_snapshot_in(&host, NOW, dir.path());
        let hb = by_id(&snap, "heartbeat");
        assert_eq!(hb.state, SystemState::Unavailable);
        assert_eq!(hb.detail, "no fire marker");
        assert_eq!(hb.last, None);
        // A total of zero runs is omitted, like `heartbeatRuns || undefined`.
        assert_eq!(hb.runs, None);
        assert_eq!(hb.history, vec![0]);
        let tick = by_id(&snap, "tick");
        assert_eq!(tick.state, SystemState::Unavailable);
        assert_eq!(tick.detail, "no fire marker");
        assert_eq!(tick.last, None);
        assert_eq!(tick.next, None);
        assert_eq!(tick.runs, None);
        assert_eq!(tick.failures, Some(0));
        assert!(tick.history.is_empty());
    }

    #[test]
    fn heartbeat_takes_the_oldest_autostart_persona() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        // ada fired 10m ago, ben 60m ago, cara is not autostart (its stale
        // marker must not count).
        timer_health::record_fired(&state.join("heartbeat.ada.last-fired"), NOW - 10.0 * MINUTE);
        timer_health::record_fired(&state.join("heartbeat.ben.last-fired"), NOW - 60.0 * MINUTE);
        timer_health::record_fired(
            &state.join("heartbeat.cara.last-fired"),
            NOW - 300.0 * MINUTE,
        );
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![
                persona("ada", true, ""),
                persona("ben", true, ""),
                persona("cara", false, ""),
            ],
        };
        let snap = system_snapshot_in(&host, NOW, state);
        let hb = by_id(&snap, "heartbeat");
        assert_eq!(hb.state, SystemState::Healthy);
        assert_eq!(hb.detail, "60m since oldest served persona fired");
        // `sort().at(0)`: the earliest marker reading.
        assert_eq!(hb.last.as_deref(), Some("2026-12-22T11:00:00.000Z"));
        assert_eq!(hb.runs, Some(2));
        assert_eq!(hb.history, vec![1, 1]);
    }

    #[test]
    fn heartbeat_turns_delayed_past_the_stale_bar() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        timer_health::record_fired(&state.join("heartbeat.ada.last-fired"), NOW - 5.0 * MINUTE);
        timer_health::record_fired(&state.join("heartbeat.ben.last-fired"), NOW - 90.0 * MINUTE);
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![persona("ada", true, ""), persona("ben", true, "")],
        };
        let hb = by_id(&system_snapshot_in(&host, NOW, state), "heartbeat").clone();
        assert_eq!(hb.state, SystemState::Delayed);
        assert_eq!(hb.detail, "90m since oldest served persona fired");
        assert_eq!(hb.history, vec![1, 0]);
        assert_eq!(hb.runs, Some(2));
    }

    #[test]
    fn default_persona_falls_back_to_the_legacy_heartbeat_marker() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        timer_health::record_fired(&state.join("heartbeat.last-fired"), NOW - 20.0 * MINUTE);
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![SnapshotPersona {
                name: "ada".to_string(),
                is_default: true,
                autostart: true,
                memory_db_path: String::new(),
            }],
        };
        let hb = by_id(&system_snapshot_in(&host, NOW, state), "heartbeat").clone();
        assert_eq!(hb.state, SystemState::Healthy);
        assert_eq!(hb.detail, "20m since oldest served persona fired");
    }

    fn tasks_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (active INTEGER, next_run_at TEXT);
             CREATE TABLE task_runs (status TEXT, fired_at TEXT);",
        )
        .unwrap();
    }

    #[test]
    fn tick_reads_the_task_summary_across_persona_dbs() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        timer_health::record_fired(&state.join("tick.last-fired"), NOW - MINUTE);
        let ada_db = dir.path().join("ada.sqlite");
        let ben_db = dir.path().join("ben.sqlite");
        tasks_db(&ada_db);
        tasks_db(&ben_db);
        {
            let conn = Connection::open(&ada_db).unwrap();
            conn.execute_batch(
                "INSERT INTO tasks VALUES (1, '2026-12-22T13:00:00.000Z'),
                                         (0, '2026-12-22T12:01:00.000Z'),
                                         (1, '2026-12-22T12:30:00.000Z');
                 INSERT INTO task_runs VALUES ('ok',   '2026-12-22T11:50:00.000Z'),
                                              ('error','2026-12-22T11:55:00.000Z');",
            )
            .unwrap();
        }
        {
            // The soonest active next_run_at is ben's 12:30; the inactive ada
            // task at 12:01 must not win.
            let conn = Connection::open(&ben_db).unwrap();
            conn.execute_batch(
                "INSERT INTO tasks VALUES (1, '2026-12-22T12:30:00.000Z');
                 INSERT INTO task_runs VALUES ('ok', '2026-12-22T11:58:00.000Z');",
            )
            .unwrap();
        }
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![
                persona("ada", true, ada_db.to_str().unwrap()),
                persona("ben", true, ben_db.to_str().unwrap()),
            ],
        };
        let snap = system_snapshot_in(&host, NOW, state);
        let tick = by_id(&snap, "tick");
        // One error in the last 12 runs makes the tick metric failed.
        assert_eq!(tick.state, SystemState::Failed);
        assert_eq!(tick.detail, "1m since scheduler fired");
        assert_eq!(tick.runs, Some(1));
        assert_eq!(tick.next.as_deref(), Some("2026-12-22T12:30:00.000Z"));
        assert_eq!(tick.failures, Some(1));
        // Rows come newest-first from SQL, reversed into oldest-first history.
        assert_eq!(tick.history, vec![1, 0, 1]);
    }

    #[test]
    fn tick_keeps_next_when_task_runs_table_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        timer_health::record_fired(&state.join("tick.last-fired"), NOW - MINUTE);
        let db = dir.path().join("ada.sqlite");
        {
            // Old schema: tasks exists, task_runs does not.
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE tasks (active INTEGER, next_run_at TEXT);
                 INSERT INTO tasks VALUES (1, '2026-12-22T12:30:00.000Z');",
            )
            .unwrap();
        }
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![persona("ada", true, db.to_str().unwrap())],
        };
        let tick = by_id(&system_snapshot_in(&host, NOW, state), "tick").clone();
        assert_eq!(tick.next.as_deref(), Some("2026-12-22T12:30:00.000Z"));
        assert_eq!(tick.failures, Some(0));
        assert!(tick.history.is_empty());
    }

    #[test]
    fn tick_fails_on_errors_and_delays_past_the_stale_bar() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let db = dir.path().join("ada.sqlite");
        tasks_db(&db);
        Connection::open(&db)
            .unwrap()
            .execute_batch("INSERT INTO task_runs VALUES ('error', '2026-12-22T11:59:00.000Z');")
            .unwrap();
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![persona("ada", true, db.to_str().unwrap())],
        };
        // Fresh tick with one error in the last 12 runs → failed.
        timer_health::record_fired(&state.join("tick.last-fired"), NOW - 2.0 * MINUTE);
        let fresh = by_id(&system_snapshot_in(&host, NOW, state), "tick").clone();
        assert_eq!(fresh.state, SystemState::Failed);
        assert_eq!(fresh.failures, Some(1));
        assert_eq!(fresh.history, vec![0]);
        // A stale tick outranks the failure count → delayed.
        timer_health::record_fired(&state.join("tick.last-fired"), NOW - 9.0 * MINUTE);
        let stale = by_id(&system_snapshot_in(&host, NOW, state), "tick").clone();
        assert_eq!(stale.state, SystemState::Delayed);
    }

    #[test]
    fn task_summary_skips_missing_and_unreadable_dbs() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        timer_health::record_fired(&state.join("tick.last-fired"), NOW - MINUTE);
        let broken = dir.path().join("broken.sqlite");
        std::fs::write(&broken, b"not a database").unwrap();
        let empty = dir.path().join("empty.sqlite");
        std::fs::write(&empty, b"").unwrap();
        let host = SystemHostSnapshot {
            service_active: Some(true),
            personas: vec![
                persona("missing", true, "/nonexistent/memory.sqlite"),
                persona("broken", true, broken.to_str().unwrap()),
                persona("empty", true, empty.to_str().unwrap()),
            ],
        };
        let tick = by_id(&system_snapshot_in(&host, NOW, state), "tick").clone();
        assert_eq!(tick.state, SystemState::Healthy);
        assert_eq!(tick.next, None);
        assert_eq!(tick.failures, Some(0));
        assert!(tick.history.is_empty());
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

    fn logs_state() -> SystemLogState {
        SystemLogState {
            tab: SystemTab::Logs,
            ..Default::default()
        }
    }

    fn log_line(
        at: i64,
        level: &str,
        msg: &str,
        kind: Option<&str>,
        persona: Option<&str>,
        raw: &str,
    ) -> LogLine {
        LogLine {
            at,
            level: level.to_string(),
            msg: msg.to_string(),
            r#type: kind.map(|k| k.to_string()),
            persona: persona.map(|p| p.to_string()),
            raw: raw.to_string(),
        }
    }

    const LOG_NOW: f64 = 1_800_000_000_000.0;

    fn fixture_lines() -> Vec<LogLine> {
        vec![
            log_line(
                LOG_NOW as i64 - 60_000,
                "info",
                "tick fired",
                Some("tick"),
                Some("alice"),
                "",
            ),
            log_line(
                LOG_NOW as i64 - 600_000,
                "warn",
                "slow daemon",
                Some("daemon"),
                None,
                "",
            ),
            log_line(
                LOG_NOW as i64 - 7_200_000,
                "error",
                "old failure",
                Some("daemon"),
                Some("bob"),
                "",
            ),
            log_line(
                LOG_NOW as i64 - 90_000_000,
                "info",
                "ancient line",
                Some("audit"),
                Some("alice"),
                "",
            ),
            log_line(
                LOG_NOW as i64 - 60_000,
                "debug",
                "untyped line",
                None,
                None,
                "",
            ),
        ]
    }

    fn all_filters() -> LogFilters {
        LogFilters {
            r#type: "all".to_string(),
            persona: "all".to_string(),
            time: LogTimeRange::All,
            text: String::new(),
        }
    }

    fn ctx<'a>(
        types: &'a [String],
        personas: &'a [String],
        filtered_len: i64,
        body_rows: i64,
        source_count: usize,
    ) -> SystemKeyContext<'a> {
        SystemKeyContext {
            body_rows,
            filtered_len,
            types,
            personas,
            source_count,
        }
    }

    #[test]
    fn filter_logs_default_all_keeps_every_line() {
        let lines = fixture_lines();
        assert_eq!(
            filter_logs(&lines, &all_filters(), LOG_NOW).len(),
            lines.len()
        );
    }

    #[test]
    fn filter_logs_matches_type_and_persona() {
        let lines = fixture_lines();
        let mut filters = all_filters();
        filters.r#type = "daemon".to_string();
        let got = filter_logs(&lines, &filters, LOG_NOW);
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|l| l.r#type.as_deref() == Some("daemon")));

        filters.r#type = "all".to_string();
        filters.persona = "alice".to_string();
        let got = filter_logs(&lines, &filters, LOG_NOW);
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|l| l.persona.as_deref() == Some("alice")));
    }

    #[test]
    fn filter_logs_window_hides_lines_older_than_the_range() {
        let lines = fixture_lines();
        let mut filters = all_filters();
        filters.time = LogTimeRange::M15;
        // 60s + 600s + 60s old; the 2h and 25h lines drop out.
        assert_eq!(filter_logs(&lines, &filters, LOG_NOW).len(), 3);
        filters.time = LogTimeRange::H1;
        // The 2h line (7_200_000 ms) is still out at 1h.
        assert_eq!(filter_logs(&lines, &filters, LOG_NOW).len(), 3);
        filters.time = LogTimeRange::H24;
        // 24h keeps the 7_200_000 ms line, still drops the 25h one.
        assert_eq!(filter_logs(&lines, &filters, LOG_NOW).len(), 4);
    }

    #[test]
    fn filter_logs_needle_reads_msg_and_raw_case_insensitively() {
        let lines = vec![
            log_line(
                LOG_NOW as i64 - 10,
                "info",
                "TICK fired",
                Some("tick"),
                None,
                "",
            ),
            log_line(
                LOG_NOW as i64 - 10,
                "info",
                "anything",
                Some("tick"),
                None,
                "raw-ONLY-NEEDLE",
            ),
            log_line(LOG_NOW as i64 - 10, "info", "quiet", Some("tick"), None, ""),
        ];
        let mut filters = all_filters();
        filters.text = "tick".to_string();
        assert_eq!(filter_logs(&lines, &filters, LOG_NOW).len(), 1);
        filters.text = "needle".to_string();
        assert_eq!(filter_logs(&lines, &filters, LOG_NOW).len(), 1);
    }

    #[test]
    fn filter_logs_default_time_range_is_all() {
        assert_eq!(SystemLogState::default().time, LogTimeRange::All);
    }

    #[test]
    fn log_types_puts_all_first_then_distinct_types_in_order() {
        let lines = fixture_lines();
        assert_eq!(
            log_types(&lines),
            vec!["all", "tick", "daemon", "audit"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn body_rows_reserves_markers_only_when_the_stream_overflows() {
        assert_eq!(body_rows(10, 20), 20);
        assert_eq!(body_rows(21, 20), 18);
        // A one-row window never goes below one body row.
        assert_eq!(body_rows(5, 2), 1);
    }

    #[test]
    fn arrows_page_and_extremes_scroll_the_log_window() {
        let types = vec!["all".to_string()];
        let personas = vec!["all".to_string()];
        let c = ctx(&types, &personas, 100, 10, 1);
        let mut state = logs_state();
        apply_key(&mut state, SystemKey::UpArrow, &c);
        assert_eq!(state.offset, 1);
        apply_key(&mut state, SystemKey::UpArrow, &c);
        assert_eq!(state.offset, 2);
        apply_key(&mut state, SystemKey::DownArrow, &c);
        assert_eq!(state.offset, 1);
        apply_key(&mut state, SystemKey::DownArrow, &c);
        assert_eq!(state.offset, 0);
        // Down at live stays at live.
        apply_key(&mut state, SystemKey::DownArrow, &c);
        assert_eq!(state.offset, 0);
        // Page = max(1, bodyRows - 1) = 9.
        apply_key(&mut state, SystemKey::PageUp, &c);
        assert_eq!(state.offset, 9);
        apply_key(&mut state, SystemKey::PageDown, &c);
        assert_eq!(state.offset, 0);
        // Home = maxOffset(total - rows) = 90, End = live.
        apply_key(&mut state, SystemKey::Home, &c);
        assert_eq!(state.offset, 90);
        apply_key(&mut state, SystemKey::End, &c);
        assert_eq!(state.offset, 0);
    }

    #[test]
    fn scrolling_is_clamped_and_ignored_on_the_overview_tab() {
        let types = vec!["all".to_string()];
        let personas = vec!["all".to_string()];
        let c = ctx(&types, &personas, 3, 10, 1);
        let mut state = logs_state();
        apply_key(&mut state, SystemKey::UpArrow, &c);
        assert_eq!(state.offset, 0);

        let mut overview = SystemLogState::default();
        apply_key(&mut overview, SystemKey::UpArrow, &c);
        assert_eq!(overview.offset, 0);
    }

    #[test]
    fn tab_and_o_and_l_toggle_the_tab() {
        let types = vec!["all".to_string()];
        let personas = vec!["all".to_string()];
        let c = ctx(&types, &personas, 0, 10, 1);
        let mut state = SystemLogState::default();
        assert_eq!(
            apply_key(&mut state, SystemKey::Tab, &c),
            Some(SystemAction::TabChanged(SystemTab::Logs))
        );
        assert_eq!(state.tab, SystemTab::Logs);
        let c_l = SystemKey::Char {
            ch: "l".to_string(),
            ctrl: false,
            meta: false,
        };
        assert_eq!(
            apply_key(&mut state, c_l, &c),
            Some(SystemAction::TabChanged(SystemTab::Overview))
        );
        let c_o = SystemKey::Char {
            ch: "o".to_string(),
            ctrl: false,
            meta: false,
        };
        assert_eq!(
            apply_key(&mut state, c_o, &c),
            Some(SystemAction::TabChanged(SystemTab::Logs))
        );
        assert_eq!(state.tab, SystemTab::Logs);
    }

    #[test]
    fn escape_goes_back_from_either_tab() {
        let types = vec!["all".to_string()];
        let personas = vec!["all".to_string()];
        let c = ctx(&types, &personas, 0, 10, 1);
        let mut state = SystemLogState::default();
        assert_eq!(
            apply_key(&mut state, SystemKey::Escape, &c),
            Some(SystemAction::Back)
        );
        state.tab = SystemTab::Logs;
        assert_eq!(
            apply_key(&mut state, SystemKey::Escape, &c),
            Some(SystemAction::Back)
        );
    }

    #[test]
    fn typing_on_the_overview_tab_does_nothing() {
        let types = vec!["all".to_string()];
        let personas = vec!["all".to_string()];
        let c = ctx(&types, &personas, 0, 10, 1);
        let mut state = SystemLogState::default();
        let key = SystemKey::Char {
            ch: "x".to_string(),
            ctrl: false,
            meta: false,
        };
        assert_eq!(apply_key(&mut state, key, &c), None);
        assert_eq!(state.text, "");
        assert_eq!(state.tab, SystemTab::Overview);
    }

    #[test]
    fn slash_focuses_the_search_box_and_escape_leaves_it() {
        let types = vec!["all".to_string()];
        let personas = vec!["all".to_string()];
        let c = ctx(&types, &personas, 100, 10, 1);
        let mut state = logs_state();
        state.offset = 5;
        let slash = SystemKey::Char {
            ch: "/".to_string(),
            ctrl: false,
            meta: false,
        };
        assert_eq!(apply_key(&mut state, slash, &c), None);
        assert!(state.search_focused);
        assert_eq!(state.text, "");

        let a = SystemKey::Char {
            ch: "a".to_string(),
            ctrl: false,
            meta: false,
        };
        apply_key(&mut state, a, &c);
        assert_eq!(state.text, "a");
        assert_eq!(state.offset, 0);

        // While focused, Esc only closes the box — it does not go back.
        assert_eq!(apply_key(&mut state, SystemKey::Escape, &c), None);
        assert!(!state.search_focused);
        // Once unfocused, Esc goes back again.
        assert_eq!(
            apply_key(&mut state, SystemKey::Escape, &c),
            Some(SystemAction::Back)
        );
    }

    #[test]
    fn focused_search_ignores_ctrl_meta_and_enter_and_pops_on_backspace() {
        let types = vec!["all".to_string()];
        let personas = vec!["all".to_string()];
        let c = ctx(&types, &personas, 100, 10, 1);
        let mut state = logs_state();
        state.search_focused = true;
        state.text = "ab".to_string();
        let ctrl_a = SystemKey::Char {
            ch: "a".to_string(),
            ctrl: true,
            meta: false,
        };
        let meta_b = SystemKey::Char {
            ch: "b".to_string(),
            ctrl: false,
            meta: true,
        };
        apply_key(&mut state, ctrl_a, &c);
        apply_key(&mut state, meta_b, &c);
        apply_key(&mut state, SystemKey::Return, &c);
        assert_eq!(state.text, "ab");
        // Search focused still scrolls first.
        state.offset = 3;
        apply_key(&mut state, SystemKey::UpArrow, &c);
        assert_eq!(state.offset, 4);
        apply_key(&mut state, SystemKey::Backspace, &c);
        assert_eq!(state.text, "a");
        apply_key(&mut state, SystemKey::Delete, &c);
        assert_eq!(state.text, "");
        apply_key(&mut state, SystemKey::Backspace, &c);
        assert_eq!(state.text, "");
    }

    #[test]
    fn filters_cycle_reset_scroll_and_letter_keys_do_not_enter_text() {
        let types = vec!["all".to_string(), "tick".to_string(), "daemon".to_string()];
        let personas = vec!["all".to_string(), "alice".to_string()];
        let c = ctx(&types, &personas, 100, 10, 3);
        let mut state = logs_state();
        state.offset = 42;

        let ch = |s: &str| SystemKey::Char {
            ch: s.to_string(),
            ctrl: false,
            meta: false,
        };
        apply_key(&mut state, ch("v"), &c);
        assert_eq!(state.r#type, "tick");
        assert_eq!(state.offset, 0);
        apply_key(&mut state, ch("v"), &c);
        assert_eq!(state.r#type, "daemon");
        apply_key(&mut state, ch("v"), &c);
        assert_eq!(state.r#type, "all");

        state.offset = 42;
        apply_key(&mut state, ch("p"), &c);
        assert_eq!(state.persona, "alice");
        assert_eq!(state.offset, 0);
        apply_key(&mut state, ch("p"), &c);
        assert_eq!(state.persona, "all");

        state.offset = 42;
        apply_key(&mut state, ch("t"), &c);
        assert_eq!(state.time, LogTimeRange::M15);
        assert_eq!(state.offset, 0);
        for expected in [LogTimeRange::H1, LogTimeRange::H24, LogTimeRange::All] {
            apply_key(&mut state, ch("t"), &c);
            assert_eq!(state.time, expected);
        }

        state.offset = 42;
        apply_key(&mut state, ch("s"), &c);
        assert_eq!(state.source_idx, 1);
        assert_eq!(state.offset, 0);
        apply_key(&mut state, ch("s"), &c);
        assert_eq!(state.source_idx, 2);
        apply_key(&mut state, ch("s"), &c);
        assert_eq!(state.source_idx, 0);

        state.offset = 42;
        apply_key(&mut state, ch("r"), &c);
        assert_eq!(state.reloads, 1);
        assert_eq!(state.offset, 0);

        assert_eq!(state.text, "");
    }

    #[test]
    fn an_unknown_cycle_value_lands_on_the_first_entry() {
        let types = vec!["all".to_string(), "tick".to_string()];
        let personas = vec!["all".to_string()];
        let c = ctx(&types, &personas, 0, 10, 1);
        let mut state = logs_state();
        state.r#type = "gone".to_string();
        apply_key(
            &mut state,
            SystemKey::Char {
                ch: "v".to_string(),
                ctrl: false,
                meta: false,
            },
            &c,
        );
        assert_eq!(state.r#type, "all");
    }

    #[test]
    fn source_cycle_stays_at_zero_without_sources() {
        let types = vec!["all".to_string()];
        let personas = vec!["all".to_string()];
        let c = ctx(&types, &personas, 0, 10, 0);
        let mut state = logs_state();
        state.offset = 7;
        apply_key(
            &mut state,
            SystemKey::Char {
                ch: "s".to_string(),
                ctrl: false,
                meta: false,
            },
            &c,
        );
        assert_eq!(state.source_idx, 0);
        // Same-value update in React bails out, so the effect never resets.
        assert_eq!(state.offset, 7);
    }

    #[test]
    fn other_characters_append_to_the_filter_text_and_backspace_pops_them() {
        let types = vec!["all".to_string()];
        let personas = vec!["all".to_string()];
        let c = ctx(&types, &personas, 100, 10, 1);
        let mut state = logs_state();
        state.offset = 9;
        apply_key(
            &mut state,
            SystemKey::Char {
                ch: "e".to_string(),
                ctrl: false,
                meta: false,
            },
            &c,
        );
        assert_eq!(state.text, "e");
        assert_eq!(state.offset, 0);
        state.offset = 9;
        apply_key(
            &mut state,
            SystemKey::Char {
                ch: "x".to_string(),
                ctrl: false,
                meta: false,
            },
            &c,
        );
        assert_eq!(state.text, "ex");
        apply_key(&mut state, SystemKey::Backspace, &c);
        assert_eq!(state.text, "e");
        // Ctrl/meta-modified and Enter never enter the filter text.
        apply_key(
            &mut state,
            SystemKey::Char {
                ch: "q".to_string(),
                ctrl: true,
                meta: false,
            },
            &c,
        );
        apply_key(&mut state, SystemKey::Return, &c);
        assert_eq!(state.text, "e");
        // Backspace on an empty box is a same-value update: no offset reset.
        state.text.clear();
        state.offset = 4;
        apply_key(&mut state, SystemKey::Backspace, &c);
        assert_eq!(state.text, "");
        assert_eq!(state.offset, 4);
    }

    #[test]
    fn state_exposes_the_filters_the_log_tab_applies() {
        let state = SystemLogState {
            r#type: "tick".to_string(),
            persona: "alice".to_string(),
            time: LogTimeRange::H1,
            text: "fired".to_string(),
            ..Default::default()
        };
        assert_eq!(
            state.filters(),
            LogFilters {
                r#type: "tick".to_string(),
                persona: "alice".to_string(),
                time: LogTimeRange::H1,
                text: "fired".to_string(),
            }
        );
    }

    fn logs_fixture_source(command: &str) -> LogSource {
        use crate::tui::log_sources::{empty_source, LogSourceId};
        let mut source = empty_source();
        source.id = LogSourceId::Session;
        source.label = "session".to_string();
        source.location = "in-memory ring".to_string();
        source.command = command.to_string();
        source.available = true;
        source
    }

    #[test]
    fn logs_frame_renders_the_source_and_follows_the_tail() {
        let state = logs_state();
        let lines = fixture_lines();
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &lines,
            &state,
            false,
            LOG_NOW,
            VERSION,
            100,
            40,
        );

        // Header: title bar + the right-aligned status reading.
        let head = canvas.line(0);
        assert!(
            head.starts_with(&format!(" phantombot v{VERSION} ▸ system ▸ logs")),
            "{head}"
        );
        assert!(head.ends_with(" session · 5/5 · following"), "{head}");

        // LOGS heading with the filter reading right-aligned.
        let row = canvas.line(2);
        assert!(row.starts_with(" LOGS"), "{row}");
        assert!(row.ends_with("filter: — (/ to search)"), "{row}");
        // The source's location leads with the up glyph, then the rule.
        assert_eq!(canvas.line(3), " ● in-memory ring");
        assert!(canvas.line(4).trim_start().starts_with("───"));

        // Rows: clock (9), level (6), persona (14% of 98 = 14), message.
        let time = localtime::local_clock_hms(LOG_NOW as i64 - 60_000);
        assert_eq!(
            canvas.line(5),
            format!(" {time} {:<6}{:<14}tick fired", "info", "alice")
        );
        // A line with no persona shows `host`.
        let warn_time = localtime::local_clock_hms(LOG_NOW as i64 - 600_000);
        assert_eq!(
            canvas.line(6),
            format!(" {warn_time} {:<6}{:<14}slow daemon", "warn", "host")
        );
    }

    #[test]
    fn logs_status_counts_the_filtered_of_total_and_pauses_off_the_tail() {
        // A filter narrows 5 lines to the 2 daemon ones.
        let state = SystemLogState {
            r#type: "daemon".to_string(),
            ..logs_state()
        };
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &fixture_lines(),
            &state,
            false,
            LOG_NOW,
            VERSION,
            100,
            40,
        );
        assert!(canvas.line(0).ends_with(" session · 2/5 · following"));
        assert!(canvas.line(5).contains("slow daemon"), "{}", canvas.line(5));
        assert!(canvas.line(6).contains("old failure"));

        // Past the tail: the status reads how far from live, the markers count
        // the hidden lines and the footer offers the way back.
        let lines: Vec<LogLine> = (0..40)
            .map(|i| {
                log_line(
                    LOG_NOW as i64 - 1_000,
                    "info",
                    &format!("line {i}"),
                    Some("tick"),
                    None,
                    "",
                )
            })
            .collect();
        let mut scrolled = logs_state();
        scrolled.offset = 5;
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &lines,
            &scrolled,
            false,
            LOG_NOW,
            VERSION,
            100,
            40,
        );
        assert!(canvas
            .line(0)
            .ends_with(" session · 40/40 · paused 5 from live"));
        assert_eq!(canvas.line(5), " ▲ 8 older — ↑/pgup, home for oldest");
        assert!(canvas.line(6).ends_with("line 8"));
        assert!(canvas.line(32).ends_with("line 34"));
        assert_eq!(canvas.line(33), " ▼ 5 newer — ↓/pgdn, end to follow live");
        // At 100 cols the eight hints run past the bar: the pane clips at
        // the edge (never wraps onto a row the frame did not budget) — the
        // live values up to the scroll hint fit, the rest is cut.
        let footer = canvas.line(38);
        assert!(
            footer.starts_with(" ⏎ / Search ⇅ s Source session ⇄ v Type all"),
            "{footer}"
        );
        assert_eq!(
            footer,
            format!(
                " {}",
                truncate(
                    &footer_hint_text(&logs_hints(&logs_state(), "session", true)),
                    98
                )
            )
            .trim_end()
        );
        // Wide enough for the whole bar, the paused pane names the way home.
        let wide = render_system_logs(
            &logs_fixture_source(""),
            &lines,
            &scrolled,
            false,
            LOG_NOW,
            VERSION,
            200,
            40,
        );
        let footer = wide.line(38);
        assert!(
            footer.contains("⇅ ↑↓ pgup/pgdn Scroll (end = live)"),
            "{footer}"
        );
        assert!(footer.ends_with("← esc Back"), "{footer}");
    }

    #[test]
    fn logs_following_shows_the_newest_window_without_a_pause() {
        let lines: Vec<LogLine> = (0..40)
            .map(|i| {
                log_line(
                    LOG_NOW as i64 - 1_000,
                    "info",
                    &format!("line {i}"),
                    Some("tick"),
                    None,
                    "",
                )
            })
            .collect();
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &lines,
            &logs_state(),
            false,
            LOG_NOW,
            VERSION,
            100,
            40,
        );
        // 40 lines > 29-row window: 13 hidden above, 27 shown, none below.
        assert_eq!(canvas.line(5), " ▲ 13 older — ↑/pgup, home for oldest");
        assert!(canvas.line(6).ends_with("line 13"), "{}", canvas.line(6));
        assert!(canvas.line(32).ends_with("line 39"));
        assert!(!canvas.screen().contains("newer —"));
        // Following: the footer offers plain Scroll (visible when the bar fits).
        let wide = render_system_logs(
            &logs_fixture_source(""),
            &lines,
            &logs_state(),
            false,
            LOG_NOW,
            VERSION,
            200,
            40,
        );
        let footer = wide.line(38);
        assert!(footer.contains("⇅ ↑↓ pgup/pgdn Scroll "), "{footer}");
        assert!(!footer.contains("Scroll (end = live)"), "{footer}");
    }

    #[test]
    fn logs_empty_state_says_how_to_widen_the_filters() {
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &[],
            &logs_state(),
            false,
            LOG_NOW,
            VERSION,
            100,
            40,
        );
        assert_eq!(
            canvas.line(5),
            " No lines from session match these filters. 's' cycles source, 't' widens the time window."
        );
        assert!(canvas.line(0).ends_with(" session · 0/0 · following"));

        // While the read is in flight the pane says Reading… instead, and the
        // status carries the reading note.
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &[],
            &logs_state(),
            true,
            LOG_NOW,
            VERSION,
            100,
            40,
        );
        assert_eq!(canvas.line(5), " Reading…");
        assert!(canvas
            .line(0)
            .ends_with(" session · 0/0 · following · reading…"));
    }

    #[test]
    fn logs_command_row_only_appears_when_the_source_has_one() {
        let canvas = render_system_logs(
            &logs_fixture_source("journalctl -u phantombot -f"),
            &fixture_lines(),
            &logs_state(),
            false,
            LOG_NOW,
            VERSION,
            100,
            40,
        );
        assert_eq!(
            canvas.line(4),
            "   full stream: journalctl -u phantombot -f"
        );
        // The rule moves down one row for it.
        assert!(canvas.line(5).trim_start().starts_with("───"));
        assert!(canvas.line(6).contains("tick fired"));
    }

    #[test]
    fn logs_search_focus_changes_the_filter_reading_and_footer_hint() {
        let state = SystemLogState {
            text: "tick".to_string(),
            search_focused: true,
            ..logs_state()
        };
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &fixture_lines(),
            &state,
            false,
            LOG_NOW,
            VERSION,
            100,
            40,
        );
        assert!(
            canvas.line(2).ends_with("filter: tick ◂ typing"),
            "{}",
            canvas.line(2)
        );
        // One matching line (the tick) of the five: the counter follows it.
        assert!(canvas.line(0).ends_with(" session · 1/5 · following"));
        let footer = canvas.line(38);
        assert!(
            footer.starts_with(" ⏎ type Search (esc done) ⇅ s Source session"),
            "{footer}"
        );
        // 98 content columns: the bar is clipped at the edge, never wrapped.
        assert_eq!(
            footer,
            format!(
                " {}",
                truncate(&footer_hint_text(&logs_hints(&state, "session", false)), 98)
            )
            .trim_end()
        );
    }

    #[test]
    fn logs_rows_clip_the_persona_and_message_columns() {
        let long_persona = "a-very-long-persona-name-indeed";
        let long_msg = "x".repeat(120);
        let lines = vec![log_line(
            LOG_NOW as i64 - 1_000,
            "error",
            &long_msg,
            Some("tick"),
            Some(long_persona),
            "",
        )];
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &lines,
            &logs_state(),
            false,
            LOG_NOW,
            VERSION,
            100,
            40,
        );
        let time = localtime::local_clock_hms(LOG_NOW as i64 - 1_000);
        // Ink's `wrap="truncate"` marks the cut with an ellipsis.
        let want = format!(
            " {time} {:<6}{:<14}{}…",
            "error",
            "a-very-long-p…",
            "x".repeat(68)
        );
        assert_eq!(canvas.line(5), want);
        assert_eq!(canvas.line(5).chars().count(), 99);
    }

    #[test]
    fn logs_message_with_a_line_break_stays_on_one_row() {
        // A `tasks` excerpt or an audit note can carry a newline; it must not
        // open a second terminal row inside the frame's row budget.
        let lines = vec![
            log_line(
                LOG_NOW as i64 - 2_000,
                "info",
                "first\nsecond",
                Some("tick"),
                Some("alice"),
                "",
            ),
            log_line(
                LOG_NOW as i64 - 1_000,
                "info",
                "after",
                Some("tick"),
                Some("alice"),
                "",
            ),
        ];
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &lines,
            &logs_state(),
            false,
            LOG_NOW,
            VERSION,
            100,
            40,
        );
        assert!(canvas.line(5).contains("alice"), "{}", canvas.line(5));
        assert!(
            canvas.line(5).ends_with("first ⏎ second"),
            "{}",
            canvas.line(5)
        );
        assert!(!canvas.line(5).contains('\n'));
        assert!(canvas.line(6).ends_with("after"), "{}", canvas.line(6));
    }

    #[test]
    fn logs_location_and_command_clip_with_an_ellipsis() {
        let mut source = logs_fixture_source(&"y".repeat(120));
        source.location = format!("{}z", "q".repeat(120));
        let canvas = render_system_logs(
            &source,
            &fixture_lines(),
            &logs_state(),
            false,
            LOG_NOW,
            VERSION,
            100,
            40,
        );
        let location = canvas.line(3);
        assert!(location.ends_with('…'), "{location}");
        assert_eq!(location.chars().count(), 99);
        let command = canvas.line(4);
        assert!(command.starts_with("   full stream: y"), "{command}");
        assert!(command.ends_with('…'), "{command}");
        assert_eq!(command.chars().count(), 99);
    }

    #[test]
    fn logs_empty_state_wraps_at_eighty_columns() {
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &[],
            &logs_state(),
            false,
            LOG_NOW,
            VERSION,
            80,
            40,
        );
        let row5 = canvas.line(5);
        let row6 = canvas.line(6);
        assert!(row5.starts_with(" No lines from session"), "{row5}");
        assert!(!row6.is_empty(), "the hint continues on the next row");
        let joined = format!("{row5} {row6}")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            joined,
            "No lines from session match these filters. 's' cycles source, 't' widens the time window."
        );
        assert!(canvas.line(7).is_empty());
    }

    #[test]
    fn logs_filter_line_never_overwrites_the_heading() {
        let state = SystemLogState {
            text: "w".repeat(200),
            ..logs_state()
        };
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &fixture_lines(),
            &state,
            false,
            LOG_NOW,
            VERSION,
            100,
            40,
        );
        let row = canvas.line(2);
        assert!(row.starts_with(" LOGS  filter: w"), "{row}");
        assert!(row.ends_with('…'), "{row}");
        assert!(row.chars().count() <= 99, "{}", row.chars().count());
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

    #[test]
    fn the_ansi_frame_styles_the_system_overview() {
        let canvas = render_system_overview(&fixture_snapshot(), VERSION, 100, 40);
        // SERVICES is accent bold; the right-aligned note is dim.
        let head = canvas.ansi_line(2);
        assert!(head.contains("\x1b[0;1;36mSERVICES"), "{head:?}");
        assert!(
            head.contains("\x1b[0;90mcross-platform runtime state"),
            "{head:?}"
        );
        // Column headers are dim.
        let headers = canvas.ansi_line(4);
        assert!(headers.contains("\x1b[0;90mprocess"), "{headers:?}");
        assert!(headers.contains("\x1b[0;90mstate"), "{headers:?}");
        // The failed row: bold id, red state, dim detail, green history.
        let failed = canvas.ansi_line(6);
        assert!(failed.contains("\x1b[0;1mdaemon"), "{failed:?}");
        assert!(failed.contains("\x1b[0;31m⚠ failed"), "{failed:?}");
        assert!(
            failed.contains("\x1b[0;90mlistener service stopped"),
            "{failed:?}"
        );
        assert!(failed.contains("\x1b[0;32m—"), "{failed:?}");
        // Unavailable rows carry the dim state colour.
        let unavailable = canvas.ansi_line(7);
        assert!(
            unavailable.contains("\x1b[0;90m— unavailable"),
            "{unavailable:?}"
        );
        // The footnote is dim.
        assert!(canvas
            .ansi_line(10)
            .contains("\x1b[0;90mUnavailable metrics never block the terminal."));
    }

    #[test]
    fn the_ansi_frame_styles_the_system_logs() {
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &fixture_lines(),
            &logs_state(),
            false,
            LOG_NOW,
            VERSION,
            100,
            40,
        );
        // LOGS is accent bold; the filter reading and the source location run
        // dim.
        let head = canvas.ansi_line(2);
        assert!(head.contains("\x1b[0;1;36mLOGS"), "{head:?}");
        assert!(
            head.contains("\x1b[0;90mfilter: — (/ to search)"),
            "{head:?}"
        );
        assert!(
            canvas.ansi_line(3).contains("\x1b[0;90m● in-memory ring"),
            "{:?}",
            canvas.ansi_line(3)
        );
        // Log rows: dim clock and persona, level colour per LEVEL_COLOR.
        let info = canvas.ansi_line(5);
        assert!(info.contains("\x1b[0;90m"), "{info:?}");
        assert!(info.contains("\x1b[0;32minfo"), "{info:?}");
        assert!(info.contains("\x1b[0;90malice"), "{info:?}");
        let warn = canvas.ansi_line(6);
        assert!(warn.contains("\x1b[0;33mwarn"), "{warn:?}");
        let error = canvas.ansi_line(7);
        assert!(error.contains("\x1b[0;31merror"), "{error:?}");
        // debug shares the dim style with the clock, so it joins that run.
        let debug = canvas.ansi_line(9);
        assert!(debug.contains(" debug"), "{debug:?}");
        assert_eq!(level_style("debug").sgr(), "\x1b[0;90m");
        assert_eq!(level_style("trace").sgr(), "\x1b[0;90m");
        assert_eq!(level_style("raw").sgr(), "\x1b[0;90m");
        assert_eq!(state_style(SystemState::Healthy).sgr(), "\x1b[0;32m");
        assert_eq!(state_style(SystemState::Running).sgr(), "\x1b[0;32m");
        assert_eq!(state_style(SystemState::Delayed).sgr(), "\x1b[0;33m");
        assert_eq!(state_style(SystemState::Failed).sgr(), "\x1b[0;31m");
        assert_eq!(state_style(SystemState::Unavailable).sgr(), "\x1b[0;90m");
    }

    #[test]
    fn the_logs_footer_uses_the_bar_palette() {
        // Wide enough for the whole bar: every hint reads icon (bar dim),
        // key (bar accent bold), label (bar dim) — Frame.tsx's footer bar.
        let canvas = render_system_logs(
            &logs_fixture_source(""),
            &fixture_lines(),
            &logs_state(),
            false,
            LOG_NOW,
            VERSION,
            200,
            40,
        );
        let line = canvas.ansi_line(38);
        assert!(
            line.contains("⏎ \x1b[0;1;34;100m/\x1b[0;30;100m Search "),
            "{line:?}"
        );
        assert!(
            line.contains("← \x1b[0;1;34;100mesc\x1b[0;30;100m Back "),
            "{line:?}"
        );
        // The scroll hint's live arrow key is accent bold too.
        assert!(
            line.contains("\x1b[0;1;34;100m↑↓ pgup/pgdn\x1b[0;30;100m Scroll "),
            "{line:?}"
        );
        // The plain row is exactly the assembled hint text, unchanged.
        assert_eq!(
            canvas.line(38),
            format!(
                " {}",
                truncate(
                    &footer_hint_text(&logs_hints(&logs_state(), "session", true)),
                    198
                )
            )
            .trim_end()
        );
    }

    #[test]
    fn a_long_service_detail_is_cut_with_an_ellipsis() {
        let long = "a detail far too long to fit in its own column";
        let snapshot = SystemSnapshot {
            captured_at: "2026-12-22T03:15:00.000Z".to_string(),
            services: vec![ServiceMetric {
                id: "daemon".to_string(),
                state: SystemState::Healthy,
                detail: long.to_string(),
                last: None,
                next: None,
                runs: None,
                failures: None,
                history: vec![],
            }],
        };
        let canvas = render_system_overview(&snapshot, VERSION, 100, 40);
        let row = canvas.line(6);
        let bases: Vec<f64> = ROW_PCTS.iter().map(|p| 98.0 * p).collect();
        let slots = resolve_row(98.0, &bases, true);
        let want = truncate_ellipsis(long, slots[2].width);
        assert!(want.ends_with('…'), "{want}");
        let cols: Vec<char> = row.chars().collect();
        let cell: String = cols[1 + slots[2].x..1 + slots[2].x + slots[2].width]
            .iter()
            .collect();
        assert_eq!(cell.trim_end(), want);
    }
}
