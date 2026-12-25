//! The production command executor: what a screen callback does to the host
//! (`src/tui/App.tsx`, item 14b).
//!
//! [`super::app_dispatch`] returns a [`HostCommand`] for every screen
//! callback that needs the host — a flow, an fs write, a background job — and
//! the driver hands it to its [`DriverHost::command`](super::driver::DriverHost::command).
//! This module is the host end of those callbacks: it performs what the
//! command asks on the shell's state and the host. The repaint that follows is
//! the loop's, never the command's: React re-renders after a handler with the
//! state the handler left behind.
//!
//! One command family per function, each pinned by tests over a recording
//! [`EffectsHost`] or a temp file:
//!
//! - the doctor run — `RunDoctor(name)` from the Dashboard's `d` row and
//!   `DoctorRerun` from `a` on the Doctor screen ([`doctor`]);
//! - the file editor's write — `FileEditorSave` from `ctrl+s` / `Save & exit`
//!   ([`file_editor_save`]);
//! - the chat send/abort — `ChatSend` and `ChatAbort` on the open session
//!   ([`chat_send`], [`chat_abort`]).
//!
//! Deliberately free of the terminal: what a command does is a call on the
//! effects host, the snapshot, the session or the file, so every rule is
//! pinned without a TTY.

use std::rc::Rc;

use super::app_dispatch::{editor_result_notice, HostCommand};
use super::app_host::{self, EffectsHost};
use super::app_shell::Shell;
use super::chat_session::ChatSession;
use super::file_editor::FileEditorAction;
use super::slash::command_name;
use super::snapshot::HostSnapshot;
use super::transcript_store::{ChatMessage, ChatRole};
use super::turn_runner::TurnStart;
use crate::channels::commands::AfterSend;

/// What [`chat_send`] leaves for the host. Both kinds of work run from
/// [`DriverHost::painted`](super::driver::DriverHost::painted), never inside
/// the command: the frame that shows the reply (or the prompt and its busy
/// row) must reach the terminal first.
#[derive(Debug)]
pub enum ChatSent {
    /// Not a chat send: another command family's.
    NotMine,
    /// Nothing is left to do: answered in place, a quit, or a prompt queued
    /// behind the turn it interrupted.
    Done,
    /// The reply is in the transcript. Run this once it has been painted:
    /// `/update` and `/restart` end the process.
    AfterReply(AfterSend),
    /// A turn started. The host drives it (`ChatSession::drive_turn`), off the
    /// loop's thread, or no key (`^c`, `/stop`, the next prompt) is read
    /// before the turn has ended.
    Turn(TurnStart),
}

/// `HostCommand::RunDoctor(name)` (the Dashboard's `d` row) and
/// `HostCommand::DoctorRerun` (`a` on the Doctor screen). Returns `true` when
/// the command was a doctor run.
///
/// The dashboard's `onDoctor` clears the previous run's report and rows
/// BEFORE it starts, so a stale report never flashes as THIS persona's; the
/// Doctor screen's own rerun keeps the old report while the checks run
/// (`App.tsx` `runTheDoctor()` with no name). The launch goes through
/// [`app_host::run_the_doctor`] with the snapshot's `chain` hint for the live
/// `/status` probes — `host.personas.find(p => p.name === target)?.chain` —
/// so the report and the probes arrive as separate answers.
pub fn doctor(
    shell: &mut Shell,
    host: &mut dyn EffectsHost,
    snapshot: &HostSnapshot,
    command: &HostCommand,
) -> bool {
    let (who, clear) = match command {
        HostCommand::RunDoctor(name) => (Some(name.as_str()), true),
        HostCommand::DoctorRerun => (None, false),
        _ => return false,
    };
    if clear {
        shell.effects.clear_doctor();
    }
    // The Dashboard row already switched the persona in the dispatch
    // (`open_doctor_for`); the Doctor screen's rerun runs for the persona the
    // screen is showing (`personaName`).
    let persona_name = shell.router.persona_name().to_string();
    let target = who.unwrap_or(persona_name.as_str()).to_string();
    let chain = snapshot
        .personas
        .iter()
        .find(|p| p.name == target)
        .map(|p| p.chain.as_slice());
    app_host::run_the_doctor(&mut shell.effects, who, &persona_name, chain, host);
    true
}

