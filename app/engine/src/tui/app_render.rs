//! The App host's render switch (`src/tui/App.tsx` — the `body` IIFE and the
//! overlay early-returns), R8b.
//!
//! One call per frame: [`render`] asks the router what is showing
//! ([`Router::view`] carries the TS precedence), draws it with that screen's
//! own renderer and returns the canvas the terminal is painted from. The
//! rules that live OUTSIDE the screens are the ones here:
//!
//! 1. a parked question screen (confirm, ask, choose, searchable list, brain
//!    test) or the re-embed job takes the WHOLE window. In `App.tsx` those
//!    early-returns sit before the `NoticeContext` provider, so the app's
//!    notice is never painted over them — a question screen is not a frame
//!    with a notice slot, and a stale "removed bob" must not sit under the
//!    next question;
//! 2. every framed screen reserves one notice row above its footer, and the
//!    app's notice lands there ([`super::app::paint_notice`]) the way `Frame`
//!    consumes `NoticeContext` in the TS — including the chat's opening
//!    frame, which is a frame even while the session is still opening;
//! 3. the per-phantom placeholder ("no phantom selected") is not a frame: it
//!    paints its own fallback notice line ([`super::app::render_no_persona`]);
//! 4. where the TS body reads the props it hands a screen, the derivation is
//!    here — the file editor's filename and owning persona come from the
//!    router's path and the host's persona list, and the System screen's tab
//!    picks its renderer.
//!
//! What the host has not loaded yet never becomes half a screen: a screen
//! whose data is still missing renders the placeholder frame (the chat, which
//! has the opening frame, keeps it).
//!
//! Deliberately pure: no terminal, no fs, no threads.

use super::app::{self, Router, Screen, View};
use super::app_shell::RenderSync;
use super::ask::{self, AskState};
use super::brain_test::{self, BrainTestState};
use super::canvas::Canvas;
use super::chat::{self, ChatRuntime, ChatView};
use super::choose;
use super::configure::{self, ConfigureSnapshot, ConfigureView};
use super::confirm::{self, ConfirmState};
use super::create_persona::CreatePersona;
use super::dashboard::{self, HostSnapshot, PersonaSnapshot};
use super::doctor::{self, DoctorReport, DoctorView, Platform};
use super::file_editor::{self, FileEditorState};
use super::keys::{self, KeysSnapshot, KeysState};
use super::log_buffer::LogLine;
use super::log_sources::{self, LogSource};
use super::mcp::{self, McpServerRow};
use super::new_persona;
use super::reembed;
use super::search_list::{self, SearchListState};
use super::system::{self, SystemLogState, SystemSnapshot, SystemTab};
use super::wizard::Wizard;

/// The System screen's log read at one render: what the host read from the
/// source the Logs tab is showing.
pub struct SystemLogs<'a> {
    pub source: &'a LogSource,
    pub lines: &'a [LogLine],
    /// The read is still in flight (`reading…` in the status bar).
    pub loading: bool,
    /// `Date.now()` — the clock the time-range filter reads.
    pub now_ms: f64,
}

