//! `phantombot init` (`src/cli/init.ts`, R7): the fresh-install wizard. It
//! runs the other wizards in order, then offers to install the service.
//!
//! Recorded divergence: every question is a plain line through one
//! [`Prompter`] ([`crate::cli_prompt`]), where TypeScript opens a screen or
//! asks with clack.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::cli_prompt::{ChoosePrompt, ConfirmPrompt, PromptOption, Prompter};
use crate::config::Config;
use crate::harness_cli::{Availability, SUPPORTED_HARNESSES};
use crate::persona_default::list_persona_dirs;

const NONE: &str = "__none__";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

const SETUP_FLOW: &str =
    "This wizard will guide you through a few quick steps to get your agent running:
  1. Pick your AI harness (claude, pi, or codex)
  2. Create a persona (identity & memory)
  3. Connect PhantomChat (your private Nostr DM channel)
  4. Connect Telegram (optional — skippable)
  5. Enable semantic memory search (optional)
  6. Enable voice — TTS/STT (optional)
  7. Install as a background service";

const NO_HARNESS: &str = "No AI harness responded to '--version'.
You might need to install one (claude, pi, or codex) first, but we can still set up the configuration now.";

const CHANNELS: &str = "Next you'll connect your agent's chat channels. For each one, pick which
persona it should use — or choose None to skip it. PhantomChat is your
private end-to-end-encrypted DM channel (over Nostr); Telegram is optional.";

const NO_CHANNELS: &str = "No channels set up — your agent has nowhere to receive messages yet.
Add one anytime with `phantombot phantomchat` or `phantombot telegram`.";

const SEMANTIC_SEARCH: &str =
    "Phantombot's memory search works out of the box on OKF field-weighted