/// `HostCommand::FileEditorSave { text, exit }`: write the editor's buffer to
/// the file the screen was opened on (`Bun.write(props.path, text)`), then
/// tell the screen whether it worked. Returns `true` when the command was a
/// save.
///
/// `ctrl+s` saves in place — [`FileEditorState::save_succeeded`] makes the
/// buffer match the file and the screen stays — while "Save & exit" also
/// leaves the screen with the same notice as the key path
/// (`<file> saved — restart to load it`, [`editor_result_notice`]). A failed
/// write keeps the user on the screen with `save failed: <message>`, never
/// loses the buffer.
///
/// [`FileEditorState::save_succeeded`]: super::file_editor::FileEditorState::save_succeeded
/// [`editor_result_notice`]: super::app_dispatch::editor_result_notice
pub fn file_editor_save(shell: &mut Shell, command: &HostCommand) -> bool {
    let HostCommand::FileEditorSave { text, exit } = command else {
        return false;
    };
    let Some(path) = shell.router.editor_path().map(str::to_string) else {
        return false;
    };
    let Some(editor) = shell.states.editor.as_mut() else {
        return false;
    };
    let action = match bun_write(&path, text) {
        Ok(()) => editor.save_succeeded(text, *exit),
        Err(error) => editor.save_failed(error.to_string()),
    };
    // "Save & exit" leaves through the same door as a clean `esc`: the notice
    // names the file, and the editor closes back to the screen it came from.
    if let FileEditorAction::Exit(result) = action {
        let file = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_string();
        shell
            .router
            .set_notice(editor_result_notice(&result, &file));
        shell.router.close_editor();
        // The view changed outside `dispatch`, so the screen it lands on
        // mounts fresh here, like after a clean `esc`. The editor only opens
        // on a persona, so there is one to show.
        shell.states.enter_view(shell.router.view(true));
    }
    true
}

/// `Bun.write(path, text)`: like `std::fs::write`, but a missing parent
/// folder is created instead of failing the save.
fn bun_write(path: &str, text: &str) -> std::io::Result<()> {
    match std::fs::write(path, text) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = std::path::Path::new(path).parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, text)
        }
        result => result,
    }
}

/// `HostCommand::ChatAbort` — `^c` on chat: `session.abortTurn("stop")`.
///
/// The turn stops at its next checkpoint and whatever text already streamed
/// stays; the reason is `"stop"`, the same one `/stop` records. The
/// controller belongs to the session, so the screen can leave without
/// cancelling the turn.
pub fn chat_abort(session: &mut ChatSession, command: &HostCommand) -> bool {
    if !matches!(command, HostCommand::ChatAbort) {
        return false;
    }
    session.abort_turn("stop");
    true
}

/// `HostCommand::ChatSend { text, attached }` — `sendBox` in `Chat.tsx`.
///
/// `commandName(text)` decides the path. A command is answered by the session
/// itself (`runCommand`): the user bubble and an `…` reply slot land in the
/// transcript first, the reply is patched into the slot, and `afterSend`
/// (the process-ending `/update` and `/restart`) is handed back, to run
/// strictly after the reply is on screen ([`ChatSent::AfterReply`]). `/quit`
/// leaves the app through the router's quit request — the driver ends the
/// loop. Anything else is a turn: `submit`
/// with the box's attached-image lines, which interrupts any turn already in
/// flight. The turn is started here and driven by the host
/// ([`ChatSent::Turn`]).
///
/// `now_ms` is the caller's clock (`Date.now()` in the TS): the timestamps
/// of the appended pair and the turn start.
pub fn chat_send(
    shell: &mut Shell,
    session: &mut ChatSession,
    command: &HostCommand,
    now_ms: u64,
) -> ChatSent {
    let HostCommand::ChatSend { text, attached } = command else {
        return ChatSent::NotMine;
    };
    // `sendBox`: `commandName(text) !== undefined` — the attached form only
    // ever goes to a turn.
    if command_name(text).is_none() {
        return match session.runner_mut().submit(attached, now_ms) {
            Some(start) => ChatSent::Turn(start),
            None => ChatSent::Done,
        };
    }
    // `runCommand`'s first line: the viewport snaps back to the live end.
    let _ = shell.command_started();
    let at = now_ms as f64;
    let user = Rc::new(ChatMessage::new(ChatRole::User, text.clone(), at));
    let slot = Rc::new(ChatMessage::new(ChatRole::Assistant, "\u{2026}", at));
    session
        .runner_mut()
        .transcript_mut()
        .append(vec![user, Rc::clone(&slot)]);
    match session.command(text) {
        Ok(Some(result)) => {
            // `/quit` (#731): the same exit `^q` takes, nothing left to show.
            if result.quit {
                shell.router.request_quit();
                return ChatSent::Done;
            }
            let reply = result.reply.clone();
            let _ = session
                .runner_mut()
                .transcript_mut()
                .patch(&slot, |message| ChatMessage {
                    text: reply.clone(),
                    ..message.clone()
                });
            // Strictly after the reply is on screen: `/update` and `/restart`
            // end this process, and a heads-up that lands after the process
            // dies is no heads-up at all. Patched is not painted, so the
            // host runs it once the frame is out.
            if let Some(after) = result.after_send {
                return ChatSent::AfterReply(after);
            }
        }
        // A command name the box matched is always answered by the session
        // (unknown ones get the unknown-command reply); nothing to patch.
        Ok(None) => {}
        Err(message) => {
            let error = message.clone();
            let _ = session
                .runner_mut()
                .transcript_mut()
                .patch(&slot, |message| ChatMessage {
                    error: Some(error.clone()),
                    ..message.clone()
                });
        }
    }
    ChatSent::Done
}

