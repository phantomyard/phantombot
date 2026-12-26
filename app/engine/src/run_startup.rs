//! What `phantombot run` does once it holds the run lock and before it starts
//! a listener (`src/cli/run.ts`, R7, #861 item 12): update leftovers, the
//! post-restart confirmation, harness cooldowns and alerts, the startup
//! banner, and the host repairs a daemon start triggers.
//!
//! The daemon supervisor (item 6) plans the listeners, takes the lock and
//! calls [`after_lock`] with what it planned. No step here can keep the daemon
//! from starting: a failure is logged and the next step runs.
//!
//! Recorded divergence: the checks TypeScript leaves un-awaited (maintenance
//! heal, doctor, the routing extension) share one background thread, in that
//! order, instead of interleaving on the event loop.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::acp_auto_install::{
    known_editors, reconcile_editor_connectors, EditorConnectorAction, EditorConnectorResult,
    ProposedApiStatus,
};
use crate::autostart_reconcile::{
    reconcile_autostart, AutostartIo, AutostartMode, DefaultPersonaSource, ReconcileOptions,
};
use crate::config::native_key_copy::copy_native_keys_for_served_personas;
use crate::config::pi_extension_provision::{
    ensure_routing_extension, host_desired_routing, roster_layers, ProvisionAction,
};
use crate::config::Config;
use crate::doctor_cli::{ask_key_live, embeddings_report, run_doctor, RunDoctorInput};
use crate::maintenance_heal::{
    current_binary_path, heal_maintenance_units, served_personas, HealPlatform,
    MaintenanceHealSource,
};
use crate::notify::{run_notify, RunNotifyInput};
use crate::services::autostart_boot::{probe_boot_state, BootStatePaths};
use crate::services::task_scheduler::{
    current_persona_name, migrate_boot_schema_if_needed, MigrateBootSchemaOptions,
    ProcessSchtasksRunner,
};
use crate::state::State;
use crate::telegram_send::{HttpTelegramSender, ReqwestTelegramHttp};
use crate::turn::alert::global_alerter;
use crate::turn::cooldown::CooldownStore;
use crate::turn::cooldown_persist::{
    cooldown_path, file_cooldown_persistence, load_cooldown_state,
};
use crate::turn::nightly_trigger::{
    detect_nightly_host_env, spawn_nightly_sweep, NightlyTriggerReason,
};
use crate::update::binary::cleanup_stale_update_artifacts;
use crate::update::notify::{
    notify_post_restart_if_pending, NotifyPostRestartInput, PostRestartStatus,
    PostRestartTelegramDeps,
};
use crate::{js, log, persona_default, state, version};

/// One planned Telegram listener.
#[derive(Debug, Clone, PartialEq)]
pub struct TelegramListener {
    pub persona: String,
    /// "default", "autostart.<name>" or "personas.<name>".
    pub source: String,
    /// The resolved account: `token`, `pollTimeoutS`, `allowedUserIds`.
    pub account: Value,
}

/// What this process is about to start.
#[derive(Debug, Clone, Default)]
pub struct Roster {
    pub telegram: Vec<TelegramListener>,
    pub phantomchat: Vec<String>,
    /// Resolved configs of the non-default personas.
    pub persona_configs: Vec<(String, Config)>,
}

impl Roster {
    /// The bot that speaks for the daemon: the default persona's, else the
    /// first one. `None` on a PhantomChat-only host.
    fn admin(&self) -> Option<&TelegramListener> {
        self.telegram
            .iter()
            .find(|l| l.source == "default")
            .or_else(|| self.telegram.first())
    }

    /// Who host-level alerts and the startup doctor run as.
    pub fn alert_persona(&self, default_persona: &str) -> String {
        self.admin()
            .map(|l| l.persona.clone())
            .or_else(|| self.phantomchat.first().cloned())
            .unwrap_or_else(|| default_persona.to_string())
    }
}