BM25 with link-graph expansion — the Open Knowledge Format superpowers
(frontmatter field weighting, tag/alias vocabulary, concept-graph walk).
Adding an embedding provider layers SEMANTIC search on top — finding
memories by meaning, not just words (e.g. \"how do I pay tax\" matches a note
titled \"VAT filing steps\"). It's optional. You can always enable it later
with `phantombot embedding`; after changing provider, model, or document
prefix, backfill immediately with `phantombot memory index --reembed`.
Threat screening remains active independently of the embedding provider.";

const VOICE: &str = "Give your agent a voice: it can speak replies (text-to-speech) and
transcribe voice notes you send it (speech-to-text). Pick from ElevenLabs
or OpenAI Compatible (paid, API key). It's optional —
you can always set it up later with `phantombot voice`.";

/// The wizards and host actions `init` strings together. Each wizard answers
/// with its exit code.
pub trait InitHost {
    fn load_config(&mut self) -> Result<Config, String>;
    fn detect_availability(&mut self, config: &Config) -> Availability;
    /// Is this binary runnable?
    fn probe(&mut self, bin: &str) -> bool;
    fn run_harness(&mut self, c: &Config, a: &Availability, p: &mut dyn Prompter) -> i32;
    fn run_persona(&mut self, p: &mut dyn Prompter) -> i32;
    /// The persona to bind a channel to; `None` skips the channel.
    fn pick_persona(
        &mut self,
        config: &Config,
        channel: &str,
        p: &mut dyn Prompter,
    ) -> Result<Option<String>, String>;
    fn run_phantomchat(&mut self, persona: &str, p: &mut dyn Prompter) -> i32;
    fn run_telegram(&mut self, persona: &str, p: &mut dyn Prompter) -> i32;
    fn run_embedding(&mut self, p: &mut dyn Prompter);
    fn run_voice(&mut self, p: &mut dyn Prompter);
    /// The user to enable linger for, when the service needs it first.
    fn linger_needed_for(&mut self) -> Option<String>;
    fn enable_linger(&mut self, user: &str) -> bool;
    fn install(&mut self) -> i32;
}

/// `runInitFlow`: harness, persona, PhantomChat, Telegram. The first non-zero
/// exit code ends it. Both channels are optional.
pub fn run_init_flow(
    config: &Config,
    availability: &Availability,
    host: &mut dyn InitHost,
    p: &mut dyn Prompter,
) -> Result<i32, String> {
    let code = host.run_harness(config, availability, p);
    if code != 0 {
        return Ok(code);
    }
    let code = host.run_persona(p);
    if code != 0 {
        return Ok(code);
    }
    let mut configured_any = false;
    if let Some(persona) = host.pick_persona(config, "PhantomChat", p)? {
        let code = host.run_phantomchat(&persona, p);
        if code != 0 {
            return Ok(code);
        }
        configured_any = true;
    }
    if let Some(persona) = host.pick_persona(config, "Telegram", p)? {
        let code = host.run_telegram(&persona, p);
        if code != 0 {
            return Ok(code);
        }
        configured_any = true;
    }
    if !configured_any {
        p.note("No channels configured", NO_CHANNELS);
    }
    Ok(0)
}

/// `pickChannelPersona`: the personas on disk plus "None". The default is read
/// from the state file, since the persona step may just have changed it.
pub fn pick_channel_persona(
    config: &Config,
    channel: &str,
    state_path: &Path,
    p: &mut dyn Prompter,
) -> Result<Option<String>, String> {
    let personas = list_persona_dirs(config);
    let Some(first) = personas.first() else {
        return Ok(None);
    };
    let default = crate::state::load_state_in(state_path)?
        .default_persona
        .unwrap_or_else(|| config.default_persona.clone());
    let initial = personas.iter().find(|n| **n == default).unwrap_or(first);
    let mut options: Vec<PromptOption> = personas
        .iter()
        .map(|name| PromptOption {
            value: name.clone(),
            label: name.clone(),
            hint: (*name == default).then(|| "default".to_string()),
        })
        .collect();
    options.push(PromptOption {
        value: NONE.to_string(),
        label: format!("None — skip {channel}"),
        hint: None,
    });
    Ok(p.choose(&ChoosePrompt {
        title: format!("Set up {channel} for which persona?"),
        description: None,
        initial: Some(initial.clone()),
        options,
    })
    .filter(|chosen| chosen != NONE))
}

/// Backing out counts as "no".
fn confirm(p: &mut dyn Prompter, title: &str, initial: bool) -> bool {
    p.confirm(&ConfirmPrompt {
        title: title.to_string(),
        detail: None,
        initial: Some(initial),
    })
    .unwrap_or(false)
}

/// The whole wizard. Returns the exit code.
pub fn run_init(host: &mut dyn InitHost, p: &mut dyn Prompter, err: &mut dyn Write) -> i32 {
    match wizard(host, p) {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(err, "init: {e}");
            1
        }
    }
}