#[cfg(test)]
mod tests {
    use super::super::app::RouterOptions;
    use super::super::app_host::{apply_answer, HostAnswer};
    use super::super::doctor_report;
    use super::super::file_editor::FileEditorState;
    use super::super::snapshot::{
        ChannelDetail, ConfigSources, IdentityFile, IdentitySnapshot, MemoryEmbedding,
        MemorySnapshot, NightlySnapshot, PersonaSnapshot,
    };
    use super::*;
    use crate::persona_complete::{PersonaCompleteness, WizardStep};

    // --- fixtures ---------------------------------------------------------

    fn persona(name: &str, chain: &[&str]) -> PersonaSnapshot {
        PersonaSnapshot {
            name: name.to_string(),
            dir: format!("/tmp/personas/{name}"),
            is_default: false,
            autostart: false,
            autostart_mode: "login".to_string(),
            autostart_via_default: false,
            chain: chain.iter().map(|c| c.to_string()).collect(),
            native_keys: Vec::new(),
            resolved_harness: None,
            brain_configured: false,
            channels: vec!["cli only".to_string()],
            voice_provider: None,
            voice_key_env: None,
            voice_name: None,
            voice_hears: false,
            identity: IdentitySnapshot {
                files: vec![IdentityFile {
                    name: "SOUL.md".to_string(),
                    path: format!("/tmp/personas/{name}/SOUL.md"),
                    present: true,
                }],
                description: None,
            },
            channel_details: Vec::<ChannelDetail>::new(),
            nightly: None::<NightlySnapshot>,
            secret_names: None,
            mcp_servers: None,
            memory: MemorySnapshot {
                db_path: format!("/tmp/personas/{name}/memory.sqlite"),
                db_bytes: None,
                journal_rows: None,
                oldest_journal_day: None,
                drawer_counts: None,
                kb_notes: None,
                kb_links: None,
                embedding: None::<MemoryEmbedding>,
                indexed_in_space: None,
                indexed_total: None,
            },
            completeness: PersonaCompleteness {
                persona: name.to_string(),
                complete: true,
                requirements: Vec::new(),
                resume_at: WizardStep::Done,
            },
            config_sources: None::<ConfigSources>,
        }
    }

    fn snapshot() -> HostSnapshot {
        HostSnapshot {
            version: "1.1.562".to_string(),
            service_active: Some(true),
            update_channel: "preview".to_string(),
            default_persona: "alice".to_string(),
            personas_dir: "/tmp/personas".to_string(),
            personas: vec![
                persona("alice", &["claude", "native"]),
                persona("bob", &["native"]),
            ],
        }
    }

    fn shell_on(persona: &str) -> Shell {
        Shell::new(RouterOptions {
            start_persona: Some(persona.to_string()),
            default_persona: persona.to_string(),
            ..Default::default()
        })
    }