/// The host side effects, in call order. [`RealHost`] is production.
pub trait StartupHost {
    /// Whether this process is the installed binary. Development and test
    /// runs must not touch the host's update files, vaults, state or editors.
    fn installed(&self) -> bool;
    fn cleanup_update_artifacts(&mut self);
    fn migrate_boot_schema(&mut self);
    fn notify_post_restart(&mut self, config: &Config, admin_account: &Value);
    fn restore_cooldowns(&mut self);
    fn configure_alerts(&mut self, config: &Config, persona: &str);
    fn reconcile_autostart(&mut self, config: &mut Config);
    /// Maintenance heal, doctor and (installed only) the routing extension.
    /// Must return without waiting for them.
    fn background_checks(&mut self, config: &Config, roster: &Roster, persona: &str);
    fn spawn_nightly(&mut self, persona: &str);
    fn copy_native_keys(&mut self, config: &Config, served: &[String]);
    fn prune_harness_bins(&mut self, config: &Config);
    fn reconcile_editors(&mut self);
}

/// Run every startup step against the real host.
pub fn after_lock(config: &mut Config, roster: &Roster, out: &mut dyn Write) {
    after_lock_with(config, roster, out, &mut RealHost)
}

pub fn after_lock_with(
    config: &mut Config,
    roster: &Roster,
    out: &mut dyn Write,
    host: &mut dyn StartupHost,
) {
    let installed = host.installed();
    if installed {
        host.cleanup_update_artifacts();
        host.migrate_boot_schema();
    }
    if let Some(admin) = roster.admin() {
        host.notify_post_restart(config, &admin.account);
    }
    let alert_persona = roster.alert_persona(&config.default_persona);
    host.restore_cooldowns();
    host.configure_alerts(config, &alert_persona);

    let _ = out.write_all(banner(config, roster).as_bytes());
    let _ = out.flush();

    // Before anything that fans out over the served personas: a stale entry
    // would otherwise cost work on every start.
    host.reconcile_autostart(config);
    host.background_checks(config, roster, &alert_persona);

    let served = served(config);
    for persona in &served {
        // A stale autostart entry has no directory; its sweep would only fail.
        if *persona == alert_persona || config.personas_dir.join(persona).exists() {
            host.spawn_nightly(persona);
        }
    }
    if installed {
        host.copy_native_keys(config, &served);
        host.prune_harness_bins(config);
        host.reconcile_editors();
    }
}

fn served(config: &Config) -> Vec<String> {
    served_personas(
        &config.default_persona,
        config.autostart_personas.as_deref().unwrap_or(&[]),
    )
}

/// The lines `run` prints when it starts.
fn banner(config: &Config, roster: &Roster) -> String {
    let mut s = format!(
        "phantombot — {} telegram listener(s), {} phantomchat persona(s), harnesses {}\n",
        roster.telegram.len(),
        roster.phantomchat.len(),
        config.harnesses.chain.join(" → ")
    );
    for l in &roster.telegram {
        let users: Vec<String> = l
            .account
            .get("allowedUserIds")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().map(|id| js::to_string(Some(id))).collect())
            .unwrap_or_default();
        s.push_str(&format!(
            "  [{}] persona '{}', long-poll {}s, allowed users: {}\n",
            l.source,
            l.persona,
            js::to_string(l.account.get("pollTimeoutS")),
            if users.is_empty() {
                "ANY (no allowlist)".to_string()
            } else {
                users.join(",")
            }
        ));
    }
    if !embeddings_report(&config.embeddings).semantic_search {
        s.push_str(
            "  memory: semantic (vector) search OFF — OKF field-weighted BM25 + link-graph expansion active. Optional: run `phantombot embedding` to add semantic embeddings.\n",
        );
        s.push_str(
            "  security: threat screening ACTIVE (runs on your primary harness). Embedding configuration is independent of screening.\n",
        );
    }
    s.push_str("Ctrl-C to stop.\n");
    s
}