fn wizard(host: &mut dyn InitHost, p: &mut dyn Prompter) -> Result<i32, String> {
    p.intro("Welcome to Phantombot");
    p.note("Setup Flow", SETUP_FLOW);
    if !confirm(p, "Ready to start?", true) {
        p.outro("Setup cancelled.");
        return Ok(1);
    }

    let config = host.load_config()?;
    p.intro("Probing installed AI harnesses to find ones on PATH...");
    let availability = host.detect_availability(&config);
    let on_path: Vec<&str> = SUPPORTED_HARNESSES
        .into_iter()
        .filter(|id| availability.get(id).is_some_and(|bin| host.probe(bin)))
        .collect();
    if on_path.is_empty() {
        p.note("Probe result", NO_HARNESS);
    } else {
        let found = format!("Found AI harnesses on PATH: {}", on_path.join(", "));
        p.note("Probe result", &found);
    }
    p.note("Channels", CHANNELS);

    let code = run_init_flow(&config, &availability, host, p)?;
    if code != 0 {
        return Ok(code);
    }

    // Both extras are optional: whatever happens in them, the install step
    // still comes.
    p.intro("Semantic Memory Search (optional)");
    p.note("What this improves", SEMANTIC_SEARCH);
    if confirm(p, "Set up semantic search now? (optional)", false) {
        host.run_embedding(p);
    }
    p.intro("Voice — TTS / STT (optional)");
    p.note("What this adds", VOICE);
    if confirm(p, "Set up voice now? (optional)", false) {
        host.run_voice(p);
    }

    p.intro("Final step: Background Service Installation");
    if let Some(user) = host.linger_needed_for() {
        let command = format!("sudo loginctl enable-linger {user}");
        p.note(
            "Systemd Linger Required",
            &format!(
                "Linux requires 'linger' to run services in the background when you are not logged in.\n\
                 We need to run '{command}' to configure this."
            ),
        );
        if !confirm(p, "Allow sudo to enable linger?", true) {
            p.outro("Service installation skipped. You will need to start phantombot manually.");
            return Ok(0);
        }
        if host.enable_linger(&user) {
            p.note("Success", "Linger enabled successfully.");
        } else {
            p.note(
                "Error",
                &format!("Failed to enable linger. You may need to run '{command}' manually."),
            );
        }
    }

    let install = confirm(p, "Install Phantombot as a background service now?", true);
    if install {
        let code = host.install();
        if code != 0 {
            return Ok(code);
        }
    }
    p.outro(match (install, on_path.is_empty()) {
        (true, true) => {
            "All done! Your Phantombot is running, but no AI harness was found on PATH.\n\
             Once you install and configure a harness (like claude or pi), run `phantombot harness` to wire it up."
        }
        (true, false) => "All done! Your Phantombot is now running and ready to chat.",
        (false, true) => {
            "Setup complete! Start your bot anytime with `phantombot run`.\n\
             Remember to run `phantombot harness` after you configure an AI harness."
        }
        (false, false) => "Setup complete! Start your bot anytime with `phantombot run`.",
    });
    Ok(0)
}

/// `probeHarness`: `<bin> --version` exits 0 and prints something in time.
/// Never a prompt, which would cost a paid model call.
pub fn probe_harness(bin: &str, timeout: Duration) -> bool {
    version_output(bin, None, timeout).is_some_and(|out| !crate::js::trim(&out).is_empty())
}

/// What `<bin> --version` prints when it exits 0 in time. `env` replaces the
/// inherited environment.
pub(crate) fn version_output(
    bin: &str,
    env: Option<&BTreeMap<String, String>>,
    timeout: Duration,
) -> Option<String> {
    let mut command = Command::new(bin);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(env) = env {
        command.env_clear().envs(env);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + timeout;
    let (tx, rx) = std::sync::mpsc::channel();
    if let Some(mut pipe) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
        });
    }
    let exited = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    if !exited {
        return None;
    }
    // A grandchild can keep the pipe open, so this wait is bounded too.
    let left = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(100));
    rx.recv_timeout(left).ok()
}

/// The production host: the real wizards, sudo and the service install. The
/// persona step is passed in.
pub struct LiveInitHost<'a> {
    pub persona_step: &'a mut dyn FnMut(&mut dyn Prompter) -> i32,
}

fn reload(command: &str) -> Result<Config, i32> {
    crate::config::load(None).map_err(|e| {
        eprintln!("{command}: {e}");
        1
    })
}

