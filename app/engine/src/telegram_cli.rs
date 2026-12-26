//! `phantombot telegram` (`src/cli/telegram.ts`, R7): bind a Telegram bot to a
//! persona. The token is proven with `getMe` before it is written; other
//! sections of the config file are kept.

use std::io::Write;
use std::path::Path;

use serde_json::Value;

use crate::channel_setup::{pick_persona, PersonaPick, PrompterQuestions};
use crate::cli_prompt::Prompter;
use crate::cli_restart::maybe_prompt_restart;
use crate::config::persona_config::{
    resolve_persona_write_target, set_in, update_config_toml, PersonaWriteScope,
};
use crate::config::Config;
use crate::services::lifecycle::ServiceControl;
use crate::telegram_api::GetMeResult;
use crate::tui::channels_flow::{configure_telegram, ChannelsDeps, ChannelsExisting, TokenCheck};
use crate::voice_cli::num;

const POLL_TIMEOUT_S: i64 = 30;

/// `applyTelegramConfig`: a persona's own config.toml describes one persona, so
/// its bot is the plain `[channels.telegram]` block; in the global file it is
/// `[channels.telegram.personas.<persona>]`.
pub fn apply_telegram_config(
    config_path: &Path,
    token: &str,
    allowed_user_ids: &[f64],
    persona: &str,
    scope: PersonaWriteScope,
) -> std::io::Result<()> {
    let mut base = vec!["channels", "telegram"];
    if scope == PersonaWriteScope::Global {
        base.extend(["personas", persona]);
    }
    update_config_toml(config_path, |toml| {
        let mut set = |key: &str, value| {
            let mut path = base.clone();
            path.push(key);
            set_in(toml, &path, value);
        };
        set("token", toml::Value::String(token.to_string()));
        set("poll_timeout_s", toml::Value::Integer(POLL_TIMEOUT_S));
        set(
            "allowed_user_ids",
            toml::Value::Array(allowed_user_ids.iter().map(|id| num(*id)).collect()),
        );
    })
}

/// A loaded account block (`{ token, allowedUserIds }`).
fn account(v: Option<&Value>) -> Option<ChannelsExisting> {
    let v = v.filter(|v| v.is_object())?;
    Some(ChannelsExisting {
        token: v["token"].as_str().unwrap_or_default().to_string(),
        allowed_user_ids: v["allowedUserIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_f64)
            .collect(),
    })
}

/// The bot live for `persona`: its layered account, else its entry in the
/// global routing table.
pub(crate) fn existing_account(
    host: &Config,
    layered: &Config,
    persona: &str,
) -> Option<ChannelsExisting> {
    account(layered.channels.get("telegram")).or_else(|| {
        account(
            host.channels
                .get("telegramPersonas")
                .and_then(|p| p.get(persona)),
        )
    })
}

struct FlowDeps<'a> {
    existing: Option<ChannelsExisting>,
    validate: &'a mut dyn FnMut(&str) -> GetMeResult,
    persona: &'a str,
    path: &'a Path,
    shown_path: String,
    scope: PersonaWriteScope,
    /// The flow cannot fail; the caller reports this instead of its message.
    error: Option<String>,
}

impl ChannelsDeps for FlowDeps<'_> {
    fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }
    fn existing(&self) -> Option<&ChannelsExisting> {
        self.existing.as_ref()
    }
    fn validate_token(&mut self, token: &str) -> TokenCheck {
        match (self.validate)(token) {
            GetMeResult::Ok(bot) => TokenCheck::Ok {
                username: bot.username,
                id: bot.id as f64,
            },
            GetMeResult::Err(error) => TokenCheck::Err { error },
        }
    }
    fn save(&mut self, token: &str, allowed_user_ids: &[f64]) {
        self.error =
            apply_telegram_config(self.path, token, allowed_user_ids, self.persona, self.scope)
                .err()
                .map(|e| format!("could not save {}: {e}", self.shown_path));
    }
    fn target_path(&self) -> &str {
        &self.shown_path
    }
}

