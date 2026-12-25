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
//!   ([`file_editor_save`]).
//!
//! Deliberately free of the terminal and the clock: what a command does is a
//! call on the effects host, the snapshot or the file, so every rule is
//! pinned without a TTY.

use super::app_dispatch::{editor_result_notice, HostCommand};
use super::app_host::{self, EffectsHost};
use super::app_shell::Shell;
use super::file_editor::FileEditorAction;
use super::snapshot::HostSnapshot;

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
    let action = match std::fs::write(&path, text) {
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
    }
    true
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
        // from; the screen state itself is dropped when the next dispatch
        // enters its view (`ScreenStates::enter_view`).
        assert_eq!(shell.router.editor_path(), None);
        assert_eq!(shell.router.screen(), super::super::app::Screen::Chat);
        assert_eq!(
            shell.router.notice(),
            Some("save-exit.txt saved \u{2014} restart to load it")
        );
    }

    #[test]
    fn a_failed_write_keeps_the_editor_open_with_the_error() {
        // A path under a directory that does not exist: the write must fail.
        let path = std::env::temp_dir()
            .join(format!("pb-app-commands-missing-{}", std::process::id()))
            .join("nope.txt");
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
}