/// What the render scope reads beyond the router: the host's snapshots and
/// the screens' own state (the render-side counterpart of the dispatch's
/// `DispatchEnv` and `ScreenStates`).
pub struct RenderEnv<'a> {
    /// The version the frame's header prints.
    pub version: &'a str,
    /// `host` — the dashboard's table and the persona names.
    pub host: &'a HostSnapshot,
    /// `persona` — the selected phantom, when the name resolved.
    pub persona: Option<&'a PersonaSnapshot>,

    // --- screen data, loaded by the host on entry ---
    /// The chat session's view, once the session has opened.
    pub chat: Option<&'a ChatView>,
    /// The chat's live state: the scroll offset and the activity line while a
    /// turn runs (`Chat.tsx`'s runtime props).
    pub chat_runtime: ChatRuntime<'a>,
    /// The Configure screen's snapshot of the selected phantom.
    pub configure: Option<&'a ConfigureSnapshot>,
    /// The live `/status` reading behind Configure's badges (`None` =
    /// still gathering).
    pub configure_status: Option<&'a [(String, String)]>,
    /// The Keys screen's vault snapshot (secret NAMES only).
    pub keys: Option<&'a KeysSnapshot>,
    /// The System screen's overview snapshot.
    pub system: Option<&'a SystemSnapshot>,
    /// The Logs tab's read (the source at `system_state.source_idx`).
    pub system_logs: Option<SystemLogs<'a>>,
    /// The Doctor screen's report; `None` until the run answers.
    pub doctor_report: Option<&'a DoctorReport>,
    /// The live `/status` rows shown beside the checklist.
    pub doctor_status: &'a [(String, String)],
    pub doctor_running: bool,
    pub platform: Platform,
    /// The MCP screen's rows.
    pub mcp_servers: &'a [McpServerRow],
    /// `listArchives().length` — `None` while the count is being read.
    pub archive_count: Option<usize>,
    /// The file editor's state for the path the router holds.
    pub editor: Option<&'a FileEditorState>,
    /// The wizard's step.
    pub wizard: Option<&'a Wizard>,
    /// The create-persona flow's step.
    pub create_persona: Option<&'a CreatePersona>,

    // --- screen-local state (the screens' `useState`) ---
    pub dashboard_cursor: i64,
    pub configure_cursor: usize,
    pub keys_state: &'a KeysState,
    pub system_state: &'a SystemLogState,
    pub doctor_offset: usize,
    pub mcp_cursor: i32,
    pub new_persona_cursor: usize,

    // --- the question screens' and re-embed job's own state ---
    pub confirm_state: Option<&'a ConfirmState>,
    pub ask_state: Option<&'a AskState>,
    /// The Choose cursor; `None` starts on the request's initial value.
    pub choose_cursor: Option<usize>,
    pub search_state: Option<&'a SearchListState>,
    pub brain_test_state: Option<&'a BrainTestState>,
    /// The spinner frame the brain test is showing.
    pub brain_test_spinner: &'a str,
    /// Elapsed time of the re-embed job.
    pub reembed_elapsed_ms: f64,
}

/// What one render produced: the canvas to paint and the ref writes the same
/// render made, which the loop hands to [`Shell::after_render`] before the
/// next key.
///
/// [`Shell::after_render`]: super::app_shell::Shell::after_render
#[derive(Debug)]
pub struct RenderFrame {
    pub canvas: Canvas,
    /// The chat's `pageRef` / `promptWidthRef` / `view.offset` writes, made
    /// ONLY when the chat screen itself painted (`Chat.tsx`'s refs are written
    /// during Chat's render); `None` on every other frame, so the refs keep
    /// what the last chat render wrote.
    pub sync: Option<RenderSync>,
}

/// Render the app's current view into a fresh `cols` x `rows` canvas.
pub fn render(
    router: &Router,
    persona_present: bool,
    env: &RenderEnv<'_>,
    cols: usize,
    rows: usize,
) -> Canvas {
    render_frame(router, persona_present, env, cols, rows).canvas
}

/// Render the app's current view AND report the ref writes the render made:
/// the frame the loop paints, plus the metrics it must write back before the
/// next key (the chat's `page`, `prompt_width` and the clamped scroll offset).
pub fn render_frame(
    router: &Router,
    persona_present: bool,
    env: &RenderEnv<'_>,
    cols: usize,
    rows: usize,
) -> RenderFrame {
    let notice = router.notice();
    let version = env.version;
    let mut sync: Option<RenderSync> = None;
    let canvas = match router.view(persona_present) {
        View::Confirm => match router.confirm() {
            Some(request) => {
                let fresh = ConfirmState::for_request(request);
                let state = env.confirm_state.unwrap_or(&fresh);
                confirm::render_confirm(request, state, version, cols, rows)
            }
            None => placeholder(notice, cols, rows),
        },
        View::Ask { .. } => match router.ask() {
            Some(parked) => {
                let fresh = AskState::for_request(&parked.request);
                let state = env.ask_state.unwrap_or(&fresh);
                // The app's own askValue parks with no back/quit gate: esc
                // is the cancel, ^q was already handled by the global key.
                ask::render_ask(&parked.request, state, false, false, version, cols, rows)
            }
            None => placeholder(notice, cols, rows),
        },
        View::Choose { .. } => match router.choose() {
            Some(parked) => {
                // A fresh choose screen starts on the request's current value.
                let cursor = env
                    .choose_cursor
                    .unwrap_or_else(|| parked.request.initial_cursor());
                choose::render_choose(&parked.request, cursor, false, false, version, cols, rows)
            }
            None => placeholder(notice, cols, rows),
        },
        View::SearchList { .. } => match router.search_ask() {
            Some(parked) => {
                let fresh = SearchListState::for_request(&parked.request);
                let state = env.search_state.unwrap_or(&fresh);
                search_list::render_search_list(&parked.request, state, version, cols, rows)
            }
            None => placeholder(notice, cols, rows),
        },
        View::BrainTest => match router.brain_test() {
            Some(request) => {
                let fresh = BrainTestState::testing();
                let state = env.brain_test_state.unwrap_or(&fresh);
                brain_test::render_brain_test(
                    request,
                    state,
                    env.brain_test_spinner,
                    version,
                    cols,
                    rows,
                )
            }
            None => placeholder(notice, cols, rows),
        },
        View::Reembed => match router.reembed() {
            Some(job) => reembed::render_reembed(
                &job.space,
                &job.state,
                env.reembed_elapsed_ms,
                version,
                cols,
                rows,
            ),
            None => placeholder(notice, cols, rows),
        },
        View::ChatOpening => framed(
            app::render_chat_opening(router.persona_name(), version, cols, rows),
            rows,
            notice,
        ),
        View::NoPersona => placeholder(notice, cols, rows),
        View::Screen(screen) => match screen_canvas(router, screen, env, cols, rows) {
            Some((canvas, metrics)) => {
                sync = metrics;
                framed(canvas, rows, notice)
            }
            None => placeholder(notice, cols, rows),
        },
    };
    RenderFrame { canvas, sync }
}