/// `harness_bins` rows for pi ids no chain uses any more. A stale row made
/// instance resolution fall back to a binary that has been uninstalled.
fn stale_pi_bins(state: &State, config: &Config) -> Vec<String> {
    let used = |id: &str| {
        config.harnesses.chain.iter().any(|c| c == id)
            || config
                .harnesses
                .personas
                .iter()
                .flatten()
                .any(|(_, chain)| chain.iter().any(|c| c == id))
    };
    state
        .harness_bins
        .iter()
        .flatten()
        .map(|(id, _)| id)
        .filter(|id| (*id == "pi" || id.starts_with("pi-")) && !used(id))
        .cloned()
        .collect()
}

fn prune_harness_bins_in(path: &Path, config: &Config) -> Result<Vec<String>, String> {
    let mut state = state::load_state_in(path)?;
    let stale = stale_pi_bins(&state, config);
    if !stale.is_empty() {
        if let Some(bins) = state.harness_bins.as_mut() {
            bins.retain(|id, _| !stale.contains(id));
        }
        state::save_state_in(path, &state)?;
    }
    Ok(stale)
}

fn log_editor(r: &EditorConnectorResult) {
    let editor = ("editor", json!(r.editor));
    match r.action {
        EditorConnectorAction::Registered | EditorConnectorAction::Updated => log::info(
            "run: registered phantombot as ACP agent",
            &[
                editor.clone(),
                ("action", json!(r.action.as_str())),
                ("settings", json!(r.settings_path)),
            ],
        ),
        EditorConnectorAction::Error => log::warn(
            "run: editor connector registration failed",
            &[editor.clone(), ("error", json!(r.error))],
        ),
        _ => {}
    }
    // A separate outcome: an extension can be current and still degraded.
    match r.proposed_api {
        Some(ProposedApiStatus::Enabled) => log::info(
            "run: enabled VS Code proposed APIs",
            &[editor, ("note", json!("restart VS Code to activate"))],
        ),
        Some(ProposedApiStatus::Error) => log::warn(
            "run: could not enable VS Code proposed APIs",
            &[editor, ("error", json!(r.proposed_api_error))],
        ),
        _ => {}
    }
}

/// `autostartReconcile.ts`'s file and service-manager access.
pub struct HostAutostartIo;

impl AutostartIo for HostAutostartIo {
    fn list_persona_dirs(&self, config: &Config) -> Vec<String> {
        persona_default::list_persona_dirs(config)
    }
    fn default_persona_provenance(&self, config: &Config) -> DefaultPersonaSource {
        // An unreadable state.json means nobody can tell who chose the
        // default; `Env` is the answer that leaves it alone.
        persona_default::default_persona_provenance(config)
            .map(DefaultPersonaSource::parse)
            .unwrap_or(DefaultPersonaSource::Env)
    }
    fn probe_boot(&self, persona: &str) -> Option<bool> {
        Some(probe_boot_state(persona, &mut BootStatePaths::default()))
    }
    fn heal_default_persona(&mut self, config: &mut Config) -> Option<String> {
        let preferred = persona_default::config_layer_default_persona(config);
        persona_default::heal_default_persona_if_broken(config, &mut |_| {}, preferred.as_deref())
            .unwrap_or_else(|e| {
                log::warn(
                    "autostart reconcile: default_persona heal failed",
                    &[("error", json!(e))],
                );
                None
            })
    }
    fn write_autostart_personas(
        &mut self,
        config: &mut Config,
        picked: &[String],
    ) -> Result<(), String> {
        persona_default::write_autostart_personas(config, picked).map(|_| ())
    }
    fn write_autostart_mode(
        &mut self,
        config: &mut Config,
        persona: &str,
        mode: Option<AutostartMode>,
    ) -> Result<(), String> {
        persona_default::write_autostart_mode(config, persona, mode.map(|m| m.as_str()))
    }
}

struct TelegramSend(ReqwestTelegramHttp);

