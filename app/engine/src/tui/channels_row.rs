//! The live Configure → Chat Channels row (`changeChannels` in
//! `src/tui/App.tsx`), R8b.
//!
//! [`super::app_channels::change_channels`] is the row's flow over injected
//! deps. This module is the production end it runs against in the app: the
//! host's and the persona's config layers loaded the way `App.tsx` loads them,
//! the persona's phantomchat block and Telegram bot read for the picker's
//! hints, the CLI's own write paths
//! ([`crate::phantomchat_cli::ensure_identity`] /
//! [`crate::phantomchat_cli::save_allowlist`],
//! [`crate::telegram_cli::apply_telegram_config`]) behind the flow's two deps
//! traits, and the daemon behind `maybePromptRestart`.
//!
//! Nothing is written before the walkthrough saves: the hints are reads (the
//! phantomchat identity is only minted when the phantomchat walkthrough asks
//! for it, after the picker), and every write goes through the function the
//! equivalent CLI subcommand calls.
//!
//! The two network calls — Telegram's `getMe` and the canonical relay list —
//! are injected so tests stay off the network; [`run_change_channels`] wraps
//! the real ones.

use std::path::{Path, PathBuf};

use super::app_channels::change_channels;
use super::app_flow::start_flow;
use super::app_questions::QuestionBridge;
use super::app_settings::{channels_failed, PhantomchatChannelInfo, TelegramChannelInfo};
use super::app_shell::Shell;
use super::channels_flow::{
    ChannelsDeps, ChannelsExisting, ChannelsQuestions, PhantomchatDeps, PhantomchatExisting,
    TokenCheck,
};
use super::question_queue::QuestionPump;
use crate::channels::phantomchat::persona_store::load as load_phantomchat;
use crate::channels::relays_source::fetch_canonical_relays;
use crate::config::persona_config::{resolve_persona_write_target, PersonaWriteScope};
use crate::phantomchat_cli::{ensure_identity, save_allowlist};
use crate::services::lifecycle::ServiceControl;
use crate::telegram_api::{telegram_get_me, GetMeResult, ReqwestGetMeFetch};
use crate::telegram_cli::{apply_telegram_config, existing_account};

/// `telegramGetMe(token)` as the flow's `TokenCheck`.
fn live_validate_token(token: &str) -> TokenCheck {
    match telegram_get_me(token, &ReqwestGetMeFetch, None) {
        GetMeResult::Ok(bot) => TokenCheck::Ok {
            username: bot.username,
            id: bot.id as f64,
        },
        GetMeResult::Err(error) => TokenCheck::Err { error },
    }
}

/// The persona's phantomchat block behind [`PhantomchatDeps`]: the CLI
/// helpers (`ensurePhantomchatIdentity`, `savePhantomchatAllowlist`), with the
/// failure parked for the flow's caller.
struct LivePhantomchat<'a> {
    agent_dir: PathBuf,
    fetch_relays: &'a mut dyn FnMut() -> Option<Vec<String>>,
    error: Option<String>,
}

impl PhantomchatDeps for LivePhantomchat<'_> {
    fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }

    /// `ensurePhantomchatIdentity(agentDir)` + the allowlist as stored: a key
    /// that cannot be read (or created) is parked for the caller instead of
    /// failing here — the flow checks the parked error before it asks.
    fn identity(&mut self) -> PhantomchatExisting {
        let identity = match ensure_identity(&self.agent_dir) {
            Ok(identity) => identity,
            Err(error) => {
                self.error = Some(error);
                return PhantomchatExisting {
                    npub: String::new(),
                    allowed_npubs: Vec::new(),
                };
            }
        };
        PhantomchatExisting {
            npub: identity.npub,
            allowed_npubs: load_phantomchat(&self.agent_dir)
                .map(|channel| channel.allowed_npubs)
                .unwrap_or_default(),
        }
    }

    /// `savePhantomchatAllowlist({ agentDir, nsec, allowedNpubs })`: the same
    /// CLI write, relays from the canonical list (cached/seed as fallback).
    fn save(&mut self, allowed_npubs: &[String]) -> String {
        let identity = match ensure_identity(&self.agent_dir) {
            Ok(identity) => identity,
            Err(error) => {
                self.error = Some(error);
                return String::new();
            }
        };
        match save_allowlist(
            &self.agent_dir,
            &identity.nsec,
            allowed_npubs,
            self.fetch_relays,
        ) {
            Ok(path) => path.display().to_string(),
            Err(error) => {
                self.error = Some(error);
                String::new()
            }
        }
    }
}

