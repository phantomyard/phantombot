//! The line-mode conversation (`src/tui/index.tsx` — `runRepl` and
//! `replLoop`), R8b.
//!
//! `phantombot --no-tui` runs the same session with the renderer removed: no
//! cursor addressing, no frame. Pipeable, and the honest degradation path for
//! a terminal that cannot do full-screen.
//!
//! The loop is one line in, one reply out:
//!
//! - Blank input is skipped (JS `trim`, so a line of Unicode spaces counts).
//! - A slash command goes through the shared dispatcher — the same one the
//!   full-screen chat and every channel use, so `/stop` typed into line mode is
//!   not prompt text. `/quit` ends the mode the way the end of input does.
//! - Otherwise the line is a turn: `text` slices are written as they arrive,
//!   a tool call gets its own `› title` line, an error is printed as
//!   `error: …` — and a turn that produced nothing must not look like a blank
//!   line of output, so it gets `(no reply)`.
//!
//! The session owns its memory and transcript ([`ChatSession`]); the caller
//! hands in the lines and the writer, so every rule above is testable without
//! a terminal. Nothing here sleeps or spawns.

use std::fmt;
use std::io::Write;

use serde_json::Value;

use super::chat_session::{open_chat, ChatSession, OpenChatInput};
use super::turn_runner::ChatEvent;

/// The line printed once the session is open (`runRepl`'s banner).
pub fn banner(persona: &str) -> String {
    format!("phantombot — talking to {persona}. Ctrl-D or /quit to exit.\n")
}

/// Why the line loop stopped early: a failed write, or a slash command that
/// failed (`replLoop` lets a `chat.command` rejection escape to `runRepl`).
#[derive(Debug)]
pub enum ReplError {
    Io(std::io::Error),
    Command(String),
}