impl PostRestartTelegramDeps for TelegramSend {
    fn send_telegram(&mut self, token: &str, chat_id: &str, message: &str) -> Result<(), String> {
        HttpTelegramSender {
            token: token.to_string(),
            http: &self.0,
        }
        .send_message(chat_id, message)
    }
}

/// Production wiring.
pub struct RealHost;

impl StartupHost for RealHost {
    fn installed(&self) -> bool {
        crate::binary_identity::is_current_phantombot_binary()
    }

    fn cleanup_update_artifacts(&mut self) {
        let platform = if cfg!(windows) { "win32" } else { "posix" };
        let removed = cleanup_stale_update_artifacts(Path::new(&current_binary_path()), platform);
        if !removed.is_empty() {
            log::info(
                "run: removed stale self-update artifacts",
                &[("removed", json!(removed))],
            );
        }
    }

    fn migrate_boot_schema(&mut self) {
        if !cfg!(windows) {
            return;
        }
        let persona = match current_persona_name() {
            Ok(p) => p,
            Err(e) => return log::warn("run: boot-schema reconcile threw", &[("error", json!(e))]),
        };
        let mut password = || crate::install::default_read_vault_windows_password(&persona);
        let result = migrate_boot_schema_if_needed(MigrateBootSchemaOptions {
            bin_path: current_binary_path(),
            persona: Some(persona.clone()),
            sid: None,
            xml_dir: None,
            schtasks: &mut ProcessSchtasksRunner,
            out: &mut |_| {},
            err: &mut |_| {},
            read_windows_password: Some(&mut password),
        });
        if result.migrated {
            log::info(
                "run: migrated Windows boot schema",
                &[("from", json!(result.from)), ("to", json!(result.to))],
            );
        }
    }

    fn notify_post_restart(&mut self, config: &Config, admin_account: &Value) {
        let r = notify_post_restart_if_pending(
            &NotifyPostRestartInput {
                config,
                current_version: version::VERSION,
                pending_path: None,
                admin_account: Some(admin_account),
            },
            &mut TelegramSend(ReqwestTelegramHttp),
        );
        if matches!(
            r.status,
            PostRestartStatus::SuccessNotified | PostRestartStatus::FailureNotified
        ) {
            log::info(
                "run: post-restart notify",
                &[
                    ("status", json!(r.status.as_str())),
                    ("targetTag", json!(r.marker.as_ref().map(|m| &m.target_tag))),
                    (
                        "previousVersion",
                        json!(r.marker.as_ref().map(|m| &m.previous_version)),
                    ),
                    ("currentVersion", json!(version::VERSION)),
                ],
            );
        }
    }

    fn restore_cooldowns(&mut self) {
        let path = cooldown_path();
        CooldownStore::default_store().hydrate(
            &load_cooldown_state(&path),
            Some(file_cooldown_persistence(path)),
        );
    }

    fn configure_alerts(&mut self, config: &Config, persona: &str) {
        let config = config.clone();
        let fallback = persona.to_string();
        // Through `notify`, not a transport of our own: it reaches every
        // channel and records the alert in the conversation, so an owner who
        // asks "why did that fire?" is asking about a turn we can see.
        let send = move |message: &str, persona: Option<&str>| {
            run_notify(
                RunNotifyInput {
                    config: Some(&config),
                    message: Some(message.to_string()),
                    persona: Some(persona.unwrap_or(&fallback).to_string()),
                    ..Default::default()
                },
                &mut std::io::stdout(),
                &mut std::io::stderr(),
            );
        };
        let host = crate::tasks::format::hostname().or_else(|| std::env::var("COMPUTERNAME").ok());
        global_alerter().configure(Arc::new(send), host.as_deref());
    }

    fn reconcile_autostart(&mut self, config: &mut Config) {
        reconcile_autostart(config, &ReconcileOptions::default(), &mut HostAutostartIo);
    }