impl InitHost for LiveInitHost<'_> {
    fn load_config(&mut self) -> Result<Config, String> {
        crate::config::load(None).map_err(|e| e.to_string())
    }
    fn detect_availability(&mut self, config: &Config) -> Availability {
        let path_env = std::env::var("PATH").unwrap_or_default();
        crate::harness_cli::detect_availability(config, &path_env)
    }
    fn probe(&mut self, bin: &str) -> bool {
        probe_harness(bin, PROBE_TIMEOUT)
    }
    fn run_harness(&mut self, c: &Config, a: &Availability, p: &mut dyn Prompter) -> i32 {
        crate::harness_cli::run_harness(crate::harness_cli::RunHarnessInput {
            persona: None,
            config: c,
            availability: a,
            state_path: &crate::state::state_path(),
            prompter: p,
            err: &mut std::io::stderr(),
            native: &mut crate::harness_cli::LiveNativeHost,
            service: &mut *crate::services::platform::default_service_control(),
        })
    }
    fn run_persona(&mut self, p: &mut dyn Prompter) -> i32 {
        (self.persona_step)(p)
    }
    fn pick_persona(
        &mut self,
        config: &Config,
        channel: &str,
        p: &mut dyn Prompter,
    ) -> Result<Option<String>, String> {
        pick_channel_persona(config, channel, &crate::state::state_path(), p)
    }
    fn run_phantomchat(&mut self, persona: &str, p: &mut dyn Prompter) -> i32 {
        let config = match reload("phantomchat") {
            Ok(config) => config,
            Err(code) => return code,
        };
        crate::phantomchat_cli::run_phantomchat(crate::phantomchat_cli::RunPhantomchatInput {
            persona: Some(persona),
            config: &config,
            state_path: &crate::state::state_path(),
            prompter: p,
            err: &mut std::io::stderr(),
            fetch_relays: &mut crate::channels::relays_source::fetch_canonical_relays,
            service: &mut *crate::services::platform::default_service_control(),
        })
    }
    fn run_telegram(&mut self, persona: &str, p: &mut dyn Prompter) -> i32 {
        crate::telegram_cli::run_telegram(crate::telegram_cli::RunTelegramInput {
            persona: Some(persona),
            load_config: &mut |name| crate::config::load(name).map_err(|e| e.to_string()),
            state_path: &crate::state::state_path(),
            prompter: p,
            err: &mut std::io::stderr(),
            validate_token: &mut |token| {
                crate::telegram_api::telegram_get_me(
                    token,
                    &crate::telegram_api::ReqwestGetMeFetch,
                    None,
                )
            },
            service: &mut *crate::services::platform::default_service_control(),
        })
    }
    fn run_embedding(&mut self, p: &mut dyn Prompter) {
        crate::embedding_cli::run_embedding(crate::embedding_cli::RunEmbeddingInput {
            persona: None,
            config: None,
            prompter: p,
            err: &mut std::io::stderr(),
            deps: &mut crate::embedding_cli::LiveEmbeddingDeps,
            service: &mut *crate::services::platform::default_service_control(),
            embedded: true,
        });
    }
    fn run_voice(&mut self, p: &mut dyn Prompter) {
        crate::voice_cli::run_voice(crate::voice_cli::RunVoiceInput {
            persona: None,
            config: None,
            prompter: p,
            err: &mut std::io::stderr(),
            http: &mut crate::voice::LiveVoiceHttp,
            write_secret: &mut crate::voice_cli::live_write_secret,
            service: &mut *crate::services::platform::default_service_control(),
            embedded: true,
        });
    }
    fn linger_needed_for(&mut self) -> Option<String> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let env = crate::services::systemd::ensure_user_systemd_env_process(None);
        let missing = !env.ready
            && env
                .reason
                .is_some_and(|r| r.contains("enable linger first"));
        missing.then(crate::services::autostart_boot::current_username)
    }
    fn enable_linger(&mut self, user: &str) -> bool {
        // An argv, never a shell line: the name is not ours.
        Command::new("sudo")
            .args(["loginctl", "enable-linger", user])
            .status()
            .is_ok_and(|s| s.success())
    }
    fn install(&mut self) -> i32 {
        crate::install::run_install(
            &crate::install::RunInstallInput::default(),
            &mut crate::install::InstallSeams::default(),
            &mut |s| {
                let _ = std::io::stdout().write_all(s.as_bytes());
            },
            &mut |s| {
                let _ = std::io::stderr().write_all(s.as_bytes());
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel_setup::testing::FakePrompter;
    use crate::embedding_cli::tests::cfg;

    /// Records every step; `fail` makes one of them exit with a code.
    struct FakeHost {
        dir: tempfile::TempDir,
        calls: Vec<String>,
        fail: Option<(&'static str, i32)>,
        /// The persona per channel, `None` to skip.
        phantomchat: Option<&'static str>,
        telegram: Option<&'static str>,
        availability: Availability,
        runnable: bool,
        linger: Option<String>,
        linger_works: bool,
        config_error: bool,
    }

    fn host() -> FakeHost {
        FakeHost {
            dir: tempfile::tempdir().unwrap(),
            calls: Vec::new(),
            fail: None,
            phantomchat: Some("lena"),
            telegram: Some("lena"),
            availability: Availability::from([
                ("claude", "/bin/claude".to_string()),
                ("native", "/bin/phantombot".to_string()),
            ]),
            runnable: true,
            linger: None,
            linger_works: true,
            config_error: false,
        }
    }

    impl FakeHost {
        fn step(&mut self, name: &str) -> i32 {
            self.calls.push(name.to_string());
            let kind = name.split(':').next();
            self.fail
                .filter(|(step, _)| Some(*step) == kind)
                .map_or(0, |(_, code)| code)
        }
        fn flow(&mut self) -> i32 {
            let config = self.load_config().unwrap();
            let available = self.availability.clone();
            run_init_flow(&config, &available, self, &mut FakePrompter::new(&[])).unwrap()
        }
        fn wizard(&mut self, answers: &[&str]) -> (i32, FakePrompter, String) {
            let mut p = FakePrompter::new(answers);
            let mut err = Vec::new();
            let code = run_init(self, &mut p, &mut err);
            (code, p, String::from_utf8(err).unwrap())
        }
    }

    impl InitHost for FakeHost {
        fn load_config(&mut self) -> Result<Config, String> {
            if self.config_error {
                return Err("bad toml".into());
            }
            Ok(cfg(self.dir.path(), serde_json::Value::Null))
        }
        fn detect_availability(&mut self, _c: &Config) -> Availability {
            self.availability.clone()
        }
        fn probe(&mut self, _bin: &str) -> bool {
            self.runnable
        }
        fn run_harness(&mut self, c: &Config, a: &Availability, _p: &mut dyn Prompter) -> i32 {
            assert_eq!(c.personas_dir, self.dir.path());
            assert_eq!(*a, self.availability);
            self.step("harness")
        }
        fn run_persona(&mut self, _p: &mut dyn Prompter) -> i32 {
            self.step("persona")
        }
        fn pick_persona(
            &mut self,
            _c: &Config,
            channel: &str,
            _p: &mut dyn Prompter,
        ) -> Result<Option<String>, String> {
            self.calls.push(format!("pick {channel}"));
            let pick = match channel {
                "PhantomChat" => self.phantomchat,
                _ => self.telegram,
            };
            Ok(pick.map(str::to_string))
        }
        fn run_phantomchat(&mut self, persona: &str, _p: &mut dyn Prompter) -> i32 {
            self.step(&format!("phantomchat:{persona}"))
        }
        fn run_telegram(&mut self, persona: &str, _p: &mut dyn Prompter) -> i32 {
            self.step(&format!("telegram:{persona}"))
        }
        fn run_embedding(&mut self, _p: &mut dyn Prompter) {
            self.step("embedding");
        }
        fn run_voice(&mut self, _p: &mut dyn Prompter) {
            self.step("voice");
        }
        fn linger_needed_for(&mut self) -> Option<String> {
            self.linger.clone()
        }
        fn enable_linger(&mut self, user: &str) -> bool {
            self.step(&format!("linger:{user}"));
            self.linger_works
        }
        fn install(&mut self) -> i32 {
            self.step("install")
        }
    }

    const ALL: [&str; 6] = [
        "harness",
        "persona",
        "pick PhantomChat",
        "phantomchat:lena",
        "pick Telegram",
        "telegram:lena",
    ];

    #[test]
    fn runs_every_step_in_order_and_binds_each_channel_to_its_own_pick() {
        let mut h = host();
        assert_eq!(h.flow(), 0);
        assert_eq!(h.calls, ALL);
        let mut h = host();
        h.telegram = Some("kai");
        assert_eq!(h.flow(), 0);
        assert_eq!(h.calls[3], "phantomchat:lena");
        assert_eq!(h.calls[5], "telegram:kai");
    }

    #[test]
    fn the_first_failing_step_ends_the_flow_with_its_code() {
        for (step, code, reached) in [
            ("harness", 7, 1),
            ("persona", 3, 2),
            ("phantomchat", 5, 4),
            ("telegram", 9, 6),
        ] {
            let mut h = host();
            h.fail = Some((step, code));
            assert_eq!(h.flow(), code, "{step}");
            assert_eq!(h.calls, ALL[..reached], "{step}");
        }
    }

    #[test]
    fn a_skipped_channel_does_not_run_and_skipping_both_warns() {
        let mut h = host();
        h.phantomchat = None;
        let (_, p, _) = h.wizard(&["yes"]);
        assert!(h.calls.contains(&"telegram:lena".to_string()));
        assert!(!h.calls.iter().any(|c| c.starts_with("phantomchat")));
        assert!(!p.notes.iter().any(|(t, _)| t == "No channels configured"));
        h.telegram = None;
        h.calls.clear();
        let (_, p, _) = h.wizard(&["yes"]);
        assert_eq!(h.calls[..4], [ALL[0], ALL[1], ALL[2], ALL[4]]);
        assert!(p.notes.iter().any(|(t, _)| t == "No channels configured"));
    }

    #[test]
    fn the_wizard_offers_the_extras_and_installs() {
        let mut h = host();
        let (code, p, _) = h.wizard(&["yes", "yes", "yes", "yes"]);
        assert_eq!(code, 0);
        assert_eq!(h.calls[6..], ["embedding", "voice", "install"]);
        let defaults: Vec<_> = p.confirms.iter().map(|c| c.initial).collect();
        assert_eq!(defaults, [Some(true), Some(false), Some(false), Some(true)]);
        // In the harness order, not the map's.
        assert_eq!(p.notes[1].1, "Found AI harnesses on PATH: native, claude");
        assert_eq!(
            p.outros,
            ["All done! Your Phantombot is now running and ready to chat."]
        );
    }

    #[test]
    fn a_failed_extra_never_stops_the_install_but_a_failed_install_is_the_exit_code() {
        let mut h = host();
        h.fail = Some(("embedding", 1));
        let (code, _, _) = h.wizard(&["yes", "yes", "no", "yes"]);
        assert_eq!((code, h.calls.last().unwrap().as_str()), (0, "install"));
        let mut h = host();
        h.fail = Some(("install", 2));
        let (code, p, _) = h.wizard(&["yes", "no", "no", "yes"]);
        assert_eq!(code, 2);
        assert!(p.outros.is_empty());
    }

    #[test]
    fn declining_the_start_or_a_broken_config_runs_nothing() {
        for answers in [&["no"][..], &[]] {
            let mut h = host();
            let (code, p, _) = h.wizard(answers);
            assert_eq!(code, 1);
            assert_eq!(p.outros, ["Setup cancelled."]);
            assert!(h.calls.is_empty());
        }
        let mut h = host();
        h.config_error = true;
        let (code, _, err) = h.wizard(&["yes"]);
        assert_eq!((code, err.as_str()), (1, "init: bad toml\n"));
        assert!(h.calls.is_empty());
    }

    #[test]
    fn a_failed_step_ends_the_wizard_before_the_extras() {
        let mut h = host();
        h.fail = Some(("persona", 3));
        let (code, p, _) = h.wizard(&["yes", "yes", "yes", "yes"]);
        assert_eq!(code, 3);
        assert_eq!(p.confirms.len(), 1);
    }

    #[test]
    fn without_a_runnable_harness_it_says_so_at_both_ends() {
        let mut h = host();
        h.runnable = false;
        let (_, p, _) = h.wizard(&["yes", "no", "no", "yes"]);
        assert_eq!(p.notes[1], ("Probe result".into(), NO_HARNESS.into()));
        assert!(p.outros[0].contains("no AI harness was found on PATH"));
        let (_, p, _) = h.wizard(&["yes", "no", "no", "no"]);
        assert!(p.outros[0].contains("Remember to run `phantombot harness`"));
    }

    #[test]
    fn linger_is_asked_for_first_and_refusing_it_skips_the_install() {
        let mut h = host();
        h.linger = Some("robbie".into());
        let (code, p, _) = h.wizard(&["yes", "no", "no", "no"]);
        assert_eq!(code, 0);
        assert_eq!(h.calls.last().unwrap(), "telegram:lena");
        assert!(p.outros[0].starts_with("Service installation skipped."));
        // A failed sudo still offers the install.
        h.calls.clear();
        h.linger_works = false;
        let (_, p, _) = h.wizard(&["yes", "no", "no", "yes", "yes"]);
        assert_eq!(h.calls[6..], ["linger:robbie", "install"]);
        let (title, body) = p.notes.last().unwrap();
        assert_eq!(title, "Error");
        assert!(body.contains("'sudo loginctl enable-linger robbie'"));
    }

    #[test]
    fn the_channel_picker_preselects_the_state_default_and_offers_none() {
        let t = tempfile::tempdir().unwrap();
        let config = cfg(t.path(), serde_json::Value::Null);
        std::fs::create_dir(t.path().join("kai")).unwrap();
        let state = t.path().join("state.json");
        std::fs::write(&state, r#"{"default_persona":"kai"}"#).unwrap();
        let pick = |answers: &[&str]| {
            let mut p = FakePrompter::new(answers);
            let picked = pick_channel_persona(&config, "Telegram", &state, &mut p).unwrap();
            (picked, p.chosen)
        };
        let (picked, asked) = pick(&["nova"]);
        assert_eq!(picked.as_deref(), Some("nova"));
        assert_eq!(asked[0].initial.as_deref(), Some("kai"));
        assert_eq!(asked[0].title, "Set up Telegram for which persona?");
        assert_eq!(
            asked[0].options.last().unwrap().label,
            "None — skip Telegram"
        );
        assert_eq!(pick(&[NONE]).0, None);
        assert_eq!(pick(&[]).0, None);
    }

    #[test]
    fn the_channel_picker_asks_nothing_without_personas() {
        let t = tempfile::tempdir().unwrap();
        let mut config = cfg(t.path(), serde_json::Value::Null);
        config.personas_dir = t.path().join("none");
        let mut p = FakePrompter::new(&["x"]);
        let state = t.path().join("state.json");
        assert_eq!(
            pick_channel_persona(&config, "Telegram", &state, &mut p),
            Ok(None)
        );
        assert!(p.chosen.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_probe_wants_a_clean_exit_with_output_in_time() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let probe = |name: &str, body: &str, ms: u64| {
            let path = t.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            probe_harness(path.to_str().unwrap(), Duration::from_millis(ms))
        };
        assert!(probe("ok", "[ \"$1\" = --version ] && echo 1.0", 5000));
        assert!(!probe("silent", "exit 0", 5000));
        assert!(!probe("failing", "echo 1.0; exit 3", 5000));
        let started = Instant::now();
        assert!(!probe("hung", "exec sleep 30", 200));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(!probe_harness("/no/such/binary", Duration::from_secs(1)));
    }
}
