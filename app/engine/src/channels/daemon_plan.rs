//! Listener selection for the native daemon.

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
};

use serde_json::Value;

use super::daemon_supervisor::DaemonError;

use crate::{
    config::{
        self,
        harness_availability::resolve_harness_bins_for_config,
        persona_config::{migrate_persona_config, read_config_toml, MigratePersonaConfigInput},
        Config,
    },
    turn::chain::build_harness_chain,
};

pub(crate) struct DaemonPlan {
    pub default_persona: String,
    pub telegram: Vec<TelegramListener>,
    pub phantomchat: Vec<(String, PathBuf, Value)>,
    pub configs: HashMap<String, Config>,
}

pub(crate) fn prepare_daemon(mut warn: impl FnMut(String)) -> Result<DaemonPlan, DaemonError> {
    let mut host = config::load(None).map_err(|error| error.to_string())?;
    if host.channels.get("telegram").is_some() || host.channels["telegramStated"] == true {
        if let Some(persona) = crate::persona_default::heal_default_persona_if_broken(
            &host,
            &mut |message| warn(message.trim_end().into()),
            None,
        )? {
            host.default_persona = persona;
        }
    }
    host = resolve_host_harness_bins(host, &mut warn);
    let roster = DaemonRoster {
        personas_dir: &host.personas_dir,
        default_persona: &host.default_persona,
        autostart_personas: host.autostart_personas.as_deref(),
    };
    let mut phantomchat = phantomchat_listeners(&roster, &mut warn);
    let autostart = roster.autostart_personas.unwrap_or_default();
    let mut names = BTreeSet::from([host.default_persona.as_str()]);
    names.extend(autostart.iter().map(String::as_str));
    names.extend(phantomchat.iter().map(|(name, _, _)| name.as_str()));
    if let Some(legacy) = host
        .channels
        .get("telegramPersonas")
        .and_then(Value::as_object)
    {
        names.extend(legacy.keys().map(String::as_str));
    }

    match read_config_toml(&host.config_path) {
        Ok(global_toml) => {
            for &persona in &names {
                if !roster.personas_dir.join(persona).is_dir() {
                    continue;
                }
                if let Err(error) = migrate_persona_config(MigratePersonaConfigInput {
                    personas_dir: roster.personas_dir,
                    persona,
                    global_toml: &global_toml,
                    is_default: persona == roster.default_persona,
                }) {
                    warn(format!(
                        "cannot migrate config for persona '{persona}': {error}"
                    ));
                }
            }
        }
        Err(error) => warn(format!(
            "cannot read host config for persona migration: {error}"
        )),
    }

    let mut configs = HashMap::from([(host.default_persona.clone(), host.clone())]);
    for persona in names {
        if persona == roster.default_persona || !roster.personas_dir.join(persona).is_dir() {
            continue;
        }
        match config::load(Some(persona)) {
            Ok(layer) => {
                configs.insert(persona.into(), config::with_host_harness_bins(layer, &host));
            }
            Err(_) => warn(format!(
                "cannot load config for persona '{persona}'; skipping listener"
            )),
        }
    }

    let persona_accounts = autostart
        .iter()
        .filter_map(|name| {
            let channel = &configs.get(name)?.channels;
            if channel["telegramStated"] == true && channel.get("telegram").is_none() {
                warn(format!(
                    "telegram: persona '{name}' has an incomplete account"
                ));
            }
            Some((name.clone(), channel.get("telegram")?.clone()))
        })
        .collect();
    if host.channels["telegramStated"] == true && host.channels.get("telegram").is_none() {
        warn(format!(
            "telegram: persona '{}' has an incomplete account",
            host.default_persona
        ));
    }
    phantomchat.retain(|(persona, _, _)| configs.contains_key(persona));
    let mut channels = host.channels.clone();
    if let Some(legacy) = channels
        .get_mut("telegramPersonas")
        .and_then(Value::as_object_mut)
    {
        legacy.retain(|persona, _| configs.contains_key(persona));
    }
    let telegram = match telegram_listeners(&roster, &channels, &persona_accounts, &mut warn) {
        Ok(listeners) => listeners,
        Err(error) if !phantomchat.is_empty() => {
            warn(format!(
                "{error} Telegram disabled; continuing with PhantomChat."
            ));
            Vec::new()
        }
        Err(error) => return Err(DaemonError::NotConfigured(error)),
    };
    if telegram.is_empty() && phantomchat.is_empty() {
        let any_telegram = host.channels.get("telegram").is_some()
            || host.channels["telegramStated"] == true
            || host
                .channels
                .get("telegramPersonas")
                .and_then(Value::as_object)
                .is_some_and(|p| !p.is_empty());
        return Err(DaemonError::NotConfigured(
            if any_telegram {
                "no telegram listeners could be started — check the warnings above."
            } else {
                "no channels configured. Run `phantombot telegram` and/or `phantombot phantomchat` to set one up."
            }
            .into(),
        ));
    }
    guard_harnesses(&host, &configs, &telegram, &mut warn).map_err(DaemonError::NotConfigured)?;
    Ok(DaemonPlan {
        default_persona: host.default_persona.clone(),
        telegram,
        phantomchat,
        configs,
    })
}