    fn background_checks(&mut self, config: &Config, roster: &Roster, persona: &str) {
        let config = config.clone();
        let mut persona_configs = roster.persona_configs.clone();
        let persona = persona.to_string();
        let installed = self.installed();
        std::thread::spawn(move || {
            heal_maintenance_units(
                HealPlatform::current(),
                &current_binary_path(),
                &served(&config),
                Some(&persona),
                MaintenanceHealSource::Start,
            );

            // Doctor's extension roster walks default-first, so it needs the
            // default's layer even when it runs as another persona (#567).
            persona_configs.retain(|(name, _)| *name != config.default_persona);
            persona_configs.push((config.default_persona.clone(), config.clone()));
            let load = |p: Option<&str>| crate::config::load(p).map_err(|e| e.to_string());
            let mut ask = ask_key_live;
            let mut input = RunDoctorInput::new(&load, &mut ask);
            input.config = Some(config.clone());
            input.persona = Some(&persona);
            input.persona_configs = persona_configs;
            let code = run_doctor(input, &mut std::io::stdout(), &mut std::io::stderr());
            if code != 0 {
                log::info(
                    "run: startup doctor flagged an issue",
                    &[("code", json!(code))],
                );
            }

            if installed {
                let layers = roster_layers(&config, |name| {
                    crate::config::load_for_persona(name)
                        .ok()
                        .map(|c| c.harnesses)
                });
                let r = ensure_routing_extension(host_desired_routing(&layers).as_ref(), None);
                if r.action != ProvisionAction::Unchanged {
                    log::info(
                        "run: provisioned pi capability-routing extension",
                        &[
                            ("action", json!(r.action.as_str())),
                            ("dir", json!(r.dir.to_string_lossy())),
                        ],
                    );
                }
            }
        });
    }

    fn spawn_nightly(&mut self, persona: &str) {
        spawn_nightly_sweep(
            persona,
            NightlyTriggerReason::Startup,
            &detect_nightly_host_env(),
        );
    }

    fn copy_native_keys(&mut self, config: &Config, served: &[String]) {
        for audit in copy_native_keys_for_served_personas(
            &config.harnesses,
            served,
            &config.personas_dir,
            None,
        ) {
            for copy in &audit.result.copied {
                log::info(
                    "run: copied native harness key into the vault",
                    &[
                        ("persona", json!(audit.persona)),
                        ("harness", json!(copy.id)),
                        ("secret", json!(copy.secret_name)),
                        ("source", json!(copy.from.as_str())),
                    ],
                );
            }
        }
    }

    fn prune_harness_bins(&mut self, config: &Config) {
        match prune_harness_bins_in(&state::state_path(), config) {
            Ok(removed) if removed.is_empty() => {}
            Ok(removed) => log::info(
                "run: pruned stale pi harness_bins",
                &[("removed", json!(removed))],
            ),
            Err(e) => log::warn("run: harness_bins prune failed", &[("error", json!(e))]),
        }
    }

