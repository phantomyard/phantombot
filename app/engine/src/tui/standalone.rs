//! The standalone flow runner (`src/tui/standalone.tsx`), R8b.
//!
//! The subcommand wizards (`phantombot harness`, `telegram`, `phantomchat`,
//! `voice`, `memory`, `decision-model`) run their flow in the app's own full
//! screen instead of over `@clack` lines: one screen at a time — Confirm,
//! Ask, Choose, SearchList, BrainTest — and the Working frame with its
//! `running...` footer while the flow thinks between questions. When the flow
//! resolves the screen is restored and the process exits with its answer.
//!
//! The host is a stack of slots, not React state: every question sets its
//! slot, the screen precedence picks which one is showing, and answering
//! clears the slot BEFORE the answer is handed back so the Working frame is
//! what paints while the flow carries on. This module holds the decisions —
//! the slot precedence, the `note` line, the result/exit mapping, the Working
//! frame, and the terminal bracket a delegated prompt uses — so they are all
//! pinned by tests without a terminal.
//!
//! The frame is the contract: the Working frame is rendered the way Ink lays
//! it out in the App's full-height box (100x40) — header, body padded one
//! cell, the `Working...` line, the notice under it and in the frame's
//! reserved notice row, and the `•  running...` footer.

use super::ask::AskRequest;
use super::brain_test::{BrainTestRequest, BrainTestResult};
use super::canvas::Canvas;
use super::choose::ChooseRequest;
use super::confirm::ConfirmRequest;
use super::frame::{draw_frame, FooterKey, FrameSpec};
use super::layout::{truncate, wrap_text};
use super::search_list::SearchListRequest;
use super::stdin::{StdinEffect, StdinTap};
use super::terminal::{FullScreen, StdoutGate, KITTY_POP, KITTY_PUSH};

/// The title the Working frame shows when the caller names none
/// (`props.title ?? ["phantombot", "setup"]`).
pub const DEFAULT_TITLE: [&str; 2] = ["phantombot", "setup"];

/// The Working frame's footer: a bullet and `running...` (no key).
pub const FOOTER_RUNNING: [FooterKey; 1] = [FooterKey {
    icon: Some("•"),
    key: "",
    label: "running...",
}];

/// The line the Working frame prints while the flow runs.
pub const WORKING_TEXT: &str = "Working...";

/// The clear-screen write the resume side emits after re-entering the
/// alternate screen (`"\x1b[2J\x1b[3J\x1b[H"`).
pub const CLEAR_FULL_SCREEN: &str = "\x1b[2J\x1b[3J\x1b[H";

/// Exit code when the flow is invoked without a TTY: the runner starts
/// nothing — no screen, no log sink, no render — and answers 1.
pub const NON_TTY_EXIT_CODE: i32 = 1;

// ---------------------------------------------------------------------------
// What a standalone flow can ask
// ---------------------------------------------------------------------------

/// The questions a standalone flow asks (`StandaloneQuestions`): the same
/// screens the in-app flows ask, through the same requests.
///
/// `confirm` resolves `false` when the screen backs out (esc); `test_brain`
/// is `None` on a host without the brain-test screen, the way TS leaves the
/// optional `testBrain` undefined.
pub trait StandaloneQuestions {
    fn choose(&mut self, input: ChooseRequest) -> Option<String>;
    fn search(&mut self, input: SearchListRequest) -> Option<String>;
    fn value(&mut self, input: AskRequest) -> Option<String>;
    fn confirm(&mut self, input: ConfirmRequest) -> bool;
    fn test_brain(&mut self, input: BrainTestRequest) -> Option<BrainTestResult>;
    fn note(&mut self, title: &str, body: &str);
}

// ---------------------------------------------------------------------------
// The screen slots and their precedence
// ---------------------------------------------------------------------------

/// Which screen the host is showing, in the order `StandaloneFlowHost`
/// picks them: confirm, ask, choose, search, brain test, else the Working
/// frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveScreen {
    Confirm,
    Ask,
    Choose,
    SearchList,
    BrainTest,
    Working,
}

/// The host's visible state: one pending slot per screen and the notice.
///
/// TS keeps these in `useState` calls in this exact declaration order and the
/// render body tests each in the if-chain order; the slots here are the same
/// and [`StandaloneHost::active`] is that if-chain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StandaloneHost {
    pub ask: Option<AskRequest>,
    pub choose: Option<ChooseRequest>,
    pub search: Option<SearchListRequest>,
    pub brain_test: Option<BrainTestRequest>,
    pub confirm: Option<ConfirmRequest>,
    pub notice: Option<String>,
}