fn resolve_host_harness_bins(host: Config, warn: &mut impl FnMut(String)) -> Config {
    let path_env = std::env::var("PATH").unwrap_or_default();
    let resolved = resolve_harness_bins_for_config(&host, &path_env);
    if let Some(message) = crate::config::harness_availability::missing_warning(&resolved.missing) {
        for line in message.lines() {
            warn(line.to_string());
        }
        warn("Phantombot will keep running; harness turns using these binaries will fail until doctor/config repairs them.".into());
    }
    let bins = resolved.bins.into_iter().map(|(id, bin)| (id, Some(bin)));
    if let Err(error) = crate::state::save_harness_bins(&bins.collect()) {
        // Only a cache for the next start: the paths are already in `config`.
        warn(format!("could not save the harness paths: {error}"));
    }
    resolved.config
}

/// Startup harness guards from `runRun`: refuse to boot with an empty global
/// chain, and refuse a Telegram listener whose own chain resolves to nothing.
fn guard_harnesses(
    host: &Config,
    configs: &HashMap<String, Config>,
    telegram: &[TelegramListener],
    warn: &mut impl FnMut(String),
) -> Result<(), String> {
    let mut sink = Vec::new();
    if build_harness_chain(host, &mut sink, None).is_empty() {
        for line in String::from_utf8_lossy(&sink).lines() {
            warn(line.to_string());
        }
        return Err(
            "no harnesses configured. Run `phantombot harness` to pick at least one.".into(),
        );
    }
    for line in String::from_utf8_lossy(&sink).lines() {
        warn(line.to_string());
    }
    for listener in telegram {
        let Some(config) = configs.get(&listener.persona) else {
            continue;
        };
        sink.clear();
        if build_harness_chain(config, &mut sink, Some(&listener.persona)).is_empty() {
            return Err(format!(
                "telegram persona '{}' has no usable harnesses. Fix its harness override or remove the override to use the global chain.",
                listener.persona
            ));
        }
        for line in String::from_utf8_lossy(&sink).lines() {
            warn(line.to_string());
        }
    }
    Ok(())
}

pub(crate) struct DaemonRoster<'a> {
    pub personas_dir: &'a Path,
    pub default_persona: &'a str,
    pub autostart_personas: Option<&'a [String]>,
}

pub(crate) struct TelegramListener {
    pub persona: String,
    pub account: Value,
    pub source: String,
}