    fn reconcile_editors(&mut self) {
        for r in
            reconcile_editor_connectors(&current_binary_path(), true, &known_editors(), None, None)
        {
            log_editor(&r);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn config(dir: &Path, default: &str, autostart: &[&str]) -> Config {
        std::fs::create_dir_all(dir.join("personas")).unwrap();
        let mut c = crate::notify::tests::bare_config();
        c.default_persona = default.into();
        c.autostart_personas = Some(autostart.iter().map(|s| s.to_string()).collect());
        c.personas_dir = dir.join("personas");
        c.config_path = dir.join("config.toml");
        c.harnesses.chain = vec!["claude".into(), "codex".into()];
        c
    }

    fn listener(persona: &str, source: &str, users: Value) -> TelegramListener {
        TelegramListener {
            persona: persona.into(),
            source: source.into(),
            account: json!({"token": format!("t-{persona}"), "pollTimeoutS": 30, "allowedUserIds": users}),
        }
    }

    #[derive(Default)]
    struct Fake {
        installed: bool,
        calls: Vec<String>,
        /// What the reconcile prunes `autostart_personas` to.
        prune_to: Option<Vec<String>>,
    }

    impl StartupHost for Fake {
        fn installed(&self) -> bool {
            self.installed
        }
        fn cleanup_update_artifacts(&mut self) {
            self.calls.push("cleanup".into());
        }
        fn migrate_boot_schema(&mut self) {
            self.calls.push("boot-schema".into());
        }
        fn notify_post_restart(&mut self, _: &Config, account: &Value) {
            self.calls
                .push(format!("notify {}", account["token"].as_str().unwrap()));
        }
        fn restore_cooldowns(&mut self) {
            self.calls.push("cooldowns".into());
        }
        fn configure_alerts(&mut self, _: &Config, persona: &str) {
            self.calls.push(format!("alerts {persona}"));
        }
        fn reconcile_autostart(&mut self, config: &mut Config) {
            self.calls.push("reconcile".into());
            if let Some(to) = self.prune_to.take() {
                config.autostart_personas = Some(to);
            }
        }
        fn background_checks(&mut self, _: &Config, _: &Roster, persona: &str) {
            self.calls.push(format!("checks {persona}"));
        }
        fn spawn_nightly(&mut self, persona: &str) {
            self.calls.push(format!("nightly {persona}"));
        }
        fn copy_native_keys(&mut self, _: &Config, served: &[String]) {
            self.calls.push(format!("keys {}", served.join(",")));
        }
        fn prune_harness_bins(&mut self, _: &Config) {
            self.calls.push("prune".into());
        }
        fn reconcile_editors(&mut self) {
            self.calls.push("editors".into());
        }
    }

    #[test]
    fn an_installed_daemon_runs_every_step_in_order_as_the_default_bot() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = config(tmp.path(), "robbie", &["lena", "ghost"]);
        std::fs::create_dir_all(c.personas_dir.join("lena")).unwrap();
        let roster = Roster {
            telegram: vec![
                listener("lena", "autostart.lena", json!([1])),
                listener("robbie", "default", json!([1])),
            ],
            phantomchat: vec!["lena".into()],
            persona_configs: Vec::new(),
        };
        let mut host = Fake {
            installed: true,
            ..Default::default()
        };
        after_lock_with(&mut c, &roster, &mut Vec::new(), &mut host);
        assert_eq!(
            host.calls,
            [
                "cleanup",
                "boot-schema",
                "notify t-robbie",
                "cooldowns",
                "alerts robbie",
                "reconcile",
                "checks robbie",
                // robbie has no dir here but is the alert persona; ghost is skipped.
                "nightly robbie",
                "nightly lena",
                "keys robbie,lena,ghost",
                "prune",
                "editors",
            ]
        );
    }

    #[test]
    fn a_development_run_leaves_the_host_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = config(tmp.path(), "robbie", &[]);
        let roster = Roster {
            phantomchat: vec!["lena".into()],
            ..Default::default()
        };
        let mut host = Fake::default();
        after_lock_with(&mut c, &roster, &mut Vec::new(), &mut host);
        // No bot: no Telegram confirmation, and PhantomChat's persona speaks.
        assert_eq!(
            host.calls,
            ["cooldowns", "alerts lena", "reconcile", "checks lena"]
        );
    }