/// One screen of the `body` switch: its canvas and, for the chat screen, the
/// ref writes the chat render made. `None` when the host has not built that
/// screen's data yet.
fn screen_canvas(
    router: &Router,
    screen: Screen,
    env: &RenderEnv<'_>,
    cols: usize,
    rows: usize,
) -> Option<(Canvas, Option<RenderSync>)> {
    let version = env.version;
    let mut metrics: Option<RenderSync> = None;
    let canvas = match screen {
        // The session's view is the host's: a chat whose session is armed
        // but not yet read out keeps the opening frame.
        Screen::Chat => match env.chat {
            Some(view) => {
                let frame = chat::render_chat_frame(view, &env.chat_runtime, version, cols, rows);
                metrics = Some(RenderSync {
                    page: frame.metrics.page,
                    prompt_width: frame.metrics.prompt_width,
                    chat_offset: Some(frame.offset),
                });
                frame.canvas
            }
            None => app::render_chat_opening(router.persona_name(), version, cols, rows),
        },
        Screen::Dashboard => dashboard::render_dashboard(
            env.host,
            cols,
            rows,
            // `cursor` is the table's row pointer; -1 (an empty host walked
            // down) has no selected row, which 0 also draws on an empty table.
            env.dashboard_cursor.max(0) as usize,
        ),
        Screen::Persona => {
            let view = ConfigureView {
                persona: env.configure?,
                status: env.configure_status,
                cursor: env.configure_cursor,
                version,
            };
            configure::render_configure(&view, cols, rows)
        }
        Screen::Keys => keys::render_keys(env.keys?, env.keys_state, version, cols, rows),
        Screen::System => match env.system_state.tab {
            SystemTab::Overview => system::render_system_overview(env.system?, version, cols, rows),
            SystemTab::Logs => match &env.system_logs {
                Some(logs) => system::render_system_logs(
                    logs.source,
                    logs.lines,
                    env.system_state,
                    logs.loading,
                    logs.now_ms,
                    version,
                    cols,
                    rows,
                ),
                // The host has not read the source yet: the tab is the
                // loading pane, not a missing screen.
                None => {
                    let empty = log_sources::empty_source();
                    system::render_system_logs(
                        &empty,
                        &[],
                        env.system_state,
                        true,
                        0.0,
                        version,
                        cols,
                        rows,
                    )
                }
            },
        },
        Screen::Doctor => {
            let view = DoctorView {
                report: env.doctor_report,
                status: env.doctor_status,
                running: env.doctor_running,
                version,
                platform: env.platform,
            };
            doctor::render_doctor(&view, cols, rows, env.doctor_offset)
        }
        Screen::Mcp => mcp::render_mcp(
            env.persona?.name.as_str(),
            env.mcp_servers,
            env.mcp_cursor,
            version,
            cols,
            rows,
        ),
        Screen::NewPersona => new_persona::render_new_persona(
            env.new_persona_cursor,
            env.archive_count,
            version,
            cols,
            rows,
        ),
        Screen::CreatePersona => env.create_persona?.render(version, cols, rows),
        Screen::Wizard => env.wizard?.render(version, cols, rows),
        // `editorPath.split("/").pop()` and the persona whose name the path
        // carries (`host.personas.find((p) => editorPath.includes(p.name))`).
        Screen::Editor => {
            let path = router.editor_path()?;
            let filename = path.rsplit('/').next().unwrap_or(path);
            let persona_name = env
                .host
                .personas
                .iter()
                .find(|p| path.contains(&p.name))
                .map(|p| p.name.as_str())
                .unwrap_or("");
            file_editor::render_file_editor(
                env.editor?,
                persona_name,
                filename,
                version,
                cols,
                rows,
            )
        }
    };
    Some((canvas, metrics))
}