    /// The minimal `phantombot doctor --json` document, read into the report
    /// the screen paints.
    fn report() -> Box<super::super::doctor::DoctorReport> {
        let json = r#"{
          "persona": "alice",
          "telegram": {"healthy": true, "listeners": 0, "personas": []},
          "phantomchat": {"healthy": true, "listeners": 0, "personas": []},
          "vault": {"healthy": true, "personas": []},
          "nightly": {"age_hours": null, "health": "ok", "detail": "clean", "backlog": 0},
          "memory_db": {"path": "/m", "healthy": true, "detail": "ok", "bytes": 0,
                        "restore_points": [], "unretired_drawers": []},
          "capture": {"window_hours": 24, "user_turns": 0, "captures": 0, "dry_day": false},
          "embeddings": {"provider": "none", "semantic_search": false},
          "update": {"channel": "stable", "version": "1.1.562"},
          "default_persona": {"resolved": "alice", "provenance": "builtin",
                              "exists": true, "served": false, "defect": "not served",
                              "mcp_servers": 0, "mcp_elsewhere": [], "healthy": false,
                              "detail": "not served"}
        }"#;
        Box::new(doctor_report::from_cli_json(json).expect("the minimal report parses"))
    }

    #[derive(Default)]
    struct FakeHost {
        calls: Vec<String>,
    }

    impl EffectsHost for FakeHost {
        fn open_session(&mut self, token: u64, persona: &str) {
            self.calls.push(format!("open:{token}:{persona}"));
        }
        fn close_session(&mut self, token: u64) {
            self.calls.push(format!("close:{token}"));
        }
        fn gather_status(&mut self, token: u64, persona: &str, _chain: Option<&[String]>) {
            self.calls.push(format!("status:{token}:{persona}"));
        }
        fn probe_service(&mut self) {
            self.calls.push("probe".to_string());
        }
        fn run_doctor(&mut self, token: u64, persona: &str) {
            self.calls.push(format!("doctor:{token}:{persona}"));
        }
    }

    /// Drive one doctor run to its finished state: the report, then the live
    /// probes (the `finally` clears `running`).
    fn finish_doctor(shell: &mut Shell, host: &mut FakeHost) {
        let token = shell
            .effects
            .doctor_token()
            .expect("a doctor run in flight");
        let _ = apply_answer(
            &mut shell.effects,
            host,
            HostAnswer::DoctorReport {
                token,
                result: Ok(report()),
            },
        );
        let _ = apply_answer(
            &mut shell.effects,
            host,
            HostAnswer::StatusRows {
                token,
                result: Ok(vec![("chain".to_string(), "claude".to_string())]),
            },
        );
        assert!(!shell.effects.doctor_running());
    }

    // --- doctor ----------------------------------------------------------

    #[test]
    fn the_dashboard_row_runs_the_checks_for_the_named_persona() {
        let mut shell = shell_on("alice");
        shell.router.open_doctor_for("bob");
        let mut host = FakeHost::default();

        assert!(doctor(
            &mut shell,
            &mut host,
            &snapshot(),
            &HostCommand::RunDoctor("bob".to_string()),
        ));

        assert_eq!(host.calls, vec!["doctor:1:bob"]);
        assert!(shell.effects.doctor_running());
        // The snapshot's `chain` hint rides along for the live /status probes.
        assert_eq!(
            shell.effects.doctor_probe_input(1),
            Some(("bob".to_string(), Some(vec!["native".to_string()])))
        );
    }

    #[test]
    fn a_dashboard_run_clears_the_stale_report_and_rows_first() {
        let mut shell = shell_on("alice");
        shell.router.open_doctor_for("alice");
        let mut host = FakeHost::default();
        let snap = snapshot();
        assert!(doctor(
            &mut shell,
            &mut host,
            &snap,
            &HostCommand::RunDoctor("alice".to_string()),
        ));
        finish_doctor(&mut shell, &mut host);
        assert!(shell.effects.doctor_report().is_some());
        assert!(shell.effects.doctor_status().is_some());
        host.calls.clear();

        shell.router.open_doctor_for("bob");
        assert!(doctor(
            &mut shell,
            &mut host,
            &snap,
            &HostCommand::RunDoctor("bob".to_string()),
        ));

        assert!(shell.effects.doctor_report().is_none(), "no stale report");
        assert!(shell.effects.doctor_status().is_none(), "no stale rows");
        assert!(shell.effects.doctor_running());
        assert_eq!(host.calls, vec!["doctor:2:bob"]);
    }

    #[test]
    fn the_doctors_own_rerun_keeps_the_report_while_the_checks_run() {
        let mut shell = shell_on("alice");
        shell.router.open_doctor_for("alice");
        let mut host = FakeHost::default();
        let snap = snapshot();
        assert!(doctor(
            &mut shell,
            &mut host,
            &snap,
            &HostCommand::RunDoctor("alice".to_string()),
        ));
        finish_doctor(&mut shell, &mut host);
        host.calls.clear();

        assert!(doctor(
            &mut shell,
            &mut host,
            &snap,
            &HostCommand::DoctorRerun,
        ));

        assert!(shell.effects.doctor_report().is_some(), "report kept");
        assert!(shell.effects.doctor_status().is_some(), "rows kept");
        assert!(shell.effects.doctor_running());
        // The rerun takes no name: the screen's own persona (alice).
        assert_eq!(host.calls, vec!["doctor:2:alice"]);
        assert_eq!(
            shell.effects.doctor_probe_input(2),
            Some((
                "alice".to_string(),
                Some(vec!["claude".to_string(), "native".to_string()])
            ))
        );
    }

    #[test]
    fn a_persona_absent_from_the_snapshot_runs_without_a_chain_hint() {
        let mut shell = shell_on("alice");
        shell.router.open_doctor_for("ghost");
        let mut host = FakeHost::default();

        assert!(doctor(
            &mut shell,
            &mut host,
            &snapshot(),
            &HostCommand::RunDoctor("ghost".to_string()),
        ));

        assert_eq!(host.calls, vec!["doctor:1:ghost"]);
        assert_eq!(
            shell.effects.doctor_probe_input(1),
            Some(("ghost".to_string(), None))
        );
    }

    #[test]
    fn another_command_is_not_the_doctor_family() {
        let mut shell = shell_on("alice");
        let mut host = FakeHost::default();

        assert!(!doctor(
            &mut shell,
            &mut host,
            &snapshot(),
            &HostCommand::Quit,
        ));
        assert!(host.calls.is_empty());
        assert!(!shell.effects.doctor_running());
    }

    // --- file editor -----------------------------------------------------

    /// A unique scratch path for one test's save.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pb-app-commands-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir.join(name)
    }

    #[test]
    fn ctrl_s_writes_the_buffer_and_keeps_the_editor_open() {
        let path = scratch("ctrl-s.txt");
        std::fs::write(&path, "hello").expect("seed the file");
        let mut shell = shell_on("alice");
        shell
            .router
            .open_editor(path.to_string_lossy().into_owned());
        shell.states.editor = Some(FileEditorState::loaded("hello"));

        assert!(file_editor_save(
            &mut shell,
            &HostCommand::FileEditorSave {
                text: "hello world".to_string(),
                exit: false,
            },
        ));

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello world");
        // Still on the editor, with no notice: the buffer now matches the
        // file (`save_succeeded` clears the dirty state, nothing leaves).
        assert!(shell.states.editor.is_some());
        assert!(shell.router.editor_path().is_some());
        assert_eq!(shell.router.notice(), None);
        assert!(shell.states.editor.as_ref().unwrap().save_error.is_none());
    }

    #[test]
    fn save_and_exit_closes_the_editor_with_the_saved_notice() {
        let path = scratch("save-exit.txt");
        std::fs::write(&path, "hello").unwrap();
        let mut shell = shell_on("alice");
        shell
            .router
            .open_editor(path.to_string_lossy().into_owned());
        shell.states.editor = Some(FileEditorState::loaded("hello"));

        assert!(file_editor_save(
            &mut shell,
            &HostCommand::FileEditorSave {
                text: "changed".to_string(),
                exit: true,
            },
        ));

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed");
        // The router left the editor and went back to the screen it came
        // from, which starts over (`ScreenStates::enter_view`).
        assert_eq!(shell.router.editor_path(), None);
        assert_eq!(shell.router.screen(), super::super::app::Screen::Chat);
        assert_eq!(
            shell.router.notice(),
            Some("save-exit.txt saved \u{2014} restart to load it")
        );
    }

    #[test]
    fn a_failed_write_keeps_the_editor_open_with_the_error() {
        // A path under a plain FILE: the write must fail.
        let blocker = scratch("not-a-folder");
        std::fs::write(&blocker, "x").unwrap();
        let path = blocker.join("nope.txt");
        let mut shell = shell_on("alice");
        shell
            .router
            .open_editor(path.to_string_lossy().into_owned());
        shell.states.editor = Some(FileEditorState::loaded("hello"));

        assert!(file_editor_save(
            &mut shell,
            &HostCommand::FileEditorSave {
                text: "changed".to_string(),
                exit: true,
            },
        ));

        assert!(shell.states.editor.is_some(), "the buffer stays on screen");
        assert!(shell.router.editor_path().is_some());
        assert_eq!(shell.router.notice(), None, "no saved notice");
        assert!(
            shell.states.editor.as_ref().unwrap().save_error.is_some(),
            "the screen shows the failure"
        );
        assert!(!path.exists());
    }

    #[test]
    fn a_save_creates_a_missing_folder_like_bun_write() {
        let dir = scratch("missing-folder");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sub").join("SOUL.md");
        let mut shell = shell_on("alice");
        shell
            .router
            .open_editor(path.to_string_lossy().into_owned());
        shell.states.editor = Some(FileEditorState::loaded(""));

        assert!(file_editor_save(
            &mut shell,
            &HostCommand::FileEditorSave {
                text: "changed".to_string(),
                exit: false,
            },
        ));

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed");
        assert!(shell.states.editor.as_ref().unwrap().save_error.is_none());
    }

    #[test]
    fn save_and_exit_mounts_the_screen_it_returns_to_fresh() {
        let path = scratch("fresh-screen.txt");
        let mut shell = shell_on("alice");
        shell.router.go(super::super::app::Screen::Persona);
        shell
            .router
            .open_editor(path.to_string_lossy().into_owned());
        shell.states.editor = Some(FileEditorState::loaded(""));
        shell.states.configure.cursor = 3;

        assert!(file_editor_save(
            &mut shell,
            &HostCommand::FileEditorSave {
                text: "changed".to_string(),
                exit: true,
            },
        ));

        assert_eq!(shell.router.screen(), super::super::app::Screen::Persona);
        assert_eq!(shell.states.configure.cursor, 0);
    }

    #[test]
    fn a_save_with_no_open_editor_writes_nothing() {
        let path = scratch("no-editor.txt");
        let _ = std::fs::remove_file(&path);
        let mut shell = shell_on("alice");
        shell
            .router
            .open_editor(path.to_string_lossy().into_owned());
        assert!(shell.states.editor.is_none());

        assert!(!file_editor_save(
            &mut shell,
            &HostCommand::FileEditorSave {
                text: "changed".to_string(),
                exit: false,
            },
        ));
        assert!(!path.exists(), "nothing written without an editor state");
    }

    #[test]
    fn another_command_is_not_the_editor_family() {
        let mut shell = shell_on("alice");
        assert!(!file_editor_save(&mut shell, &HostCommand::Quit));
    }

    // --- chat ------------------------------------------------------------

    /// A session over the shared fixture (the fixture stays alive for it) and
    /// a scripted harness that answers every turn with `reply`.
    fn session_with_reply(
        reply: &'static str,
    ) -> (crate::tui::chat_session::testing::Fx, ChatSession) {
        let fx = crate::tui::chat_session::testing::fx();
        let session = crate::tui::chat_session::testing::open_with(
            &fx,
            vec![crate::tui::chat_session::testing::mock(move |_| {
                vec![crate::tui::chat_session::testing::done(reply)]
            })],
        );
        (fx, session)
    }

    fn chat_send_command(text: &str) -> HostCommand {
        HostCommand::ChatSend {
            text: text.to_string(),
            attached: text.to_string(),
        }
    }

    #[test]
    fn ctrl_c_aborts_an_active_turn_with_stop() {
        let (_fx, mut session) = session_with_reply("ok");
        let start = session.runner_mut().submit("hello", 1_000).unwrap();
        assert!(!start.signal.is_aborted());

        assert!(chat_abort(&mut session, &HostCommand::ChatAbort));

        assert!(start.signal.is_aborted());
        assert_eq!(start.signal.abort_reason().as_deref(), Some("stop"));
        // Anything else is not the abort family.
        assert!(!chat_abort(&mut session, &HostCommand::Quit));
    }

    #[test]
    fn a_prompt_is_a_turn_through_submit_and_lands_in_the_transcript() {
        let (_fx, mut session) = session_with_reply("hi there");
        let mut shell = shell_on("phantom");

        let sent = chat_send(&mut shell, &mut session, &chat_send_command("hello"), 1_000);

        // The prompt and the busy clock are up before the turn runs: the host
        // paints, then drives it.
        let snap = session.transcript().snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[1].text, "");
        assert!(session.turn().get_snapshot().busy);
        let ChatSent::Turn(start) = sent else {
            panic!("a prompt starts a turn: {sent:?}");
        };
        session.drive_turn(start, 1_000);

        let snap = session.transcript().snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].role, ChatRole::User);
        assert_eq!(snap[0].text, "hello");
        assert_eq!(snap[1].role, ChatRole::Assistant);
        assert_eq!(snap[1].text, "hi there");
        assert!(!session.turn().get_snapshot().busy);
        // A turn never leaves a quit request behind.
        assert!(!shell.router.take_quit_request());
    }

    #[test]
    fn a_prompt_sends_the_attached_image_lines_not_the_bare_text() {
        let (_fx, mut session) = session_with_reply("seen");
        let mut shell = shell_on("phantom");
        let attached = "look [Image #1]\n\n[attached: /inbox/a.png]";

        let sent = chat_send(
            &mut shell,
            &mut session,
            &HostCommand::ChatSend {
                text: "look [Image #1]".to_string(),
                attached: attached.to_string(),
            },
            1_000,
        );
        assert!(matches!(sent, ChatSent::Turn(start) if start.text == attached));

        let snap = session.transcript().snapshot();
        assert_eq!(snap[0].text, attached);
    }

    #[test]
    fn a_command_is_answered_in_place_and_snaps_the_viewport_to_the_end() {
        let (_fx, mut session) = session_with_reply("ok");
        let mut shell = shell_on("phantom");
        shell.states.chat.scroll = 12;

        let sent = chat_send(&mut shell, &mut session, &chat_send_command("/wat"), 1_000);
        assert!(matches!(sent, ChatSent::Done));

        let snap = session.transcript().snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].role, ChatRole::User);
        assert_eq!(snap[0].text, "/wat");
        assert_eq!(snap[1].role, ChatRole::Assistant);
        assert!(snap[1].text.starts_with("unknown command /wat"));
        assert!(snap[1].error.is_none());
        assert_eq!(shell.states.chat.scroll, 0);
        assert!(!shell.router.take_quit_request());
    }

    #[test]
    fn a_quit_command_asks_the_driver_to_end_the_app() {
        let (_fx, mut session) = session_with_reply("ok");
        let mut shell = shell_on("phantom");

        let sent = chat_send(&mut shell, &mut session, &chat_send_command("/quit"), 1_000);
        assert!(matches!(sent, ChatSent::Done));

        assert!(shell.router.take_quit_request());
        // Taken once: the driver must not quit twice over a stale flag.
        assert!(!shell.router.take_quit_request());
        // The user line is on screen; nothing was answered after it.
        let snap = session.transcript().snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].text, "/quit");
        assert_eq!(snap[1].text, "\u{2026}");
    }

    #[test]
    fn another_command_is_not_the_chat_family() {
        let (_fx, mut session) = session_with_reply("ok");
        let mut shell = shell_on("phantom");
        assert!(matches!(
            chat_send(&mut shell, &mut session, &HostCommand::Quit, 1_000),
            ChatSent::NotMine
        ));
        assert!(session.transcript().is_empty());
    }

    #[test]
    fn a_prompt_sent_while_a_turn_runs_interrupts_it_and_waits() {
        let (_fx, mut session) = session_with_reply("ok");
        let mut shell = shell_on("phantom");
        let first = chat_send(&mut shell, &mut session, &chat_send_command("one"), 1_000);
        let ChatSent::Turn(start) = first else {
            panic!("a prompt starts a turn: {first:?}");
        };

        let second = chat_send(&mut shell, &mut session, &chat_send_command("two"), 2_000);

        assert!(matches!(second, ChatSent::Done));
        assert_eq!(start.signal.abort_reason().as_deref(), Some("interrupt"));
    }
}