pub(crate) fn telegram_listeners(
    roster: &DaemonRoster<'_>,
    channels: &Value,
    persona_accounts: &HashMap<String, Value>,
    mut warn: impl FnMut(String),
) -> Result<Vec<TelegramListener>, String> {
    let mut listeners = Vec::new();
    let mut add = |persona: &str, account: Option<&Value>, source: String| {
        if let Some(account) = account {
            if roster.personas_dir.join(persona).is_dir() {
                listeners.push(TelegramListener {
                    persona: persona.into(),
                    account: account.clone(),
                    source,
                });
            } else {
                warn(format!(
                    "telegram: persona '{persona}' has no agent directory; skipping {source}"
                ));
            }
        }
    };
    add(
        roster.default_persona,
        channels.get("telegram"),
        "default".into(),
    );
    for persona in roster.autostart_personas.unwrap_or_default().iter() {
        if persona != roster.default_persona {
            add(
                persona,
                persona_accounts.get(persona),
                format!("autostart.{persona}"),
            );
        }
    }
    if let Some(legacy) = channels.get("telegramPersonas").and_then(Value::as_object) {
        for (persona, account) in legacy {
            // Migration copies the legacy account into the persona's config.
            let has_local_account = persona != roster.default_persona
                && roster
                    .autostart_personas
                    .is_some_and(|names| names.contains(persona))
                && persona_accounts.contains_key(persona);
            if !has_local_account {
                add(persona, Some(account), format!("personas.{persona}"));
            }
        }
    }
    let mut token_owners = HashMap::new();
    for listener in &listeners {
        let Some(token) = listener.account.get("token").and_then(Value::as_str) else {
            return Err(format!("telegram: missing token for '{}'", listener.source));
        };
        if let Some(previous) = token_owners.insert(token, &listener.source) {
            return Err(format!(
                "telegram: token reused by '{previous}' and '{}'. Each persona needs its own bot (create a fresh one via @BotFather).",
                listener.source
            ));
        }
    }
    Ok(listeners)
}