/// The Telegram bot block behind [`ChannelsDeps`]: `getMe` for the token
/// check, `applyTelegramConfig` for the write, at the persona's write target.
struct LiveTelegram<'a> {
    existing: Option<ChannelsExisting>,
    persona: String,
    path: PathBuf,
    target_path: String,
    scope: PersonaWriteScope,
    validate_token: &'a mut dyn FnMut(&str) -> TokenCheck,
    error: Option<String>,
}

impl ChannelsDeps for LiveTelegram<'_> {
    fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }

    fn existing(&self) -> Option<&ChannelsExisting> {
        self.existing.as_ref()
    }

    fn validate_token(&mut self, token: &str) -> TokenCheck {
        (self.validate_token)(token)
    }

    fn save(&mut self, token: &str, allowed_user_ids: &[f64]) {
        if let Err(error) = apply_telegram_config(
            &self.path,
            token,
            allowed_user_ids,
            &self.persona,
            self.scope,
        ) {
            self.error = Some(format!("could not save {}: {error}", self.target_path));
        }
    }

    fn target_path(&self) -> &str {
        &self.target_path
    }
}

/// The persona's phantomchat and Telegram state as the picker's hints read it.
fn channel_infos(
    agent_dir: &Path,
    existing: Option<&ChannelsExisting>,
) -> (Option<PhantomchatChannelInfo>, Option<TelegramChannelInfo>) {
    let phantomchat = load_phantomchat(agent_dir).map(|channel| PhantomchatChannelInfo {
        allowed_npubs: channel.allowed_npubs.len(),
    });
    let telegram = existing.map(|e| TelegramChannelInfo {
        has_token: true,
        allowed_user_ids: e.allowed_user_ids.len(),
    });
    (phantomchat, telegram)
}

/// The row's live work: the two config layers, the picker's hints, the write
/// target, and [`change_channels`] over the live deps. Any failure before the
/// flow (a config that cannot be read, a write target that cannot be
/// resolved) lands as `channels failed: <message>`, the TS row's catch.
fn row(
    persona: &str,
    q: &mut dyn ChannelsQuestions,
    service: &mut dyn ServiceControl,
    validate_token: &mut dyn FnMut(&str) -> TokenCheck,
    fetch_relays: &mut dyn FnMut() -> Option<Vec<String>>,
) -> String {
    let mut live = || -> Result<String, String> {
        let global = crate::config::load(None).map_err(|e| e.to_string())?;
        let layered = crate::config::load(Some(persona)).map_err(|e| e.to_string())?;
        let agent_dir = global.personas_dir.join(persona);
        // The bot read the way the daemon reads it: the persona's own layered
        // block first, then the legacy per-persona routing table. A block
        // without a token is "not set up" — the same answer the hint gives.
        let existing = existing_account(&global, &layered, persona).filter(|e| !e.token.is_empty());
        let (phantomchat_info, telegram_info) = channel_infos(&agent_dir, existing.as_ref());
        let target =
            resolve_persona_write_target(&global.config_path, &global.personas_dir, persona)
                .map_err(|e| e.to_string())?;
        let mut phantomchat = LivePhantomchat {
            agent_dir,
            fetch_relays,
            error: None,
        };
        let mut telegram = LiveTelegram {
            existing,
            persona: persona.to_string(),
            path: target.path.clone(),
            target_path: target.path.display().to_string(),
            scope: target.scope,
            validate_token,
            error: None,
        };
        Ok(change_channels(
            persona,
            phantomchat_info.as_ref(),
            telegram_info.as_ref(),
            q,
            &mut phantomchat,
            &mut telegram,
            service,
        ))
    };
    match live() {
        Ok(notice) => notice,
        Err(error) => channels_failed(&error),
    }
}