impl StandaloneHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// The screen on top: confirm, ask, choose, search, brain test, else
    /// Working.
    pub fn active(&self) -> ActiveScreen {
        if self.confirm.is_some() {
            return ActiveScreen::Confirm;
        }
        if self.ask.is_some() {
            return ActiveScreen::Ask;
        }
        if self.choose.is_some() {
            return ActiveScreen::Choose;
        }
        if self.search.is_some() {
            return ActiveScreen::SearchList;
        }
        if self.brain_test.is_some() {
            return ActiveScreen::BrainTest;
        }
        ActiveScreen::Working
    }

    /// `setAsk({ ...input, resolve })` — raise the Ask screen.
    pub fn show_ask(&mut self, request: AskRequest) {
        self.ask = Some(request);
    }

    pub fn show_choose(&mut self, request: ChooseRequest) {
        self.choose = Some(request);
    }

    pub fn show_search_list(&mut self, request: SearchListRequest) {
        self.search = Some(request);
    }

    pub fn show_brain_test(&mut self, request: BrainTestRequest) {
        self.brain_test = Some(request);
    }

    pub fn show_confirm(&mut self, request: ConfirmRequest) {
        self.confirm = Some(request);
    }

    /// `q.note(title, body)` — the Working frame's notice line.
    pub fn note(&mut self, title: &str, body: &str) {
        self.notice = Some(host_note(title, body));
    }

    /// Clear the slot a screen answered in, BEFORE the answer is handed
    /// back: the answer's continuation paints the Working frame, not the
    /// screen that just closed. Clearing an empty slot is a no-op.
    pub fn dismiss(&mut self, screen: ActiveScreen) {
        match screen {
            ActiveScreen::Confirm => self.confirm = None,
            ActiveScreen::Ask => self.ask = None,
            ActiveScreen::Choose => self.choose = None,
            ActiveScreen::SearchList => self.search = None,
            ActiveScreen::BrainTest => self.brain_test = None,
            ActiveScreen::Working => {}
        }
    }
}

/// `q.note(title, body)`: a titled note shows `title: ` and the body's FIRST
/// line only; a note without a title keeps the body as given (all lines).
pub fn host_note(title: &str, body: &str) -> String {
    if title.is_empty() {
        body.to_string()
    } else {
        let first = body.split('\n').next().unwrap_or("");
        format!("{title}: {first}")
    }
}

// ---------------------------------------------------------------------------
// The Working frame
// ---------------------------------------------------------------------------

/// The frame's reserved notice slot flattens embedded newlines to ` ⏎ ` and
/// keeps runs of them together (`replace(/[\r\n\u2028\u2029]+/g, " ⏎ ")`).
fn notice_one_line(notice: &str) -> String {
    let mut out = String::new();
    let mut run = false;
    for c in notice.chars() {
        if c == '\r' || c == '\n' || c == '\u{2028}' || c == '\u{2029}' {
            run = true;
            continue;
        }
        if run {
            out.push_str(" ⏎ ");
            run = false;
        }
        out.push(c);
    }
    if run {
        out.push_str(" ⏎ ");
    }
    out
}

/// The Working frame: the header and `running...` footer of the frame, the
/// accent `Working...` line with the inner box's one-cell padding, the
/// notice one row under it (wrapped, marginTop 1), and the same notice
/// flattened into the frame's reserved notice row.
///
/// `title` is the flow's own breadcrumb, defaulting to [`DEFAULT_TITLE`];
/// `notice` is `None` until the flow notes something.
pub fn render_working(
    title: &[&str],
    notice: Option<&str>,
    version: &str,
    cols: usize,
    rows: usize,
) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let spec = FrameSpec {
        title,
        status: None,
        status_color: None,
        footer: &FOOTER_RUNNING,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);

    // The Working box: <Box flexDirection="column" padding={1}>.
    let left = body.left + 1;
    let width = body.width.saturating_sub(2).max(1);
    let mut y = body.top + 1;
    if y < body.bottom {
        canvas.put(left, y, WORKING_TEXT);
    }
    y += 1;

    if let Some(notice) = notice {
        y += 1; // marginTop 1
        let mut lines: Vec<String> = Vec::new();
        // Ink's Text wraps each explicit line on its own.
        for raw in notice.split('\n') {
            lines.extend(wrap_text(raw, width));
        }
        if lines.is_empty() {
            lines.push(String::new());
        }
        for line in lines {
            if y >= body.bottom {
                break;
            }
            canvas.put(left, y, &line);
            y += 1;
        }
    }

    // The frame reserves its notice row (root_rows - 2) and paints the
    // notice there, flattened and truncated to the window.
    if let Some(notice) = notice {
        let root_rows = rows.saturating_sub(1).max(1);
        let row = root_rows.saturating_sub(2);
        let one = notice_one_line(notice);
        canvas.put(1, row, &truncate(&one, cols.saturating_sub(2)));
    }

    canvas
}