pub(crate) fn phantomchat_listeners(
    roster: &DaemonRoster<'_>,
    mut warn: impl FnMut(String),
) -> Vec<(String, PathBuf, Value)> {
    let Ok(entries) = std::fs::read_dir(roster.personas_dir) else {
        return Vec::new();
    };
    let mut listeners = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(persona) = entry.file_name().into_string() else {
            continue;
        };
        let dir = entry.path();
        match super::phantomchat::read_channel_config(&dir) {
            Ok(Some(channel)) if super::phantomchat::channel_keys(&dir, &channel).is_some() => {
                if roster.autostart_personas.is_some_and(|names| {
                    persona != roster.default_persona && !names.contains(&persona)
                }) {
                    warn(format!("phantomchat: persona '{persona}' is configured but outside the autostart roster"));
                } else {
                    listeners.push((persona, dir, channel));
                }
            }
            Ok(Some(_)) => warn(format!(
                "phantomchat: persona '{persona}' has no usable channel identity"
            )),
            Ok(None) => {}
            Err(error) => warn(format!(
                "phantomchat: cannot read channel config for '{persona}': {error:?}"
            )),
        }
    }
    listeners
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn startup_loads_each_channel_personas_effective_config() {
        use crate::engine_scope::{run_in_engine_scope, EngineScope};

        let root = tempfile::tempdir().unwrap();
        let config_home = root.path().join("config");
        let data_home = root.path().join("data");
        let host_dir = config_home.join("phantombot");
        let personas = data_home.join("phantombot/personas");
        let other_dir = personas.join("other");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::create_dir_all(personas.join("main")).unwrap();
        std::fs::write(personas.join("main/IDENTITY.md"), "").unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        let host_toml = r#"
default_persona = "main"
autostart_personas = ["other"]
[harnesses.claude]
model = "host-model"
bin = "/bin/sh"
[channels.telegram]
token = "host-bot"
[channels.telegram.personas.other]
token = "other-bot"
"#;
        std::fs::write(host_dir.join("config.toml"), host_toml).unwrap();
        std::fs::write(
            other_dir.join("config.toml"),
            "[harnesses.claude]\nmodel = \"other-model\"\n",
        )
        .unwrap();
        let keys = nostr::Keys::generate();
        std::fs::write(
            other_dir.join("phantomchat.json"),
            json!({ "nsec": keys.secret_key().to_secret_hex() }).to_string(),
        )
        .unwrap();

        let scope = EngineScope {
            config_home: config_home.display().to_string(),
            data_home: data_home.display().to_string(),
            state_home: root.path().join("state").display().to_string(),
            log_sink: None,
            persona: None,
        };
        let plan = run_in_engine_scope(scope, || prepare_daemon(|_| {})).unwrap();
        assert_eq!(plan.telegram.len(), 2);
        assert_eq!(plan.telegram[1].account["token"], "other-bot");
        assert_eq!(plan.phantomchat[0].0, "other");
        assert_eq!(plan.configs["other"].harnesses.claude.model, "other-model");
        assert_eq!(plan.configs["main"].harnesses.claude.model, "host-model");
        let state = std::fs::read_to_string(data_home.join("phantombot/state.json")).unwrap();
        assert!(state.contains(r#""claude": "/bin/sh""#), "{state}");
        let migrated = std::fs::read_to_string(other_dir.join("config.toml")).unwrap();
        assert!(migrated.contains("other-bot"));
        assert_eq!(
            std::fs::read_to_string(host_dir.join("config.toml")).unwrap(),
            host_toml
        );
    }

    #[test]
    fn startup_heals_default_before_planning_both_channels() {
        use crate::engine_scope::{run_in_engine_scope, EngineScope};

        let root = tempfile::tempdir().unwrap();
        let config_home = root.path().join("config");
        let data_home = root.path().join("data");
        let host_dir = config_home.join("phantombot");
        let active_dir = data_home.join("phantombot/personas/active");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::create_dir_all(&active_dir).unwrap();
        std::fs::write(active_dir.join("IDENTITY.md"), "").unwrap();
        std::fs::write(
            host_dir.join("config.toml"),
            "default_persona = \"missing\"\nautostart_personas = []\n[channels.telegram]\ntoken = \"test-bot\"\n",
        )
        .unwrap();
        let keys = nostr::Keys::generate();
        std::fs::write(
            active_dir.join("phantomchat.json"),
            json!({ "nsec": keys.secret_key().to_secret_hex() }).to_string(),
        )
        .unwrap();
        let scope = EngineScope {
            config_home: config_home.display().to_string(),
            data_home: data_home.display().to_string(),
            state_home: root.path().join("state").display().to_string(),
            log_sink: None,
            persona: None,
        };
        run_in_engine_scope(scope, || {
            let plan = prepare_daemon(|_| {}).unwrap();
            assert_eq!(plan.telegram[0].persona, "active");
            assert_eq!(plan.phantomchat[0].0, "active");
            assert_eq!(
                crate::state::load_state()
                    .unwrap()
                    .default_persona
                    .as_deref(),
                Some("active")
            );
        });
    }

    #[test]
    fn copied_legacy_account_is_skipped_but_default_alias_is_checked() {
        let root = tempfile::tempdir().unwrap();
        for name in ["main", "other"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        let roster = DaemonRoster {
            personas_dir: root.path(),
            default_persona: "main",
            autostart_personas: Some(&["other".into()]),
        };
        let mut channels = json!({
            "telegram": { "token": "first" },
            "telegramPersonas": { "other": { "token": "second" } },
        });
        let accounts = HashMap::from([("other".into(), json!({ "token": "second" }))]);
        let listeners = telegram_listeners(&roster, &channels, &accounts, |_| {}).unwrap();
        assert_eq!(
            listeners
                .iter()
                .map(|l| l.persona.as_str())
                .collect::<Vec<_>>(),
            ["main", "other"]
        );
        channels["telegramPersonas"]["main"] = json!({ "token": "first" });
        let error = telegram_listeners(&roster, &channels, &accounts, |_| {})
            .err()
            .unwrap();
        assert!(error.contains("'default' and 'personas.main'"));
        assert!(!error.contains("first"));
    }

    #[test]
    fn phantomchat_empty_roster_keeps_default_and_absent_roster_keeps_all() {
        let root = tempfile::tempdir().unwrap();
        for name in ["main", "other"] {
            let dir = root.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            let keys = nostr::Keys::generate();
            std::fs::write(
                dir.join("phantomchat.json"),
                json!({ "nsec": keys.secret_key().to_secret_hex() }).to_string(),
            )
            .unwrap();
        }
        let mut roster = DaemonRoster {
            personas_dir: root.path(),
            default_persona: "main",
            autostart_personas: Some(&[]),
        };
        let mut warnings = Vec::new();
        let listeners = phantomchat_listeners(&roster, |warn| warnings.push(warn));
        assert_eq!(listeners.len(), 1);
        assert_eq!(listeners[0].0, "main");
        assert_eq!(warnings.len(), 1);
        roster.autostart_personas = None;
        assert_eq!(phantomchat_listeners(&roster, |_| {}).len(), 2);
    }
}