pub struct RunTelegramInput<'a> {
    pub persona: Option<&'a str>,
    /// `loadConfig(persona?)`: `None` is the host layer.
    pub load_config: &'a mut dyn FnMut(Option<&str>) -> Result<Config, String>,
    pub state_path: &'a Path,
    pub prompter: &'a mut dyn Prompter,
    pub err: &'a mut dyn Write,
    pub validate_token: &'a mut dyn FnMut(&str) -> GetMeResult,
    pub service: &'a mut dyn ServiceControl,
}

/// `runTelegram`. Exit 0 for a saved, unchanged or cancelled run and for a
/// rejected token (the message says which); 1 when something could not be
/// read or written.
pub fn run_telegram(input: RunTelegramInput<'_>) -> i32 {
    let RunTelegramInput {
        persona,
        load_config,
        state_path,
        prompter,
        err,
        validate_token,
        service,
    } = input;
    let result = (|| {
        let config = load_config(None)?;
        prompter.intro("Configure the Telegram channel");
        let persona = match pick_persona(persona, "Telegram", &config, state_path, prompter)? {
            PersonaPick::Persona(persona) => persona,
            PersonaPick::Stop(message) => return Ok(message),
        };
        let layered = load_config(Some(&persona))?;
        let target =
            resolve_persona_write_target(&config.config_path, &config.personas_dir, &persona)
                .map_err(|e| e.to_string())?;
        let mut deps = FlowDeps {
            existing: existing_account(&config, &layered, &persona),
            validate: validate_token,
            persona: &persona,
            path: &target.path,
            shown_path: target.path.display().to_string(),
            scope: target.scope,
            error: None,
        };
        let message = configure_telegram(
            &persona,
            &mut PrompterQuestions {
                prompter: &mut *prompter,
            },
            &mut deps,
        );
        if let Some(e) = deps.take_error() {
            return Err(e);
        }
        maybe_prompt_restart(service, prompter);
        Ok(message)
    })();
    match result {
        Ok(message) => {
            prompter.outro(&message);
            0
        }
        Err(e) => {
            let _ = writeln!(err, "telegram: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel_setup::testing::FakePrompter;
    use crate::cli_restart::testing::FakeService;
    use crate::config::persona_config::persona_config_path;
    use crate::embedding_cli::tests::cfg;
    use crate::telegram_api::GetMeBot;
    use serde_json::json;

    const TOKEN: &str = "12345678:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1";

    fn table(path: &Path) -> toml::Table {
        std::fs::read_to_string(path).unwrap().parse().unwrap()
    }

    fn parsed(text: &str) -> toml::Table {
        text.parse().unwrap()
    }

    #[test]
    fn each_scope_writes_the_block_its_reader_looks_at() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("lena.toml");
        apply_telegram_config(
            &path,
            "222:l",
            &[7.0, 8.0],
            "lena",
            PersonaWriteScope::Persona,
        )
        .unwrap();
        assert_eq!(
            table(&path),
            parsed("[channels.telegram]\ntoken = \"222:l\"\npoll_timeout_s = 30\nallowed_user_ids = [7, 8]")
        );
        let path = t.path().join("config.toml");
        std::fs::write(
            &path,
            "default_persona = \"robbie\"\n[harnesses]\nchain = [\"claude\"]\n",
        )
        .unwrap();
        apply_telegram_config(&path, "222:l", &[], "lena", PersonaWriteScope::Global).unwrap();
        assert_eq!(
            table(&path),
            parsed("default_persona = \"robbie\"\n[harnesses]\nchain = [\"claude\"]\n[channels.telegram.personas.lena]\ntoken = \"222:l\"\npoll_timeout_s = 30\nallowed_user_ids = []")
        );
    }

    struct Ran {
        code: i32,
        err: String,
        validated: Vec<String>,
        service: Vec<&'static str>,
    }

    fn run(c: &Config, persona: Option<&str>, p: &mut FakePrompter, reject: bool) -> Ran {
        let mut err = Vec::new();
        let mut validated = Vec::new();
        let mut service = FakeService {
            active: true,
            ..Default::default()
        };
        let code = run_telegram(RunTelegramInput {
            persona,
            load_config: &mut |_| Ok(c.clone()),
            state_path: &c.personas_dir.join("state.json"),
            prompter: p,
            err: &mut err,
            validate_token: &mut |token| {
                validated.push(token.to_string());
                if reject {
                    return GetMeResult::Err("Unauthorized".into());
                }
                GetMeResult::Ok(GetMeBot {
                    username: "nova_bot".into(),
                    first_name: None,
                    id: 1,
                })
            },
            service: &mut service,
        });
        Ran {
            code,
            err: String::from_utf8(err).unwrap(),
            validated,
            service: service.calls,
        }
    }

    #[test]
    fn a_new_bot_is_validated_saved_and_followed_by_the_restart_question() {
        let t = tempfile::tempdir().unwrap();
        let c = cfg(t.path(), Value::Null);
        let mut p = FakePrompter::new(&["nova", TOKEN, "42, 99", "yes"]);
        let r = run(&c, None, &mut p, false);
        assert_eq!((r.code, r.err.as_str()), (0, ""));
        assert_eq!(r.validated, [TOKEN]);
        assert_eq!(r.service, ["rerender", "restart"]);
        assert!(p.values[0].masked);
        let saved = table(&c.config_path);
        let bot = &saved["channels"]["telegram"]["personas"]["nova"];
        assert_eq!(bot["token"].as_str(), Some(TOKEN));
        assert_eq!(
            p.outros,
            [format!(
                "channels saved to {} — bot @nova_bot",
                c.config_path.display()
            )]
        );
    }

    #[test]
    fn an_existing_persona_file_takes_the_write_and_keeps_its_token() {
        let t = tempfile::tempdir().unwrap();
        let mut c = cfg(t.path(), Value::Null);
        c.channels = json!({"telegram": {"token": "111:own", "allowedUserIds": [5]},
                            "telegramPersonas": {"nova": {"token": "222:table", "allowedUserIds": []}}});
        let path = persona_config_path(t.path(), "nova");
        std::fs::write(&path, "chattiness = true\n").unwrap();
        let mut p = FakePrompter::new(&["users", "7", "no"]);
        let r = run(&c, Some("nova"), &mut p, false);
        assert_eq!((r.code, r.service), (0, vec!["rerender"]));
        assert!(r.validated.is_empty());
        assert_eq!(p.values[0].initial.as_deref(), Some("5"));
        assert_eq!(
            table(&path),
            parsed("chattiness = true\n[channels.telegram]\ntoken = \"111:own\"\npoll_timeout_s = 30\nallowed_user_ids = [7]")
        );
        assert!(!c.config_path.exists());
        // Without an account of its own the routing table names the bot.
        c.channels["telegram"] = Value::Null;
        let existing = existing_account(&c, &c, "nova").unwrap();
        assert_eq!(existing.token, "222:table");
    }

    #[test]
    fn a_rejected_token_or_a_refused_open_allowlist_writes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let c = cfg(t.path(), Value::Null);
        let mut p = FakePrompter::new(&[TOKEN]);
        assert_eq!(run(&c, Some("nova"), &mut p, true).code, 0);
        assert_eq!(
            p.outros,
            ["channels unchanged — token rejected: Unauthorized"]
        );
        let mut p = FakePrompter::new(&[TOKEN, " ", "no"]);
        assert_eq!(run(&c, Some("nova"), &mut p, false).code, 0);
        assert_eq!(p.outros, ["channels unchanged"]);
        assert_eq!(p.confirms[0].initial, Some(false), "a danger defaults off");
        assert!(!c.config_path.exists());
    }

    #[test]
    fn a_failed_save_is_reported_and_never_offers_a_restart() {
        let t = tempfile::tempdir().unwrap();
        let mut c = cfg(t.path(), Value::Null);
        std::fs::write(t.path().join("file"), "").unwrap();
        c.config_path = t.path().join("file/config.toml");
        // Reading through a file reports "not a directory" only at the write.
        let mut p = FakePrompter::new(&[TOKEN, "7"]);
        let r = run(&c, Some("nova"), &mut p, false);
        assert_eq!(r.code, 1);
        assert!(r.err.starts_with("telegram: could not save "), "{}", r.err);
        assert!(!r.err.contains(TOKEN));
        assert!(p.outros.is_empty() && r.service.is_empty());
    }
}