// ---------------------------------------------------------------------------
// What the flow resolves with
// ---------------------------------------------------------------------------

/// What a standalone flow resolves with (`string | number | void`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StandaloneResult {
    /// Nothing: exit 0, no message.
    Void,
    /// A notice, printed to the terminal AFTER the screen is restored.
    Text(String),
    /// The process exit code.
    Code(i32),
}

impl StandaloneResult {
    /// The exit code the runner resolves: a number result is it, anything
    /// else leaves the code at 0.
    pub fn exit_code(&self) -> i32 {
        match self {
            StandaloneResult::Code(code) => *code,
            _ => 0,
        }
    }
}

/// What the runner reports once the screen is restored: the exit code and
/// the message printed over the restored terminal (`console.log`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneOutcome {
    pub exit_code: i32,
    pub message: Option<String>,
}

/// Settle a completed flow. A string result becomes the message printed
/// after restore — an empty string is falsy in `if (noticeMessage)` and
/// prints nothing — and only a number sets the exit code.
pub fn settle(result: StandaloneResult) -> StandaloneOutcome {
    let (exit_code, message) = match result {
        StandaloneResult::Void => (0, None),
        StandaloneResult::Text(text) => {
            let message = if text.is_empty() { None } else { Some(text) };
            (0, message)
        }
        StandaloneResult::Code(code) => (code, None),
    };
    StandaloneOutcome { exit_code, message }
}

/// Settle a flow that failed: `Error: <message>` as the message and exit 1.
pub fn settle_error(message: &str) -> StandaloneOutcome {
    StandaloneOutcome {
        exit_code: 1,
        message: Some(format!("Error: {message}")),
    }
}

/// The runner's decision for a non-TTY stdin: start nothing, return 1.
pub fn non_tty_outcome() -> StandaloneOutcome {
    StandaloneOutcome {
        exit_code: NON_TTY_EXIT_CODE,
        message: None,
    }
}

// ---------------------------------------------------------------------------
// The terminal bracket
// ---------------------------------------------------------------------------

/// The prompt-host suspend side (`setPromptHost`'s bracket before the
/// delegated prompt runs): the gate drops Ink's writes, keystrokes stop
/// forwarding, the alternate screen is left, and the kitty flags pop.
///
/// Returns the writes in order and the stdin effects for the stream driver.
pub fn suspend_handover(
    full_screen: &mut FullScreen,
    gate: &mut StdoutGate,
    tap: &mut StdinTap,
) -> (Vec<&'static str>, Vec<StdinEffect>) {
    gate.suspend();
    let stdin_effects = tap.set_forwarding(false);
    let mut writes = Vec::new();
    if let Some(write) = full_screen.restore() {
        writes.push(write);
    }
    writes.push(KITTY_POP);
    (writes, stdin_effects)
}

/// The prompt-host resume side, `finally` of the bracket: push the kitty
/// flags, re-enter the alternate screen, clear it, forward keystrokes again
/// and resume the gate. The caller then repaints the frame
/// (`terminal::force_repaint`).
///
/// TS also calls `stdin.setRawMode(true)` here; `set_forwarding(true)` already
/// returns that effect (with the data listener and `resume()`), so it is not
/// emitted twice.
pub fn resume_handover(
    full_screen: &mut FullScreen,
    gate: &mut StdoutGate,
    tap: &mut StdinTap,
) -> (Vec<&'static str>, Vec<StdinEffect>) {
    let mut writes = Vec::new();
    writes.push(KITTY_PUSH);
    if let Some(write) = full_screen.enter() {
        writes.push(write);
    }
    writes.push(CLEAR_FULL_SCREEN);
    let stdin_effects = tap.set_forwarding(true);
    gate.resume();
    (writes, stdin_effects)
}