impl fmt::Display for ReplError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReplError::Io(e) => write!(f, "{e}"),
            ReplError::Command(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ReplError {}

impl From<std::io::Error> for ReplError {
    fn from(e: std::io::Error) -> Self {
        ReplError::Io(e)
    }
}

/// `replLoop`: one line in, one reply out, until the input ends.
///
/// Returns the exit code: `0` on the end of input or `/quit`. `Err` is a failed
/// write or a failed slash command — the caller logs it and exits `1`.
/// `now` is the clock handed to [`ChatSession::send`] (milliseconds), injected
/// so tests are deterministic.
pub fn repl_loop<I, W>(
    chat: &mut ChatSession,
    input: I,
    out: &mut W,
    mut now: impl FnMut() -> u64,
) -> Result<i32, ReplError>
where
    I: IntoIterator<Item = String>,
    W: Write + ?Sized,
{
    for line in input {
        let text = crate::js::trim(&line);
        if text.is_empty() {
            continue;
        }
        let command = chat.command(text).map_err(ReplError::Command)?;
        if let Some(command) = command {
            if command.quit {
                return Ok(0);
            }
            writeln!(out, "{}", command.reply)?;
            if let Some(after) = command.after_send {
                chat.run_after_send(after);
            }
            continue;
        }
        let mut said = false;
        for event in chat.send(text, None, now()) {
            match event {
                ChatEvent::Text(chunk) => {
                    if !chunk.is_empty() {
                        said = true;
                    }
                    out.write_all(chunk.as_bytes())?;
                }
                ChatEvent::Tool { title, .. } => {
                    write!(out, "\n› {title}\n")?;
                }
                ChatEvent::Error(message) => {
                    said = true;
                    write!(out, "\nerror: {message}\n")?;
                }
                // Live-only events (thinking / reasoning / tool-done / done):
                // the line renderer has no frame to animate, and the final
                // text already arrived as `text` slices.
                _ => {}
            }
        }
        // Same placeholder as the full-screen chat and as every channel: a
        // turn that produced nothing must not look like a blank line of output.
        if !said {
            out.write_all("(no reply)\n".as_bytes())?;
        }
        out.write_all(b"\n")?;
    }
    Ok(0)
}

/// `runRepl` around an already-open session: banner, loop, close.
///
/// A loop failure is logged and returns `1` — the session is still closed on
/// the way out (`finally { await chat.close() }`). The banner is best-effort:
/// a writer that cannot take the banner has nothing to take the reply either.
pub fn run_repl_session<I, W>(
    chat: &mut ChatSession,
    input: I,
    out: &mut W,
    now: impl FnMut() -> u64,
) -> i32
where
    I: IntoIterator<Item = String>,
    W: Write + ?Sized,
{
    let _ = out.write_all(banner(&chat.persona).as_bytes());
    let code = match repl_loop(chat, input, out, now) {
        Ok(code) => code,
        Err(err) => {
            crate::log::warn(
                "tui: repl failed",
                &[("error", Value::String(err.to_string()))],
            );
            1
        }
    };
    chat.close();
    code
}

/// `runRepl`: open the default persona's session and run the line mode over
/// `input`.
///
/// Opening failures (no readable config, an unopenable memory store) come back
/// as `Err` — exactly the rejections `runRepl` does not catch. The write target
/// is the launch cwd ([`crate::launch_cwd::launch_working_dir`], issue #575),
/// the same directory the full-screen TUI runs turns in.
pub fn run_repl<I, W>(input: I, out: &mut W) -> Result<i32, String>
where
    I: IntoIterator<Item = String>,
    W: Write + ?Sized,
{
    // `cliMain.ts`'s launch order for `--no-tui`: the first config load only
    // settles the launch persona (`--no-tui` carries no launch flags, so it is
    // `PHANTOMBOT_PERSONA` over the default); the startup bootstrap — the
    // legacy plaintext import, that phantom's vault into the environment and
    // the startup sweeps of its `tmp/` and `scratch/` dirs — runs next; and
    // the session opens on the config read back AFTER it, so settings the
    // vault injected are in force.
    let (config, _) = super::start::config_after_launch_bootstrap(
        &super::gate::LaunchFlags::default(),
        std::env::var("PHANTOMBOT_PERSONA").ok().as_deref(),
        crate::vault::bootstrap::launch,
    )?;
    let persona = config.default_persona.clone();
    let chat = open_chat(OpenChatInput {
        config,
        persona,
        history_limit: None,
        stderr: None,
        working_dir: Some(crate::launch_cwd::launch_working_dir()),
        memory: None,
        harnesses: None,
        service_control: None,
    })
    .map_err(|e| e.to_string())?;
    let mut chat = chat;
    Ok(run_repl_session(&mut chat, input, out, || {
        crate::js::now_ms() as u64
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::memory::api::MemError;
    use crate::memory::store::{open as open_memory, SqliteMemoryStore};
    use crate::turn::harness::{ChunkStream, Harness, HarnessChunk, HarnessError, HarnessRequest};
    use crate::turn::tool_note::{ToolCallDetail, ToolLocation};
    use std::path::PathBuf;
    use std::sync::Arc;
    use tempfile::TempDir;

    type Script = Box<dyn Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync>;

    struct MockHarness {
        id: String,
        script: Script,
    }

    impl Harness for MockHarness {
        fn id(&self) -> &str {
            &self.id
        }
        fn available(&self) -> bool {
            true
        }
        fn invoke(&self, req: HarnessRequest) -> ChunkStream {
            Box::new((self.script)(req).into_iter())
        }
    }

    fn mock(
        script: impl Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync + 'static,
    ) -> Arc<dyn Harness> {
        Arc::new(MockHarness {
            id: "mock".to_string(),
            script: Box::new(script),
        })
    }

    fn harness_error(message: &str) -> HarnessError {
        HarnessError {
            error: message.to_string(),
            recoverable: false,
            http_status: None,
            retry_after_ms: None,
            terminal: false,
            kill_cause: None,
            tool_in_flight_at_kill: false,
            tool_calls_so_far: vec![],
            stderr_tail: vec![],
            exit_code: None,
            signal_code: None,
        }
    }

    fn done(text: &str) -> HarnessChunk {
        HarnessChunk::Done {
            final_text: text.to_string(),
            final_segment: None,
            meta: serde_json::Map::new(),
        }
    }

    fn read_detail() -> ToolCallDetail {
        ToolCallDetail {
            title: "read".to_string(),
            name: Some("Read".to_string()),
            kind: "read".to_string(),
            locations: vec![ToolLocation {
                path: "src/main.rs".to_string(),
                line: None,
            }],
            ..Default::default()
        }
    }

    fn test_config(personas_dir: PathBuf, memory_db: PathBuf) -> Config {
        Config {
            default_persona: "phantom".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 300_000,
            harness_hard_timeout_ms: 3_600_000,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 30_000,
            personas_dir,
            memory_db_path: memory_db,
            config_path: PathBuf::from("/config.toml"),
            harnesses: crate::config::Harnesses {
                chain: vec!["claude".into()],
                personas: None,
                own_bins: None,
                instances: None,
                claude: crate::config::ClaudeHarness {
                    bin: "claude".into(),
                    model: "opus".into(),
                    fallback_model: "sonnet".into(),
                },
                pi: crate::config::PiHarness {
                    bin: "pi".into(),
                    ..Default::default()
                },
                codex: None,
            },
            channels: serde_json::Value::Null,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: serde_json::Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: serde_json::Value::Null,
            jev: None,
            p2p: None,
        }
    }

    struct Fx {
        dir: TempDir,
        config: Config,
        memory: Arc<SqliteMemoryStore>,
    }

    fn fx() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let personas_dir = dir.path().join("personas");
        std::fs::create_dir_all(personas_dir.join("phantom")).unwrap();
        std::fs::write(personas_dir.join("phantom").join("SOUL.md"), "soul").unwrap();
        let memory_db = dir.path().join("memory.sqlite");
        #[allow(clippy::arc_with_non_send_sync)]
        let memory = Arc::new(open_memory(&memory_db).unwrap());
        let config = test_config(personas_dir, memory_db);
        Fx {
            dir,
            config,
            memory,
        }
    }

    fn open_with(fx: &Fx, harnesses: Vec<Arc<dyn Harness>>) -> Result<ChatSession, MemError> {
        open_chat(OpenChatInput {
            config: fx.config.clone(),
            persona: "phantom".to_string(),
            history_limit: None,
            stderr: Some(Box::new(Vec::new())),
            working_dir: Some(fx.dir.path().to_path_buf()),
            memory: Some(Arc::clone(&fx.memory)),
            harnesses: Some(harnesses),
            service_control: None,
        })
    }

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    // ------------------------------------------------------------------- loop

    #[test]
    fn blank_lines_are_skipped_including_unicode_spaces() {
        let fx = fx();
        let mut chat = open_with(&fx, vec![mock(|_| vec![done("ok")])]).unwrap();
        let mut out: Vec<u8> = Vec::new();
        let code = repl_loop(
            &mut chat,
            lines(&["", "   ", "\u{FEFF}", "\u{00A0}\t"]),
            &mut out,
            || 1000,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(out.is_empty());
        // Nothing reached memory: no turn ran.
        assert!(fx
            .memory
            .recent_turns_for_conversation_display("phantom", "cli:tui:phantom", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn text_slices_stream_verbatim_and_the_turn_ends_with_a_newline() {
        let fx = fx();
        let mut chat = open_with(
            &fx,
            vec![mock(|_| {
                vec![
                    HarnessChunk::Text("Hel".into()),
                    HarnessChunk::Text("lo".into()),
                    done("Hello"),
                ]
            })],
        )
        .unwrap();
        let mut out: Vec<u8> = Vec::new();
        let code = repl_loop(&mut chat, lines(&["hi"]), &mut out, || 1000).unwrap();
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8(out).unwrap(), "Hello\n");
    }

    #[test]
    fn tool_activity_gets_its_own_line_and_text_keeps_flowing() {
        let fx = fx();
        let detail = read_detail();
        let mut chat = open_with(
            &fx,
            vec![mock(move |_| {
                vec![
                    HarnessChunk::Text("first ".into()),
                    HarnessChunk::Progress {
                        note: "Reading main.rs".into(),
                        tool: Some(detail.clone()),
                    },
                    HarnessChunk::Text("second".into()),
                    done("first second"),
                ]
            })],
        )
        .unwrap();
        let mut out: Vec<u8> = Vec::new();
        repl_loop(&mut chat, lines(&["hi"]), &mut out, || 1000).unwrap();
        // The tool row closes on the next text slice (ToolDone is a live event
        // only — the line renderer prints nothing for it).
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "first \n› Reading main.rs\nsecond\n"
        );
    }

    #[test]
    fn a_silent_turn_prints_the_no_reply_placeholder() {
        let fx = fx();
        let mut chat = open_with(&fx, vec![mock(|_| vec![done("ok")])]).unwrap();
        let mut out: Vec<u8> = Vec::new();
        repl_loop(&mut chat, lines(&["hi"]), &mut out, || 1000).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "(no reply)\n\n");
    }

    #[test]
    fn an_empty_text_slice_does_not_count_as_a_reply() {
        let fx = fx();
        let mut chat = open_with(
            &fx,
            vec![mock(|_| vec![HarnessChunk::Text("".into()), done("")])],
        )
        .unwrap();
        let mut out: Vec<u8> = Vec::new();
        repl_loop(&mut chat, lines(&["hi"]), &mut out, || 1000).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "(no reply)\n\n");
    }

    #[test]
    fn an_error_event_prints_the_error_line_and_counts_as_said() {
        let fx = fx();
        let mut chat = open_with(
            &fx,
            vec![mock(|_| vec![HarnessChunk::Error(harness_error("boom"))])],
        )
        .unwrap();
        let mut out: Vec<u8> = Vec::new();
        repl_loop(&mut chat, lines(&["hi"]), &mut out, || 1000).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "\nerror: boom\n\n");
    }

    #[test]
    fn thinking_and_reasoning_stay_off_the_line_output() {
        let fx = fx();
        let mut chat = open_with(
            &fx,
            vec![mock(|_| {
                vec![
                    HarnessChunk::Heartbeat,
                    HarnessChunk::Replay("checking the file".into()),
                    HarnessChunk::Text("done".into()),
                    done("done"),
                ]
            })],
        )
        .unwrap();
        let mut out: Vec<u8> = Vec::new();
        repl_loop(&mut chat, lines(&["hi"]), &mut out, || 1000).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "done\n");
    }

    #[test]
    fn a_no_harness_session_reports_the_settings_hint() {
        let fx = fx();
        let mut chat = open_with(&fx, Vec::new()).unwrap();
        let mut out: Vec<u8> = Vec::new();
        repl_loop(&mut chat, lines(&["hi"]), &mut out, || 1000).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("No harness available"), "{text}");
        assert!(text.starts_with("\nerror: "), "{text}");
    }

    #[test]
    fn each_turn_ends_with_a_newline_and_lines_run_in_order() {
        let fx = fx();
        let mut chat = open_with(
            &fx,
            vec![mock(|req| {
                vec![
                    HarnessChunk::Text(format!("reply:{}", req.user_message)),
                    done("ok"),
                ]
            })],
        )
        .unwrap();
        let mut out: Vec<u8> = Vec::new();
        repl_loop(&mut chat, lines(&["one", "  ", "two"]), &mut out, || 1000).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "reply:one\nreply:two\n");
    }

    // --------------------------------------------------------------- commands

    #[test]
    fn slash_commands_print_their_reply_and_never_reach_the_harness() {
        let fx = fx();
        let mut chat = open_with(
            &fx,
            vec![mock(|_| {
                panic!("a command must not run a turn");
            })],
        )
        .unwrap();
        let mut out: Vec<u8> = Vec::new();
        repl_loop(&mut chat, lines(&["/help"]), &mut out, || 1000).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.ends_with('\n'));
        assert!(!text.trim().is_empty());
    }

    #[test]
    fn quit_ends_line_mode_and_prints_nothing() {
        let fx = fx();
        let mut chat = open_with(
            &fx,
            vec![mock(|_| {
                panic!("a quit must not run a turn");
            })],
        )
        .unwrap();
        let mut out: Vec<u8> = Vec::new();
        let code = repl_loop(&mut chat, lines(&["/quit", "never runs"]), &mut out, || {
            1000
        })
        .unwrap();
        assert_eq!(code, 0);
        assert!(out.is_empty());
    }

    // ------------------------------------------------------------- run_repl_*

    #[test]
    fn run_repl_session_prints_the_banner_then_the_conversation() {
        let fx = fx();
        let mut chat = open_with(
            &fx,
            vec![mock(|_| vec![HarnessChunk::Text("ok".into()), done("ok")])],
        )
        .unwrap();
        let mut out: Vec<u8> = Vec::new();
        let code = run_repl_session(&mut chat, lines(&["hi"]), &mut out, || 1000);
        assert_eq!(code, 0);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "phantombot — talking to phantom. Ctrl-D or /quit to exit.\nok\n"
        );
    }

    #[test]
    fn run_repl_session_returns_1_when_the_loop_cannot_write() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "broken",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let fx = fx();
        let mut chat = open_with(
            &fx,
            vec![mock(|_| vec![HarnessChunk::Text("ok".into()), done("ok")])],
        )
        .unwrap();
        let code = run_repl_session(&mut chat, lines(&["hi"]), &mut Broken, || 1000);
        assert_eq!(code, 1);
    }

    #[test]
    fn a_failed_slash_command_is_an_error_the_session_reports() {
        // Sanity probe for the error path: an unknown slash command is answered
        // (never an Err), so the loop continues rather than dying.
        let fx = fx();
        let mut chat = open_with(&fx, vec![mock(|_| vec![done("ok")])]).unwrap();
        let mut out: Vec<u8> = Vec::new();
        let code = repl_loop(&mut chat, lines(&["/nope-not-a-command"]), &mut out, || {
            1000
        })
        .unwrap();
        assert_eq!(code, 0);
        assert!(!out.is_empty());
    }
}