    #[test]
    fn nightly_fans_out_over_the_reconciled_roster() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = config(tmp.path(), "robbie", &["lena", "kai"]);
        for p in ["robbie", "lena", "kai"] {
            std::fs::create_dir_all(c.personas_dir.join(p)).unwrap();
        }
        let mut host = Fake {
            prune_to: Some(vec!["kai".into()]),
            ..Default::default()
        };
        after_lock_with(&mut c, &Roster::default(), &mut Vec::new(), &mut host);
        assert!(host.calls.contains(&"nightly kai".to_string()));
        assert!(!host.calls.contains(&"nightly lena".to_string()));
    }

    #[test]
    fn the_alert_persona_falls_back_from_bot_to_phantomchat_to_default() {
        let mut r = Roster::default();
        assert_eq!(r.alert_persona("robbie"), "robbie");
        r.phantomchat = vec!["lena".into()];
        assert_eq!(r.alert_persona("robbie"), "lena");
        r.telegram = vec![listener("kai", "personas.kai", json!([]))];
        assert_eq!(r.alert_persona("robbie"), "kai");
    }

    #[test]
    fn the_banner_lists_the_bots_and_says_when_semantic_search_is_off() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = config(tmp.path(), "robbie", &[]);
        let roster = Roster {
            telegram: vec![
                listener("robbie", "default", json!([42, 7])),
                listener("kai", "personas.kai", json!([])),
            ],
            phantomchat: vec!["lena".into()],
            persona_configs: Vec::new(),
        };
        let text = banner(&c, &roster);
        assert!(text.starts_with(
            "phantombot — 2 telegram listener(s), 1 phantomchat persona(s), harnesses claude → codex\n  [default] persona 'robbie', long-poll 30s, allowed users: 42,7\n  [personas.kai] persona 'kai', long-poll 30s, allowed users: ANY (no allowlist)\n  memory: semantic (vector) search OFF"
        ), "{text}");
        assert!(text.ends_with("Ctrl-C to stop.\n"));
        c.embeddings = json!({"provider": "gemini", "gemini": {"apiKey": "k"}});
        assert!(!banner(&c, &roster).contains("semantic"));
    }

    #[test]
    fn pruning_drops_only_unused_pi_rows_and_keeps_the_rest_of_state() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = config(tmp.path(), "robbie", &[]);
        c.harnesses.chain = vec!["pi-primary".into(), "claude".into()];
        let path = tmp.path().join("state.json");
        std::fs::write(
            &path,
            r#"{"default_persona":"robbie","harness_bins":{"pi":"/old/pi","pi-primary":"/b/pi","pi-fallback":"/old/pi","picoder":"/p","claude":"/c"},"kept":1}"#,
        )
        .unwrap();
        assert_eq!(
            prune_harness_bins_in(&path, &c).unwrap(),
            ["pi", "pi-fallback"]
        );
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            after["harness_bins"],
            json!({"pi-primary": "/b/pi", "picoder": "/p", "claude": "/c"})
        );
        assert_eq!(after["kept"], json!(1));
        assert!(prune_harness_bins_in(&path, &c).unwrap().is_empty());
    }

    #[test]
    fn a_persona_chain_keeps_its_pi_row() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = config(tmp.path(), "robbie", &[]);
        c.harnesses.personas = Some(BTreeMap::from([(
            "lena".to_string(),
            vec!["pi-fallback".to_string()],
        )]));
        let s = State {
            harness_bins: Some(BTreeMap::from([("pi-fallback".into(), "/b".into())])),
            ..Default::default()
        };
        assert!(stale_pi_bins(&s, &c).is_empty());
    }

    #[test]
    fn the_autostart_reconcile_prunes_a_deleted_persona_from_config_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = config(tmp.path(), "robbie", &["lena", "ghost"]);
        for p in ["robbie", "lena"] {
            let d = c.personas_dir.join(p);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("BOOT.md"), "x").unwrap();
        }
        std::fs::write(
            &c.config_path,
            "default_persona = \"robbie\"\nautostart_personas = [\"lena\", \"ghost\"]\n",
        )
        .unwrap();
        reconcile_autostart(&mut c, &ReconcileOptions::default(), &mut HostAutostartIo);
        assert_eq!(c.autostart_personas, Some(vec!["lena".to_string()]));
        let toml = std::fs::read_to_string(&c.config_path).unwrap();
        assert!(toml.contains("lena") && !toml.contains("ghost"), "{toml}");
    }
}