/// The final restore on the way out: leave the alternate screen and pop the
/// kitty flags, each only when it was actually entered/pushed. Restoring the
/// prompt host, the log sink and the stdin tap teardown are the caller's
/// sequence around these writes.
pub fn restore_writes(full_screen: &mut FullScreen) -> Vec<&'static str> {
    let mut writes = Vec::new();
    if let Some(write) = full_screen.restore() {
        writes.push(write);
    }
    writes.push(KITTY_POP);
    writes
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLS: usize = 100;
    const ROWS: usize = 40;
    const VERSION: &str = "0.1.0-dev";

    fn assert_rows(canvas: &Canvas, expected: &[(usize, &str)]) {
        for (y, line) in expected {
            assert_eq!(&canvas.line(*y), line, "row {y}");
        }
    }

    // ---- the note line ---------------------------------------------------

    #[test]
    fn a_titled_note_keeps_only_the_bodys_first_line() {
        assert_eq!(
            host_note("brain saved", "codex\nsecond line\nthird"),
            "brain saved: codex"
        );
    }

    #[test]
    fn an_untitled_note_keeps_the_body_verbatim() {
        assert_eq!(host_note("", "one\ntwo"), "one\ntwo");
        assert_eq!(host_note("", ""), "");
    }

    #[test]
    fn a_titled_note_with_an_empty_body_keeps_the_colon() {
        assert_eq!(host_note("note", ""), "note: ");
        // A body without a newline is its own first line.
        assert_eq!(host_note("note", "only"), "note: only");
    }

    // ---- the screen slots and their precedence ---------------------------

    fn ask_request() -> AskRequest {
        AskRequest {
            title: "Name".to_string(),
            ..AskRequest::default()
        }
    }

    fn choose_request() -> ChooseRequest {
        ChooseRequest {
            title: "Pick".to_string(),
            ..ChooseRequest::default()
        }
    }

    fn search_request() -> SearchListRequest {
        SearchListRequest {
            title: "Search".to_string(),
            ..SearchListRequest::default()
        }
    }

    fn brain_request() -> BrainTestRequest {
        BrainTestRequest::new("batman", "pi")
    }

    fn confirm_request() -> ConfirmRequest {
        ConfirmRequest {
            title: "Apply".to_string(),
            ..ConfirmRequest::default()
        }
    }

    #[test]
    fn the_empty_host_shows_the_working_frame() {
        assert_eq!(StandaloneHost::new().active(), ActiveScreen::Working);
    }

    #[test]
    fn screen_precedence_is_confirm_ask_choose_search_brain_then_working() {
        let mut host = StandaloneHost::new();
        host.show_brain_test(brain_request());
        assert_eq!(host.active(), ActiveScreen::BrainTest);
        host.show_search_list(search_request());
        assert_eq!(host.active(), ActiveScreen::SearchList);
        host.show_choose(choose_request());
        assert_eq!(host.active(), ActiveScreen::Choose);
        host.show_ask(ask_request());
        assert_eq!(host.active(), ActiveScreen::Ask);
        host.show_confirm(confirm_request());
        assert_eq!(host.active(), ActiveScreen::Confirm);

        // Clearing the top slot uncovers the next one, one at a time.
        host.dismiss(ActiveScreen::Confirm);
        assert_eq!(host.active(), ActiveScreen::Ask);
        host.dismiss(ActiveScreen::Ask);
        assert_eq!(host.active(), ActiveScreen::Choose);
        host.dismiss(ActiveScreen::Choose);
        assert_eq!(host.active(), ActiveScreen::SearchList);
        host.dismiss(ActiveScreen::SearchList);
        assert_eq!(host.active(), ActiveScreen::BrainTest);
        host.dismiss(ActiveScreen::BrainTest);
        assert_eq!(host.active(), ActiveScreen::Working);
    }

    #[test]
    fn dismissing_clears_only_its_own_slot() {
        let mut host = StandaloneHost::new();
        host.show_ask(ask_request());
        host.show_confirm(confirm_request());
        host.dismiss(ActiveScreen::Ask);
        assert!(host.ask.is_none());
        assert!(host.confirm.is_some());
        assert_eq!(host.active(), ActiveScreen::Confirm);
        // Dismissing the Working "screen" never touches a slot.
        host.dismiss(ActiveScreen::Working);
        assert!(host.confirm.is_some());
    }

    #[test]
    fn note_sets_the_notice_with_the_title_mapping() {
        let mut host = StandaloneHost::new();
        assert!(host.notice.is_none());
        host.note("brain saved", "codex\nmore");
        assert_eq!(host.notice.as_deref(), Some("brain saved: codex"));
        host.note("", "raw body");
        assert_eq!(host.notice.as_deref(), Some("raw body"));
    }

    // ---- the Working frame ------------------------------------------------

    #[test]
    fn working_frame_without_a_notice_matches_the_ink_layout() {
        let canvas = render_working(&DEFAULT_TITLE, None, VERSION, COLS, ROWS);
        assert_rows(
            &canvas,
            &[
                (0, " phantombot v0.1.0-dev ▸ setup"),
                (3, "  Working..."),
                (38, " •  running..."),
            ],
        );
        // Nothing in the body below the line, nothing in the notice row.
        assert_eq!(canvas.line(4), "");
        assert_eq!(canvas.line(5), "");
        assert_eq!(canvas.line(37), "");
        assert_eq!(canvas.line(39), "");
    }

    #[test]
    fn working_frame_shows_the_notice_in_the_body_and_in_the_notice_row() {
        let canvas = render_working(
            &DEFAULT_TITLE,
            Some("brain saved: codex"),
            VERSION,
            COLS,
            ROWS,
        );
        assert_rows(
            &canvas,
            &[
                (0, " phantombot v0.1.0-dev ▸ setup"),
                (3, "  Working..."),
                // marginTop 1, one-cell padding.
                (5, "  brain saved: codex"),
                // The frame's reserved notice row, truncated to the window.
                (37, " brain saved: codex"),
                (38, " •  running..."),
            ],
        );
    }

    #[test]
    fn a_custom_title_replaces_the_default_breadcrumb() {
        let canvas = render_working(&["phantombot", "telegram"], None, VERSION, COLS, ROWS);
        assert_eq!(canvas.line(0), " phantombot v0.1.0-dev ▸ telegram");
    }

    #[test]
    fn a_multiline_notice_wraps_in_the_body_and_flattens_in_the_notice_row() {
        let notice = "first line\nsecond line";
        let canvas = render_working(&DEFAULT_TITLE, Some(notice), VERSION, COLS, ROWS);
        assert_rows(
            &canvas,
            &[
                (3, "  Working..."),
                (5, "  first line"),
                (6, "  second line"),
                (37, " first line ⏎ second line"),
            ],
        );
    }

    #[test]
    fn a_long_notice_is_truncated_in_the_reserved_row_and_wrapped_in_the_body() {
        let notice = format!("start {} end", "x".repeat(200));
        let canvas = render_working(&DEFAULT_TITLE, Some(&notice), VERSION, COLS, ROWS);
        // The reserved row is one line, clipped at the window width.
        let row = canvas.line(37);
        assert_eq!(row.chars().count(), COLS - 1);
        assert!(row.starts_with(" start xxx"));
        // The body wraps at the padded width instead of running off the edge.
        assert_eq!(canvas.line(5), "  start");
        let body_second = canvas.line(6);
        assert!(body_second.starts_with("  xxx"));
        assert!(body_second.chars().count() <= COLS - 2);
    }

    // ---- settling a result -----------------------------------------------

    #[test]
    fn a_number_result_is_the_exit_code_and_prints_nothing() {
        assert_eq!(
            settle(StandaloneResult::Code(3)),
            StandaloneOutcome {
                exit_code: 3,
                message: None
            }
        );
        assert_eq!(
            settle(StandaloneResult::Code(0)),
            StandaloneOutcome {
                exit_code: 0,
                message: None
            }
        );
    }

    #[test]
    fn a_string_result_is_printed_after_restore_and_leaves_exit_zero() {
        assert_eq!(
            settle(StandaloneResult::Text("brain saved: codex".to_string())),
            StandaloneOutcome {
                exit_code: 0,
                message: Some("brain saved: codex".to_string())
            }
        );
        // An empty string is falsy in `if (noticeMessage)`.
        assert_eq!(
            settle(StandaloneResult::Text(String::new())),
            StandaloneOutcome {
                exit_code: 0,
                message: None
            }
        );
    }

    #[test]
    fn void_keeps_exit_zero_and_prints_nothing() {
        assert_eq!(
            settle(StandaloneResult::Void),
            StandaloneOutcome {
                exit_code: 0,
                message: None
            }
        );
        assert_eq!(StandaloneResult::Void.exit_code(), 0);
        assert_eq!(StandaloneResult::Text("x".to_string()).exit_code(), 0);
    }

    #[test]
    fn a_failed_flow_reports_an_error_line_and_exits_one() {
        assert_eq!(
            settle_error("disk full"),
            StandaloneOutcome {
                exit_code: 1,
                message: Some("Error: disk full".to_string())
            }
        );
    }

    #[test]
    fn no_tty_returns_one_without_a_message() {
        assert_eq!(non_tty_outcome().exit_code, NON_TTY_EXIT_CODE);
        assert_eq!(non_tty_outcome().exit_code, 1);
        assert_eq!(non_tty_outcome().message, None);
    }

    // ---- the terminal bracket --------------------------------------------

    #[test]
    fn suspend_leaves_the_screen_and_pops_kitty_in_order() {
        let (mut screen, entered) = FullScreen::enter_full_screen();
        assert_eq!(entered, Some(crate::tui::terminal::FULL_SCREEN_ON));
        let mut gate = StdoutGate::new();
        let (mut tap, _) = StdinTap::install(true);

        let (writes, stdin_effects) = suspend_handover(&mut screen, &mut gate, &mut tap);
        assert_eq!(
            writes,
            vec![crate::tui::terminal::FULL_SCREEN_OFF, KITTY_POP]
        );
        assert!(!screen.active());
        assert!(gate.suspended());
        assert!(!tap.forwarding());
        assert_eq!(
            stdin_effects,
            vec![
                StdinEffect::RemoveDataListener,
                StdinEffect::SetRawMode(false)
            ]
        );
    }

    #[test]
    fn resume_reenters_clears_and_forwarding_again() {
        let (mut screen, _) = FullScreen::enter_full_screen();
        let mut gate = StdoutGate::new();
        let (mut tap, _) = StdinTap::install(true);
        suspend_handover(&mut screen, &mut gate, &mut tap);

        let (writes, stdin_effects) = resume_handover(&mut screen, &mut gate, &mut tap);
        assert_eq!(
            writes,
            vec![
                KITTY_PUSH,
                crate::tui::terminal::FULL_SCREEN_ON,
                CLEAR_FULL_SCREEN
            ]
        );
        assert!(screen.active());
        assert!(!gate.suspended());
        assert!(tap.forwarding());
        // Raw mode is restored by the forwarding switch, not emitted twice.
        assert_eq!(
            stdin_effects,
            vec![
                StdinEffect::SetRawMode(true),
                StdinEffect::AddDataListener,
                StdinEffect::Resume
            ]
        );
    }

    #[test]
    fn a_second_suspend_does_not_leave_the_screen_twice() {
        let (mut screen, _) = FullScreen::enter_full_screen();
        let mut gate = StdoutGate::new();
        let (mut tap, _) = StdinTap::install(true);
        suspend_handover(&mut screen, &mut gate, &mut tap);

        let (writes, stdin_effects) = suspend_handover(&mut screen, &mut gate, &mut tap);
        // Already out: only the kitty pop is still written (as TS does), the
        // stdin switch is already made.
        assert_eq!(writes, vec![KITTY_POP]);
        assert!(stdin_effects.is_empty());
    }

    #[test]
    fn restore_leaves_the_screen_once_and_pops_kitty() {
        let (mut screen, _) = FullScreen::enter_full_screen();
        assert_eq!(
            restore_writes(&mut screen),
            vec![crate::tui::terminal::FULL_SCREEN_OFF, KITTY_POP]
        );
        // A second restore has nothing left to leave.
        assert_eq!(restore_writes(&mut screen), vec![KITTY_POP]);
    }

    #[test]
    fn a_non_tty_tap_emits_no_stdin_effects_on_the_bracket() {
        let (mut screen, _) = FullScreen::enter_full_screen();
        let mut gate = StdoutGate::new();
        let (mut tap, _) = StdinTap::install(false);
        let (writes, stdin_effects) = suspend_handover(&mut screen, &mut gate, &mut tap);
        assert_eq!(
            writes,
            vec![crate::tui::terminal::FULL_SCREEN_OFF, KITTY_POP]
        );
        assert!(stdin_effects.is_empty());
        let (writes, stdin_effects) = resume_handover(&mut screen, &mut gate, &mut tap);
        assert_eq!(
            writes,
            vec![
                KITTY_PUSH,
                crate::tui::terminal::FULL_SCREEN_ON,
                CLEAR_FULL_SCREEN
            ]
        );
        assert!(stdin_effects.is_empty());
    }
}