/// Paint the notice into the frame's reserved row (the screens draw their
/// own frame; `Frame`'s `NoticeContext` is what puts the notice there in the
/// TS).
fn framed(mut canvas: Canvas, rows: usize, notice: Option<&str>) -> Canvas {
    app::paint_notice(&mut canvas, rows, notice);
    canvas
}

/// A per-phantom screen with no phantom to show: the warn line plus the
/// fallback notice line the frameless placeholder owns.
fn placeholder(notice: Option<&str>, cols: usize, rows: usize) -> Canvas {
    app::render_no_persona(notice, cols, rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{RouterOptions, Screen};
    use crate::tui::ask::AskRequest;
    use crate::tui::brain_test::BrainTestRequest;
    use crate::tui::choose::{ChooseOption, ChooseRequest};
    use crate::tui::configure::ConfigureSnapshot;
    use crate::tui::confirm::{ConfirmRequest, Consequence};
    use crate::tui::keys::KeysState;
    use crate::tui::log_buffer::LogLine;
    use crate::tui::mcp::McpProbeStatus;
    use crate::tui::reembed::ReembedState;
    use crate::tui::search_list::SearchListRequest;
    use crate::tui::wizard::WizardProps;

    const VERSION: &str = "0.1.0-dev";
    const COLS: usize = 100;
    const ROWS: usize = 40;

    fn host() -> HostSnapshot {
        let persona = |name: &str, is_default: bool| PersonaSnapshot {
            name: name.to_string(),
            is_default,
            autostart: is_default,
            complete: true,
            brain: Some("claude".to_string()),
            channels: vec!["cli only".to_string()],
            memory_db_bytes: Some(212_992),
        };
        HostSnapshot {
            version: VERSION.to_string(),
            service_active: Some(true),
            update_channel: "stable".to_string(),
            default_persona: "alice".to_string(),
            personas_dir: "/tmp/pb-tui-AAAAAA/data/phantombot/personas".to_string(),
            personas: vec![persona("alice", true), persona("bob", false)],
        }
    }

    fn configure_snapshot() -> ConfigureSnapshot {
        ConfigureSnapshot {
            name: "alice".to_string(),
            is_default: true,
            autostart: true,
            autostart_mode: Some("login".to_string()),
            complete: true,
            release_channel: "stable".to_string(),
            can_set_default: true,
            can_set_release: true,
            identity_missing: false,
            brain_configured: true,
            resolved_harness: Some("claude".to_string()),
            mcp_servers: Some(0),
        }
    }

    fn system_snapshot() -> SystemSnapshot {
        SystemSnapshot {
            captured_at: "2026-12-22T03:15:00.000Z".to_string(),
            services: vec![system::ServiceMetric {
                id: "daemon".to_string(),
                state: system::SystemState::Healthy,
                detail: "running".to_string(),
                last: None,
                next: None,
                runs: None,
                failures: None,
                history: vec![],
            }],
        }
    }

    fn log_line(msg: &str) -> LogLine {
        LogLine {
            at: 1_800_000_000_000,
            level: "info".to_string(),
            msg: msg.to_string(),
            r#type: Some("tick".to_string()),
            persona: Some("alice".to_string()),
            raw: String::new(),
        }
    }

    fn confirm_req(title: &str) -> ConfirmRequest {
        ConfirmRequest {
            title: title.to_string(),
            consequence: Consequence::default(),
            danger: false,
            confirm_name: None,
        }
    }

    fn choose_req() -> ChooseRequest {
        ChooseRequest {
            title: "Pick a tone".to_string(),
            options: vec![
                ChooseOption {
                    value: "a".to_string(),
                    label: "A".to_string(),
                    hint: None,
                },
                ChooseOption {
                    value: "b".to_string(),
                    label: "B".to_string(),
                    hint: None,
                },
            ],
            initial: Some("b".to_string()),
            description: None,
        }
    }

    fn search_req() -> SearchListRequest {
        SearchListRequest {
            title: "Pick a model".to_string(),
            banner: None,
            description: None,
            options: vec![ChooseOption {
                value: "a".to_string(),
                label: "A".to_string(),
                hint: None,
            }],
            initial: None,
        }
    }

    fn ask_req() -> AskRequest {
        AskRequest {
            title: "Name".to_string(),
            description: None,
            hint: None,
            masked: false,
            initial: None,
            allow_empty: false,
        }
    }

    fn brain_req() -> BrainTestRequest {
        BrainTestRequest::new("alice", "claude")
    }

    fn reembed_state() -> ReembedState {
        ReembedState {
            done: 2,
            total: 5,
            path: "/tmp/x".to_string(),
            errors: 0,
            finished: false,
            error: None,
        }
    }

    fn router_on(screen: Screen) -> Router {
        let mut router = Router::new(RouterOptions {
            start_persona: Some("alice".to_string()),
            default_persona: "phantom".to_string(),
            ..Default::default()
        });
        if screen != Screen::Chat {
            router.go(screen);
        }
        router
    }

    /// Everything a render scope needs, with the screen data unset.
    struct Scope {
        host: HostSnapshot,
        keys_state: KeysState,
        system_state: SystemLogState,
    }

    impl Scope {
        fn new() -> Self {
            Scope {
                host: host(),
                keys_state: KeysState::default(),
                system_state: SystemLogState::default(),
            }
        }

        fn env<'a>(&'a self, version: &'a str) -> RenderEnv<'a> {
            RenderEnv {
                version,
                host: &self.host,
                persona: self.host.personas.first(),
                chat: None,
                chat_runtime: ChatRuntime::default(),
                configure: None,
                configure_status: None,
                keys: None,
                system: None,
                system_logs: None,
                doctor_report: None,
                doctor_status: &[],
                doctor_running: false,
                platform: Platform::Linux,
                mcp_servers: &[],
                archive_count: None,
                editor: None,
                wizard: None,
                create_persona: None,
                dashboard_cursor: 0,
                configure_cursor: 0,
                keys_state: &self.keys_state,
                system_state: &self.system_state,
                doctor_offset: 0,
                mcp_cursor: 0,
                new_persona_cursor: 0,
                confirm_state: None,
                ask_state: None,
                choose_cursor: None,
                search_state: None,
                brain_test_state: None,
                brain_test_spinner: "",
                reembed_elapsed_ms: 0.0,
            }
        }
    }

    fn assert_framed_by_renderer(canvas: &Canvas, mut want: Canvas, rows: usize, notice: &str) {
        app::paint_notice(&mut want, rows, Some(notice));
        assert_eq!(canvas.screen(), want.screen());
        assert_eq!(canvas.line(rows - 3).trim(), notice);
    }

    /// A conversation taller than the transcript window, so the chat render
    /// clamps a scroll offset and reports refs.
    fn tall_chat_view() -> chat::ChatView {
        use crate::tui::transcript_store::{ChatMessage, ChatRole};
        use std::rc::Rc;
        let mut view = chat::ChatView::new("alice", "stable");
        view.messages = (0..20)
            .map(|i| {
                Rc::new(ChatMessage::new(
                    if i % 2 == 0 {
                        ChatRole::User
                    } else {
                        ChatRole::Assistant
                    },
                    format!("message {i}"),
                    0.0,
                ))
            })
            .collect();
        view
    }

    #[test]
    fn a_chat_frame_hands_back_the_refs_the_next_key_reads() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Chat);
        router.set_session("alice");
        let view = tall_chat_view();
        let mut env = scope.env(VERSION);
        env.chat = Some(&view);
        let frame = render_frame(&router, true, &env, COLS, ROWS);
        let sync = frame.sync.expect("a chat frame reports its ref writes");
        assert_eq!(sync.chat_offset, Some(0), "the live end is offset 0");
        let metrics = chat::chat_metrics(&view, COLS, ROWS);
        assert_eq!(sync.page, metrics.page);
        assert_eq!(sync.prompt_width, metrics.prompt_width);
        assert!(sync.page > 0);
        // The frame itself is exactly what the plain render paints.
        let plain = render(&router, true, &env, COLS, ROWS);
        assert_eq!(frame.canvas.screen(), plain.screen());
    }

    #[test]
    fn a_scrolled_chat_frame_reports_the_clamped_offset() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Chat);
        router.set_session("alice");
        let view = tall_chat_view();
        let mut env = scope.env(VERSION);
        env.chat = Some(&view);
        env.chat_runtime = chat::ChatRuntime {
            scroll: 1_000_000,
            ..chat::ChatRuntime::default()
        };
        let frame = render_frame(&router, true, &env, COLS, ROWS);
        let offset = frame.sync.expect("chat refs").chat_offset.unwrap();
        assert!(offset > 0, "past the top the window clamps, it is not 0");
        assert!(offset < 1_000_000, "the reported offset is the clamped one");
    }

    #[test]
    fn a_non_chat_frame_makes_no_ref_writes() {
        let scope = Scope::new();
        let router = router_on(Screen::Dashboard);
        let env = scope.env(VERSION);
        assert!(render_frame(&router, true, &env, COLS, ROWS).sync.is_none());
    }

    #[test]
    fn the_chat_opening_frame_makes_no_ref_writes() {
        // An armed session with no view yet still paints the opening frame:
        // there is no chat render to write refs.
        let scope = Scope::new();
        let mut router = router_on(Screen::Chat);
        router.set_session("alice");
        let env = scope.env(VERSION);
        assert!(render_frame(&router, true, &env, COLS, ROWS).sync.is_none());
    }

    #[test]
    fn a_screen_frame_carries_the_notice_in_the_reserved_row() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Dashboard);
        router.set_notice("removed bob — archived");
        let canvas = render(&router, true, &scope.env(VERSION), COLS, ROWS);

        let want = dashboard::render_dashboard(&scope.host, COLS, ROWS, 0);
        assert_framed_by_renderer(&canvas, want, ROWS, "removed bob — archived");
    }

    #[test]
    fn the_chat_opening_frame_is_still_framed_and_takes_the_notice() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Chat);
        router.set_notice("starting");
        // The session has not opened: the router says ChatOpening.
        let canvas = render(&router, true, &scope.env(VERSION), COLS, ROWS);
        let want = app::render_chat_opening("alice", VERSION, COLS, ROWS);
        assert_framed_by_renderer(&canvas, want, ROWS, "starting");

        // An armed session with no view yet keeps the same opening frame.
        router.set_session("alice");
        let canvas = render(&router, true, &scope.env(VERSION), COLS, ROWS);
        let want = app::render_chat_opening("alice", VERSION, COLS, ROWS);
        assert_framed_by_renderer(&canvas, want, ROWS, "starting");
    }

    #[test]
    fn an_open_chat_renders_its_view() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Chat);
        router.set_session("alice");
        let view = ChatView::new("alice", "channel: stable · autostart: login");
        let mut env = scope.env(VERSION);
        env.chat = Some(&view);
        let canvas = render(&router, true, &env, COLS, ROWS);
        let want = chat::render_chat(&view, VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());
    }

    #[test]
    fn a_query_screen_takes_the_whole_window_and_the_notice_never_paints_over_it() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Dashboard);
        router.set_notice("removed bob");
        router.park_confirm(confirm_req("Remove bob from this host?"));
        let canvas = render(&router, true, &scope.env(VERSION), COLS, ROWS);
        let request = confirm_req("Remove bob from this host?");
        let state = ConfirmState::for_request(&request);
        let want = confirm::render_confirm(&request, &state, VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());
        assert!(
            !canvas.screen().contains("removed bob"),
            "the notice must not paint over a question screen"
        );
    }

    #[test]
    fn the_overlay_precedence_matches_the_router() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Dashboard);
        router.set_notice("saved");
        router.park_ask(ask_req());
        router.park_choose(choose_req());
        router.park_search(search_req());
        router.park_brain_test(brain_req());
        // The first parked overlay in `App.tsx`'s early-returns is the ask.
        let canvas = render(&router, true, &scope.env(VERSION), COLS, ROWS);
        let state = AskState::for_request(&ask_req());
        let want = ask::render_ask(&ask_req(), &state, false, false, VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());

        router.take_ask();
        let canvas = render(&router, true, &scope.env(VERSION), COLS, ROWS);
        let request = choose_req();
        let want = choose::render_choose(
            &request,
            request.initial_cursor(),
            false,
            false,
            VERSION,
            COLS,
            ROWS,
        );
        assert_eq!(canvas.screen(), want.screen());
    }

    #[test]
    fn a_choose_screen_starts_on_the_requests_initial_value() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Chat);
        router.park_choose(choose_req());
        let request = choose_req();
        let initial = request.initial_cursor();
        assert_eq!(initial, 1);
        let canvas = render(&router, true, &scope.env(VERSION), COLS, ROWS);
        let want = choose::render_choose(&request, initial, false, false, VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());

        // The screen's own cursor wins once it has moved.
        let mut env = scope.env(VERSION);
        let moved = 0;
        env.choose_cursor = Some(moved);
        let canvas = render(&router, true, &env, COLS, ROWS);
        let want = choose::render_choose(&request, moved, false, false, VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());
    }

    #[test]
    fn a_search_list_renders_its_state_and_a_brain_test_its_spinner() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Chat);
        router.park_search(search_req());
        let canvas = render(&router, true, &scope.env(VERSION), COLS, ROWS);
        let state = SearchListState::for_request(&search_req());
        let want = search_list::render_search_list(&search_req(), &state, VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());

        let mut router = router_on(Screen::Chat);
        router.park_brain_test(brain_req());
        let mut env = scope.env(VERSION);
        env.brain_test_spinner = "⠋";
        let canvas = render(&router, true, &env, COLS, ROWS);
        let state = BrainTestState::testing();
        let want = brain_test::render_brain_test(&brain_req(), &state, "⠋", VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());
    }

    #[test]
    fn a_reembed_job_owns_the_window_without_a_notice_row() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Chat);
        router.set_notice("notice-sentinel");
        router.start_reembed("all", reembed_state());
        let canvas = render(&router, true, &scope.env(VERSION), COLS, ROWS);
        let want = reembed::render_reembed("all", &reembed_state(), 0.0, VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());
        assert!(!canvas.screen().contains("notice-sentinel"));
    }

    #[test]
    fn a_missing_phantom_is_the_placeholder_with_its_notice() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Persona);
        router.set_notice("no phantom");
        // The selected name resolved to nothing in the host snapshot.
        let canvas = render(&router, false, &scope.env(VERSION), COLS, ROWS);
        let want = app::render_no_persona(Some("no phantom"), COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());
    }

    #[test]
    fn configure_renders_from_the_snapshot_status_and_cursor() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Persona);
        router.set_notice("saved alice");
        let snapshot = configure_snapshot();
        let status = vec![("chain".to_string(), "claude".to_string())];
        let mut env = scope.env(VERSION);
        env.configure = Some(&snapshot);
        env.configure_status = Some(&status);
        env.configure_cursor = 3;
        let canvas = render(&router, true, &env, COLS, ROWS);
        let view = ConfigureView {
            persona: &snapshot,
            status: Some(&status),
            cursor: 3,
            version: VERSION,
        };
        let want = configure::render_configure(&view, COLS, ROWS);
        assert_framed_by_renderer(&canvas, want, ROWS, "saved alice");
    }

    #[test]
    fn a_screen_whose_data_has_not_loaded_is_the_placeholder_not_half_a_screen() {
        let scope = Scope::new();
        let router = router_on(Screen::Persona);
        let canvas = render(&router, true, &scope.env(VERSION), COLS, ROWS);
        let want = app::render_no_persona(None, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());
    }

    #[test]
    fn the_system_screen_switches_renderers_on_the_tab() {
        let mut scope = Scope::new();
        let router = router_on(Screen::System);
        let snapshot = system_snapshot();
        let mut env = scope.env(VERSION);
        env.system = Some(&snapshot);
        let canvas = render(&router, true, &env, COLS, ROWS);
        let want = system::render_system_overview(&snapshot, VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());

        // Logs tab with a read in hand.
        scope.system_state.tab = SystemTab::Logs;
        let source = log_sources::empty_source();
        let lines = vec![log_line("tick fired")];
        let mut env = scope.env(VERSION);
        env.system_logs = Some(SystemLogs {
            source: &source,
            lines: &lines,
            loading: false,
            now_ms: 1_800_000_000_000.0,
        });
        let canvas = render(&router, true, &env, COLS, ROWS);
        let want = system::render_system_logs(
            &source,
            &lines,
            &scope.system_state,
            false,
            1_800_000_000_000.0,
            VERSION,
            COLS,
            ROWS,
        );
        assert_eq!(canvas.screen(), want.screen());

        // Logs tab before the host has read the source: the loading pane.
        let env = scope.env(VERSION);
        let canvas = render(&router, true, &env, COLS, ROWS);
        let empty = log_sources::empty_source();
        let want = system::render_system_logs(
            &empty,
            &[],
            &scope.system_state,
            true,
            0.0,
            VERSION,
            COLS,
            ROWS,
        );
        assert_eq!(canvas.screen(), want.screen());
    }

    #[test]
    fn doctor_renders_from_its_report_status_and_offset() {
        let scope = Scope::new();
        let router = router_on(Screen::Doctor);
        let status = vec![("chain".to_string(), "claude".to_string())];
        let mut env = scope.env(VERSION);
        env.doctor_status = &status;
        env.doctor_offset = 2;
        let canvas = render(&router, true, &env, COLS, ROWS);
        let view = DoctorView {
            report: None,
            status: &status,
            running: false,
            version: VERSION,
            platform: Platform::Linux,
        };
        let want = doctor::render_doctor(&view, COLS, ROWS, 2);
        assert_eq!(canvas.screen(), want.screen());
    }

    #[test]
    fn the_mcp_screen_ticks_its_rows_with_the_selected_persona_name() {
        let scope = Scope::new();
        let router = router_on(Screen::Mcp);
        let rows = vec![McpServerRow {
            name: "memory".to_string(),
            transport: "stdio".to_string(),
            auth: None,
            target: Some("phantombot mcp memory".to_string()),
            tools: Some(3),
            status: McpProbeStatus::Ok,
            detail: Some("3 tools".to_string()),
            secrets: vec![],
        }];
        let mut env = scope.env(VERSION);
        env.mcp_servers = &rows;
        env.mcp_cursor = 0;
        let canvas = render(&router, true, &env, COLS, ROWS);
        let want = mcp::render_mcp("alice", &rows, 0, VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());
    }

    #[test]
    fn the_keys_screen_renders_its_vault_snapshot_and_cursor() {
        let scope = Scope::new();
        let router = router_on(Screen::Keys);
        let snapshot = KeysSnapshot {
            name: "alice".to_string(),
            ..Default::default()
        };
        let mut env = scope.env(VERSION);
        env.keys = Some(&snapshot);
        let canvas = render(&router, true, &env, COLS, ROWS);
        let want = keys::render_keys(&snapshot, &scope.keys_state, VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());
    }

    #[test]
    fn the_file_editor_reads_the_filename_and_owning_persona_from_its_path() {
        let scope = Scope::new();
        let mut router = router_on(Screen::Editor);
        router.open_editor("/home/x/personas/bob/SOUL.md");
        let state = FileEditorState::loaded("you are bob\n");
        let mut env = scope.env(VERSION);
        env.editor = Some(&state);
        let canvas = render(&router, true, &env, COLS, ROWS);
        let want = file_editor::render_file_editor(&state, "bob", "SOUL.md", VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());
    }

    #[test]
    fn the_wizard_create_persona_and_new_persona_render_their_own_state() {
        let scope = Scope::new();
        let router = router_on(Screen::Wizard);
        let wizard = Wizard::new(WizardProps {
            start_at_identity: false,
            initial_name: None,
            existing_names: vec!["alice".to_string()],
            on_back: false,
            on_quit: true,
            on_import: true,
        });
        let mut env = scope.env(VERSION);
        env.wizard = Some(&wizard);
        let canvas = render(&router, true, &env, COLS, ROWS);
        assert_eq!(canvas.screen(), wizard.render(VERSION, COLS, ROWS).screen());

        let router = router_on(Screen::CreatePersona);
        let create = CreatePersona::new(vec!["alice".to_string()]);
        let mut env = scope.env(VERSION);
        env.create_persona = Some(&create);
        let canvas = render(&router, true, &env, COLS, ROWS);
        assert_eq!(canvas.screen(), create.render(VERSION, COLS, ROWS).screen());

        let router = router_on(Screen::NewPersona);
        let mut env = scope.env(VERSION);
        env.new_persona_cursor = 1;
        env.archive_count = Some(4);
        let canvas = render(&router, true, &env, COLS, ROWS);
        let want = new_persona::render_new_persona(1, Some(4), VERSION, COLS, ROWS);
        assert_eq!(canvas.screen(), want.screen());
    }
}