/// The live `changeChannels(target)` row: returns the notice the bar ends on.
///
/// The network calls are the production ones: Telegram's `getMe` and the
/// canonical PhantomChat relay list.
pub fn run_change_channels(
    persona: &str,
    q: &mut dyn ChannelsQuestions,
    service: &mut dyn ServiceControl,
) -> String {
    let mut validate_token = |token: &str| live_validate_token(token);
    let mut fetch_relays = || fetch_canonical_relays();
    row(persona, q, service, &mut validate_token, &mut fetch_relays)
}

/// [`run_change_channels`] with the two network calls injected (tests).
pub fn run_change_channels_with(
    persona: &str,
    q: &mut dyn ChannelsQuestions,
    service: &mut dyn ServiceControl,
    validate_token: &mut dyn FnMut(&str) -> TokenCheck,
    fetch_relays: &mut dyn FnMut() -> Option<Vec<String>>,
) -> String {
    row(persona, q, service, validate_token, fetch_relays)
}

/// `HostCommand::Configure(ConfigureAction::ChangeChannels)` — the row on its
/// own `tui-flow` thread: the questions go through the app's question bridge
/// ([`QuestionBridge`]) and the loop parks them on their screens, exactly like
/// every other flow-backed row ([`start_flow`]).
///
/// The persona is the phantom the app has selected (`selected_persona` over
/// the loaded snapshot, then `target.name` in `App.tsx`): the caller resolves
/// it and passes it in. `shell.router.persona_name()` can name a phantom that
/// was renamed or removed since the router opened, and a row writing for that
/// stale name would create a `personas/<oldname>` identity for nothing.
/// The daemon control is built on the worker thread, where it is used.
pub fn start_change_channels(
    shell: &mut Shell,
    persona: String,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    start_flow(shell, "channels", wake, move |questions| {
        let mut bridge = QuestionBridge::new(questions);
        let mut service = crate::services::platform::default_service_control();
        run_change_channels(&persona, &mut bridge, &mut service)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::phantomchat::persona_store::{save, SaveChannel};
    use crate::cli_restart::testing::FakeService;
    use crate::cli_restart::RESTART_QUESTION;
    use crate::engine_scope::{run_in_engine_scope, EngineScope};
    use crate::tui::channels_flow::{ChooseInput, ConfirmInput, ValueInput};
    use crate::vault::identity;
    use std::collections::VecDeque;

    const GOOD: &str = "12345678:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1";
    const NPUB: &str = "npub1sn0wdenkukak0d9dfczzeacvhkrgz92ak56egt7vdgzn8pv2wfqqhrjdv9";

    /// The host every test runs on: a scratch config home, data home and
    /// persona directory, inside an engine scope so no real host is touched.
    struct Host {
        config_path: PathBuf,
        persona_dir: PathBuf,
    }

    impl Host {
        fn write_persona_config(&self, toml: &str) {
            std::fs::write(self.persona_dir.join("config.toml"), toml).unwrap();
        }
    }

    fn on_a_host(body: impl FnOnce(&Host)) {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // The host's ambient bot token must not leak into the scratch config:
        // the loader reads `TELEGRAM_BOT_TOKEN` (the default persona's) and the
        // persona's own `_LENA` variable from the environment.
        let cleared: Vec<(&str, Option<String>)> =
            ["TELEGRAM_BOT_TOKEN", "TELEGRAM_BOT_TOKEN_LENA"]
                .into_iter()
                .map(|name| (name, std::env::var(name).ok()))
                .collect();
        for (name, _) in &cleared {
            std::env::remove_var(name);
        }
        let dir = tempfile::tempdir().unwrap();
        let at = |d: &str| dir.path().join(d);
        let config_home = at("config");
        let data_home = at("data");
        let state_home = at("state");
        let config_path = config_home.join("phantombot").join("config.toml");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, "default_persona = \"lena\"\n").unwrap();
        let persona_dir = data_home.join("phantombot").join("personas").join("lena");
        std::fs::create_dir_all(&persona_dir).unwrap();
        let scope = EngineScope {
            config_home: config_home.display().to_string(),
            data_home: data_home.display().to_string(),
            state_home: state_home.display().to_string(),
            ..Default::default()
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_in_engine_scope(scope, || {
                body(&Host {
                    config_path,
                    persona_dir,
                })
            })
        }));
        for (name, value) in cleared {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    /// One queue for every question kind, as the app's screens answer.
    #[derive(Default)]
    struct Script {
        chooses: VecDeque<Option<String>>,
        values: VecDeque<Option<String>>,
        confirms: VecDeque<bool>,
        asked_choices: Vec<ChooseInput>,
        asked_values: Vec<ValueInput>,
        asked_confirms: Vec<ConfirmInput>,
    }

    impl Script {
        fn new(chooses: Vec<Option<&str>>, values: Vec<Option<&str>>, confirms: Vec<bool>) -> Self {
            Script {
                chooses: chooses.into_iter().map(|c| c.map(str::to_string)).collect(),
                values: values.into_iter().map(|c| c.map(str::to_string)).collect(),
                confirms: confirms.into(),
                ..Default::default()
            }
        }
    }

    impl ChannelsQuestions for Script {
        fn choose(&mut self, input: ChooseInput) -> Option<String> {
            self.asked_choices.push(input);
            self.chooses.pop_front().flatten()
        }
        fn value(&mut self, input: ValueInput) -> Option<String> {
            self.asked_values.push(input);
            self.values.pop_front().flatten()
        }
        fn confirm(&mut self, input: ConfirmInput) -> bool {
            self.asked_confirms.push(input);
            self.confirms.pop_front().unwrap_or(false)
        }
    }

    fn active() -> FakeService {
        FakeService {
            active: true,
            ..Default::default()
        }
    }

    fn accepting() -> impl FnMut(&str) -> TokenCheck {
        |_token: &str| TokenCheck::Ok {
            username: "lena_bot".to_string(),
            id: 42.0,
        }
    }

    fn no_relays() -> impl FnMut() -> Option<Vec<String>> {
        || None
    }

    fn phantomchat_json(dir: &Path, nsec: &str, allowed_npubs: &[&str]) {
        save(
            dir,
            &SaveChannel {
                nsec: nsec.to_string(),
                relays: vec!["wss://relay.example".to_string()],
                allowed_npubs: allowed_npubs.iter().map(|s| s.to_string()).collect(),
                tofu: Some(allowed_npubs.is_empty()),
                greeted: None,
            },
        )
        .unwrap();
    }

    fn nsec_of(dir: &Path) -> String {
        identity::read_nsec(&dir.join(identity::IDENTITY_FILE)).expect("an identity was minted")
    }

    #[test]
    fn the_picker_hints_read_the_live_blocks() {
        on_a_host(|host| {
            let nsec = identity::encode_nsec(&identity::generate_secret());
            phantomchat_json(&host.persona_dir, &nsec, &[]);
            host.write_persona_config(
                "[channels.telegram]\ntoken = \"12345678:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1\"\nallowed_user_ids = [7, 8, 9]\n",
            );
            let mut q = Script::new(vec![None], vec![], vec![]);
            let mut svc = active();
            let notice = run_change_channels_with(
                "lena",
                &mut q,
                &mut svc,
                &mut accepting(),
                &mut no_relays(),
            );
            assert_eq!(notice, "channels unchanged");
            assert!(svc.calls.is_empty());
            let picker = &q.asked_choices[0];
            assert_eq!(picker.title, "Chat channel for lena");
            let hints: Vec<&str> = picker
                .options
                .iter()
                .map(|o| o.hint.as_deref().unwrap_or_default())
                .collect();
            assert_eq!(hints, ["trust-on-first-use armed", "3 allowed user(s)"]);
        });
    }

    #[test]
    fn unset_channels_hint_not_set_up_and_esc_writes_nothing() {
        on_a_host(|host| {
            let mut q = Script::new(vec![None], vec![], vec![]);
            let mut svc = active();
            let notice = run_change_channels_with(
                "lena",
                &mut q,
                &mut svc,
                &mut accepting(),
                &mut no_relays(),
            );
            assert_eq!(notice, "channels unchanged");
            let hints: Vec<&str> = q.asked_choices[0]
                .options
                .iter()
                .map(|o| o.hint.as_deref().unwrap_or_default())
                .collect();
            assert_eq!(hints, ["not set up", "not set up"]);
            // Backing out at the picker mints nothing and writes nothing.
            assert!(!host.persona_dir.join(identity::IDENTITY_FILE).exists());
            assert!(!host.persona_dir.join("phantomchat.json").exists());
            assert_eq!(
                std::fs::read_to_string(&host.config_path).unwrap(),
                "default_persona = \"lena\"\n"
            );
            assert!(svc.calls.is_empty());
        });
    }

    #[test]
    fn picking_phantomchat_mints_the_key_saves_the_allowlist_and_offers_a_restart() {
        on_a_host(|host| {
            let mut q = Script::new(vec![Some("phantomchat")], vec![Some(NPUB)], vec![true]);
            let mut svc = active();
            let notice = run_change_channels_with(
                "lena",
                &mut q,
                &mut svc,
                &mut accepting(),
                &mut no_relays(),
            );
            // The restart offer's answer is the last thing on the bar.
            assert_eq!(notice, "Restart: restarted");
            assert_eq!(svc.calls, vec!["rerender", "restart"]);
            assert_eq!(q.asked_confirms[0].title, RESTART_QUESTION);

            // The identity was minted and the allowlist written through the
            // CLI's own path (phantomchat.json with the typed npub).
            let saved = load_phantomchat(&host.persona_dir).expect("phantomchat.json written");
            assert_eq!(saved.allowed_npubs, vec![NPUB.to_string()]);
            assert!(saved.greeted.is_empty());
            assert_eq!(
                saved.relays,
                crate::channels::phantomchat::DEFAULT_PHANTOMCHAT_RELAYS
                    .map(str::to_owned)
                    .to_vec()
            );
            let nsec = nsec_of(&host.persona_dir);
            assert!(
                identity::decode_secret(&nsec).is_some(),
                "a real key was minted"
            );
            // The prompt carried the minted npub and the armed hint.
            let prompt = &q.asked_values[0];
            assert!(prompt
                .hint
                .as_deref()
                .unwrap_or_default()
                .contains("empty arms trust-on-first-use"));
            assert!(prompt.allow_empty);
        });
    }

    #[test]
    fn an_empty_npub_arms_trust_on_first_use() {
        on_a_host(|host| {
            let mut q = Script::new(vec![Some("phantomchat")], vec![Some("")], vec![]);
            let mut svc = FakeService::default();
            let notice = run_change_channels_with(
                "lena",
                &mut q,
                &mut svc,
                &mut accepting(),
                &mut no_relays(),
            );
            assert!(
                notice.contains("trust-on-first-use armed"),
                "notice was {notice:?}"
            );
            let saved = load_phantomchat(&host.persona_dir).expect("phantomchat.json written");
            assert!(saved.allowed_npubs.is_empty());
        });
    }

    #[test]
    fn an_unusable_identity_fails_the_row_before_any_screen() {
        on_a_host(|host| {
            // identity.json with an nsec that is not a valid secret key.
            std::fs::write(
                host.persona_dir.join(identity::IDENTITY_FILE),
                "{\"nsec\":\"not-a-key\"}\n",
            )
            .unwrap();
            let mut q = Script::new(vec![Some("phantomchat")], vec![Some(NPUB)], vec![]);
            let mut svc = active();
            let notice = run_change_channels_with(
                "lena",
                &mut q,
                &mut svc,
                &mut accepting(),
                &mut no_relays(),
            );
            assert!(
                notice.starts_with("channels failed: "),
                "notice was {notice:?}"
            );
            // The failure came before the npub prompt — never an npub asked
            // for that could not be saved against.
            assert!(q.asked_values.is_empty(), "asked {:?}", q.asked_values);
            assert!(svc.calls.is_empty());
        });
    }

    #[test]
    fn picking_telegram_validates_the_token_and_writes_the_global_block() {
        on_a_host(|host| {
            let mut validated: Vec<String> = Vec::new();
            let mut validate = |token: &str| {
                validated.push(token.to_string());
                TokenCheck::Ok {
                    username: "lena_bot".to_string(),
                    id: 42.0,
                }
            };
            let mut q = Script::new(
                vec![Some("telegram")],
                vec![Some(GOOD), Some("7, 8")],
                vec![true],
            );
            let mut svc = FakeService::default();
            let notice =
                run_change_channels_with("lena", &mut q, &mut svc, &mut validate, &mut no_relays());
            // No persona file exists, so the write lands in the global config
            // at the historical `[channels.telegram.personas.lena]` path.
            assert_eq!(
                notice,
                format!(
                    "channels saved to {} — bot @lena_bot",
                    host.config_path.display()
                )
            );
            assert_eq!(validated, vec![GOOD.to_string()]);
            let written = std::fs::read_to_string(&host.config_path).unwrap();
            assert!(
                written.contains("[channels.telegram.personas.lena]"),
                "config was {written}"
            );
            assert!(written.contains("token = \"12345678:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1\""));
            assert!(written.contains("allowed_user_ids = [7, 8]"));
            assert!(written.contains("poll_timeout_s = 30"));
            // The unit check always runs; nothing was asked to restart.
            assert_eq!(svc.calls, vec!["rerender"]);
        });
    }

    #[test]
    fn a_persona_config_keeps_the_telegram_write_in_the_persona_file() {
        on_a_host(|host| {
            host.write_persona_config("chattiness = \"normal\"\n");
            let mut q = Script::new(vec![Some("telegram")], vec![Some(GOOD), Some("7")], vec![]);
            let mut svc = FakeService::default();
            let notice = run_change_channels_with(
                "lena",
                &mut q,
                &mut svc,
                &mut accepting(),
                &mut no_relays(),
            );
            let persona_config = host.persona_dir.join("config.toml");
            assert_eq!(
                notice,
                format!(
                    "channels saved to {} — bot @lena_bot",
                    persona_config.display()
                )
            );
            let written = std::fs::read_to_string(&persona_config).unwrap();
            assert!(written.contains("[channels.telegram]"));
            assert!(!std::fs::read_to_string(&host.config_path)
                .unwrap()
                .contains("telegram"));
        });
    }

    #[test]
    fn a_rejected_token_never_writes_or_offers_a_restart() {
        on_a_host(|host| {
            let mut validate = |_: &str| TokenCheck::Err {
                error: "401 Unauthorized".to_string(),
            };
            let mut q = Script::new(
                vec![Some("telegram")],
                vec![Some(GOOD), Some("7")],
                vec![true],
            );
            let mut svc = active();
            let notice =
                run_change_channels_with("lena", &mut q, &mut svc, &mut validate, &mut no_relays());
            assert_eq!(
                notice,
                "channels unchanged — token rejected: 401 Unauthorized"
            );
            assert_eq!(
                std::fs::read_to_string(&host.config_path).unwrap(),
                "default_persona = \"lena\"\n"
            );
            assert!(svc.calls.is_empty());
        });
    }

    #[test]
    fn an_existing_telegram_block_prefills_the_ids_and_keeps_the_token() {
        on_a_host(|host| {
            host.write_persona_config(
                "[channels.telegram]\ntoken = \"12345678:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1\"\npoll_timeout_s = 30\nallowed_user_ids = [7, 8]\n",
            );
            // "users" keeps the token; the next answer is the new id list.
            let mut q = Script::new(
                vec![Some("telegram"), Some("users")],
                vec![Some("7, 8, 9")],
                vec![],
            );
            let mut svc = FakeService::default();
            let notice = run_change_channels_with(
                "lena",
                &mut q,
                &mut svc,
                &mut accepting(),
                &mut no_relays(),
            );
            assert!(notice.starts_with("channels saved to "));
            assert_eq!(
                q.asked_choices[0].options[1].hint.as_deref(),
                Some("2 allowed user(s)")
            );
            // The token prompt was skipped: the stored bot is kept.
            let titles: Vec<&str> = q.asked_values.iter().map(|v| v.title.as_str()).collect();
            assert_eq!(titles.len(), 1, "asked {titles:?}");
            assert!(titles[0].contains("Telegram user ID"));
            assert_eq!(q.asked_values[0].initial.as_deref(), Some("7, 8"));
            let written = std::fs::read_to_string(host.persona_dir.join("config.toml")).unwrap();
            assert!(written.contains("allowed_user_ids = [7, 8, 9]"));
            assert!(written.contains("token = \"12345678:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1\""));
        });
    }
    #[test]
    fn start_change_channels_parks_the_picker_on_the_loop_and_lands_its_notice() {
        on_a_host(|_host| {
            use crate::tui::app::RouterOptions;
            use crate::tui::app_dispatch::HostCommand;
            use crate::tui::question_queue::ScreenQuestion;
            let mut sh = Shell::new(RouterOptions {
                start_persona: Some("lena".to_string()),
                default_persona: "lena".to_string(),
                ..Default::default()
            });
            let pump =
                start_change_channels(&mut sh, "lena".to_string(), || {}).expect("the row starts");
            assert!(sh.router.prompting(), "the latch is up while the row runs");
            let question = pump.next_question().expect("the picker is asked");
            assert!(matches!(question, ScreenQuestion::Choice(_)));
            assert!(sh.park_question(question));
            // esc on the picker: nothing to change.
            assert!(pump.answer_command(&HostCommand::Choose(None)));
            let done = pump.next_question().expect("the row ends");
            assert_eq!(
                done,
                ScreenQuestion::FlowDone("channels unchanged".to_string())
            );
            assert!(sh.park_question(done));
            assert_eq!(sh.router.notice(), Some("channels unchanged"));
            assert!(!sh.router.prompting());
        });
    }

    #[test]
    fn start_change_channels_uses_the_phantom_it_is_given_not_the_router_name() {
        on_a_host(|_host| {
            use crate::tui::app::RouterOptions;
            use crate::tui::app_dispatch::HostCommand;
            use crate::tui::question_queue::ScreenQuestion;
            // The router still names a phantom that was renamed away: the
            // row must work on the phantom the screen is showing.
            let mut sh = Shell::new(RouterOptions {
                start_persona: Some("stale".to_string()),
                default_persona: "stale".to_string(),
                ..Default::default()
            });
            let pump =
                start_change_channels(&mut sh, "lena".to_string(), || {}).expect("the row starts");
            let question = pump.next_question().expect("the picker is asked");
            match &question {
                ScreenQuestion::Choice(request) => {
                    assert_eq!(request.title, "Chat channel for lena");
                }
                other => panic!("expected the picker, got {other:?}"),
            }
            assert!(sh.park_question(question));
            assert!(pump.answer_command(&HostCommand::Choose(None)));
            let done = pump.next_question().expect("the row ends");
            assert_eq!(
                done,
                ScreenQuestion::FlowDone("channels unchanged".to_string())
            );
            assert!(sh.park_question(done));
        });
    }
}
