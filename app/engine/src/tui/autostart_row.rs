//! The live Configure → Autostart row (`changeAutostart` in
//! `src/tui/App.tsx`), R8b.
//!
//! Configure → Autostart asks the selector ([`super::app_settings::autostart_prompt`]:
//! the default phantom picks Off / Login / Boot, a sibling On / Off) and then
//! writes the choice through [`super::actions::apply_autostart_choice`]. Boot
//! needs platform privileges, so its flow runs the platform setup FIRST and
//! writes nothing until it succeeds:
//!
//!   - Linux: linger (enable-only — passwordless sudo when it answers, a
//!     masked, use-once sudo password otherwise) and then the daemon unit —
//!     no sudo for the unit.
//!   - Windows: the account password (validated, stored in the persona's vault
//!     for task re-registration) and the task set re-registered in password
//!     mode.
//!   - macOS: refused before anything runs — the menu must not offer what
//!     cannot be delivered.
//!
//! A BOOT-level persona leaving (Off / Login) tears the boot start down before
//! the write: the unit and its login hook when no remaining persona is boot,
//! the LaunchDaemon set on macOS, the task set on Windows (deleted on Off,
//! downgraded to interactive on Login).
//!
//! The answers that stop before the write carry `changeAutostart`'s own
//! notices from [`super::app_settings`]: `boot setup cancelled — nothing
//! changed`, `boot setup failed: <error> — nothing changed`, the rejected
//! password line, the macOS refusal, `boot teardown failed: <error> — nothing
//! changed`, `autostart change cancelled — boot start stays in place`.
//!
//! Nothing here touches the terminal: the questions go through
//! [`AutostartRowQuestions`] (the screen bridge in the app, canned answers in
//! a test), the platform's boot machinery through [`AutostartBootDeps`] (the
//! real [`crate::services::autostart_boot`] in the app, scripted outcomes in a
//! test) and the write through [`ActionDeps`] (the live CLI paths in the app,
//! a recording fake in a test).

use std::path::PathBuf;

use crate::config::Config;
use crate::services::autostart_boot::{
    self, BootSetupOutcome, Platform, ProcessSpawnRunner, WindowsBootParams, WindowsTeardownParams,
    WINDOWS_PASSWORD_VAULT_KEY,
};
use crate::services::task_scheduler::ProcessSchtasksRunner;

use super::actions::{self, ActionDeps, AutostartChoice, LiveActionDeps};
use super::app_flow::start_flow;
use super::app_questions::QuestionBridge;
use super::app_settings::{
    autostart_applied_notice, autostart_boot_notice, autostart_choice_from_pick, autostart_failed,
    autostart_is_noop, autostart_prompt, boot_credential_rejected, boot_password_prompt,
    boot_setup_failed, boot_teardown_failed, sudo_teardown_prompt, AutostartRow, BOOT_CANCELLED,
    BOOT_CANCELLED_TEARDOWN, BOOT_NOTE_START_MOVED_TO_LOGIN, BOOT_NOTE_START_REMOVED,
    BOOT_NOTE_TASKS_REMOVED, BOOT_NOTE_TASKS_TO_LOGIN, BOOT_UNAVAILABLE_MACOS,
};
use super::app_shell::Shell;
use super::ask::AskRequest;
use super::choose::ChooseRequest;
use super::question_queue::QuestionPump;

/// The Windows credential-validity answer when the password did not validate
/// (the boot attempt is reported as invalid-credential so the row re-prompts).
const WINDOWS_PASSWORD_INVALID: &str = "the password did not validate";

/// `changeAutostart`'s questions: the selector and the masked boot password
/// box.
pub trait AutostartRowQuestions {
    /// `askChoice` — the picked value; `None` when the user backed out.
    fn ask_choice(&mut self, request: ChooseRequest) -> Option<String>;
    /// `askValue` — the masked password; `None` when the user backed out.
    fn ask_value(&mut self, request: AskRequest) -> Option<String>;
    /// `setNotice` — the rejected-credential line that stays on the bar while
    /// the password box re-opens ([`boot_credential_rejected`]).
    fn note(&mut self, title: &str, body: &str);
}

impl AutostartRowQuestions for QuestionBridge<'_> {
    fn ask_choice(&mut self, request: ChooseRequest) -> Option<String> {
        QuestionBridge::ask_choice(self, request)
    }

    fn ask_value(&mut self, request: AskRequest) -> Option<String> {
        QuestionBridge::ask_value(self, request)
    }

    fn note(&mut self, title: &str, body: &str) {
        QuestionBridge::note(self, title, body)
    }
}

/// The persona the row acts on (`PersonaSnapshot` in `App.tsx`): its name,
/// whether and how it starts, and whether it is the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartTarget {
    pub name: String,
    pub autostart: bool,
    /// "login" | "boot" | "" when the persona is not on the list.
    pub autostart_mode: String,
    pub is_default: bool,
    /// Served ONLY because it is the default — the list is not keeping it on.
    pub autostart_via_default: bool,
}

impl AutostartTarget {
    /// The [`AutostartRow`] the selector reads. An empty mode on an on-list
    /// persona is no recorded mode (a login-level sibling), not `""`.
    pub fn row(&self) -> AutostartRow<'_> {
        AutostartRow {
            name: &self.name,
            autostart: self.autostart,
            autostart_mode: if self.autostart_mode.is_empty() {
                None
            } else {
                Some(self.autostart_mode.as_str())
            },
            is_default: self.is_default,
            autostart_via_default: self.autostart_via_default,
        }
    }
}

/// The platform's boot-start machinery behind the row: one method per call
/// `changeAutostart` makes on `lib/autostartBoot.ts` / `lib/platform.ts`.
pub trait AutostartBootDeps {
    fn platform(&self) -> Platform;

    /// `os.userInfo().username` — the account linger is enabled for.
    fn linux_user(&self) -> String;

    /// Is linger ON for this user? (Read-only; enable-only doctrine.)
    fn probe_linger(&mut self, user: &str) -> bool;

    /// `sudo -n true` — does sudo need no password right now?
    fn probe_sudo_passwordless(&mut self) -> bool;

    /// Linux boot start via passwordless sudo (`loginctl enable-linger`).
    fn enable_boot_linux_passwordless(&mut self, user: &str) -> BootSetupOutcome;

    /// Linux boot start with a validated sudo password (us once, never stored).
    fn enable_boot_linux(&mut self, password: &str, user: &str) -> BootSetupOutcome;

    /// `systemctl --user enable phantombot.service` — the boot start itself.
    fn enable_daemon_unit(&mut self) -> BootSetupOutcome;

    /// `systemctl --user disable phantombot.service` — the boot teardown.
    fn disable_daemon_unit(&mut self) -> BootSetupOutcome;

    /// Add (true) or remove (false) the marked ~/.profile login-start block.
    fn write_login_hook(&mut self, present: bool) -> BootSetupOutcome;

    /// macOS: bootout + remove our LaunchDaemons plists, passwordless.
    fn teardown_boot_mac_passwordless(&mut self) -> BootSetupOutcome;

    /// macOS: the same with a validated sudo password.
    fn teardown_boot_mac(&mut self, password: &str) -> BootSetupOutcome;

    /// Windows: the current account name (`whoami`).
    fn windows_user(&mut self) -> Result<String, String>;

    /// Windows: validate the account password (`defaultValidateWindowsCredential`).
    fn validate_windows_credential(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<bool, String>;

    /// Windows: re-register the persona's task set in password (boot) mode.
    fn enable_boot_windows(&mut self, username: &str, password: &str) -> BootSetupOutcome;

    /// Windows: downgrade the persona's task set to interactive (login) mode.
    fn register_login_tasks_windows(&mut self) -> BootSetupOutcome;

    /// Windows: delete the persona's task set.
    fn teardown_boot_windows(&mut self) -> BootSetupOutcome;

    /// Windows: the boot credential kept in the persona's vault, if any.
    fn read_boot_credential(&mut self) -> Option<String>;

    /// Windows: persist the boot credential into the persona's vault.
    fn save_boot_credential(&mut self, value: &str) -> Result<(), String>;
}

/// The live boot machinery: [`crate::services::autostart_boot`] over the real
/// subprocess runners, with the persona's own vault for the Windows credential.
pub struct LiveAutostartBootDeps {
    persona: String,
    persona_dir: PathBuf,
    bin_path: String,
    runner: ProcessSpawnRunner,
    schtasks: ProcessSchtasksRunner,
}

impl LiveAutostartBootDeps {
    pub fn new(persona: &str, persona_dir: PathBuf) -> Self {
        let bin_path = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "phantombot".to_string());
        LiveAutostartBootDeps {
            persona: persona.to_string(),
            persona_dir,
            bin_path,
            runner: ProcessSpawnRunner,
            schtasks: ProcessSchtasksRunner,
        }
    }
}

impl AutostartBootDeps for LiveAutostartBootDeps {
    fn platform(&self) -> Platform {
        autostart_boot::current_platform()
    }

    fn linux_user(&self) -> String {
        autostart_boot::current_username()
    }

    fn probe_linger(&mut self, user: &str) -> bool {
        autostart_boot::probe_linger_linux(Some(user), None)
    }

    fn probe_sudo_passwordless(&mut self) -> bool {
        autostart_boot::probe_sudo_passwordless(&mut self.runner)
    }

    fn enable_boot_linux_passwordless(&mut self, user: &str) -> BootSetupOutcome {
        autostart_boot::enable_boot_linux_passwordless(user, &mut self.runner)
    }

    fn enable_boot_linux(&mut self, password: &str, user: &str) -> BootSetupOutcome {
        autostart_boot::enable_boot_linux(password, user, &mut self.runner)
    }

    fn enable_daemon_unit(&mut self) -> BootSetupOutcome {
        autostart_boot::enable_daemon_unit(&mut self.runner)
    }

    fn disable_daemon_unit(&mut self) -> BootSetupOutcome {
        autostart_boot::disable_daemon_unit(&mut self.runner)
    }

    fn write_login_hook(&mut self, present: bool) -> BootSetupOutcome {
        autostart_boot::write_login_hook(present, None)
    }

    fn teardown_boot_mac_passwordless(&mut self) -> BootSetupOutcome {
        autostart_boot::teardown_boot_mac_passwordless(&mut self.runner, None)
    }

    fn teardown_boot_mac(&mut self, password: &str) -> BootSetupOutcome {
        autostart_boot::teardown_boot_mac(password, &mut self.runner, None)
    }

    fn windows_user(&mut self) -> Result<String, String> {
        crate::file_permissions::current_user_name()
    }

    fn validate_windows_credential(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<bool, String> {
        crate::install::default_validate_windows_credential(username, password)
    }

    fn enable_boot_windows(&mut self, username: &str, password: &str) -> BootSetupOutcome {
        let mut out = |_: &str| {};
        let mut err = |_: &str| {};
        autostart_boot::enable_boot_windows(
            &self.bin_path,
            &self.persona,
            username,
            password,
            WindowsBootParams {
                xml_dir: None,
                schtasks: &mut self.schtasks,
                sid: None,
                account_name: None,
                out: &mut out,
                err: &mut err,
            },
        )
    }

    fn register_login_tasks_windows(&mut self) -> BootSetupOutcome {
        let mut out = |_: &str| {};
        let mut err = |_: &str| {};
        autostart_boot::register_login_tasks_windows(
            &self.bin_path,
            &self.persona,
            WindowsBootParams {
                xml_dir: None,
                schtasks: &mut self.schtasks,
                sid: None,
                account_name: None,
                out: &mut out,
                err: &mut err,
            },
        )
    }

    fn teardown_boot_windows(&mut self) -> BootSetupOutcome {
        let mut out = |_: &str| {};
        let mut err = |_: &str| {};
        autostart_boot::teardown_boot_windows(
            &self.persona,
            WindowsTeardownParams {
                schtasks: &mut self.schtasks,
                sid: None,
                account_name: None,
                out: &mut out,
                err: &mut err,
            },
        )
    }

    fn read_boot_credential(&mut self) -> Option<String> {
        autostart_boot::read_boot_credential(&self.persona_dir, WINDOWS_PASSWORD_VAULT_KEY)
    }

    fn save_boot_credential(&mut self, value: &str) -> Result<(), String> {
        autostart_boot::save_boot_credential(&self.persona_dir, WINDOWS_PASSWORD_VAULT_KEY, value)
    }
}

/// `changeAutostart(target)` over injected deps: the selector, then — for
/// Boot — the platform privilege setup FIRST (nothing written until it
/// succeeds) and the write ([`actions::apply_autostart_choice`]); for a
/// boot-level persona leaving, the platform teardown before the write.
///
/// Returns the notice the bar ends on, or `None` when the selector was
/// dismissed or the answer was the current value: nothing is written and the
/// bar keeps its notice.
pub fn change_autostart(
    target: &AutostartTarget,
    config: &mut Config,
    q: &mut dyn AutostartRowQuestions,
    boot: &mut dyn AutostartBootDeps,
    deps: &mut dyn ActionDeps,
) -> Option<String> {
    let row = target.row();
    let pick = q.ask_choice(autostart_prompt(&row))?;
    let choice = autostart_choice_from_pick(&pick)?;
    // `↵` on the current value is a no-op: nothing written, no notice.
    if autostart_is_noop(&row, choice) {
        return None;
    }
    if choice == AutostartChoice::Boot {
        return Some(change_autostart_boot(target, config, q, boot, deps));
    }
    Some(change_autostart_off_or_login(
        target, config, q, boot, deps, choice,
    ))
}

/// The Boot branch: platform privilege setup first, then the mode record.
fn change_autostart_boot(
    target: &AutostartTarget,
    config: &mut Config,
    q: &mut dyn AutostartRowQuestions,
    boot: &mut dyn AutostartBootDeps,
    deps: &mut dyn ActionDeps,
) -> String {
    let platform = boot.platform();
    if platform == Platform::Darwin {
        return BOOT_UNAVAILABLE_MACOS.to_string();
    }
    if platform == Platform::Linux {
        return boot_linux(target, config, q, boot, deps);
    }
    if platform == Platform::Windows {
        return boot_windows(target, config, q, boot, deps);
    }
    // No other platform implements Boot — the menu only offers what can be
    // delivered, so fail closed before writing anything.
    boot_setup_failed(Some("boot start is not available on this platform"))
}

/// Linux Boot: linger (enable-only, passwordless sudo or a use-once masked
/// password) and then the daemon unit — no sudo for the unit.
fn boot_linux(
    target: &AutostartTarget,
    config: &mut Config,
    q: &mut dyn AutostartRowQuestions,
    boot: &mut dyn AutostartBootDeps,
    deps: &mut dyn ActionDeps,
) -> String {
    let user = boot.linux_user();
    if !boot.probe_linger(&user) {
        let outcome = if boot.probe_sudo_passwordless() {
            boot.enable_boot_linux_passwordless(&user)
        } else {
            loop {
                let credential = match q.ask_value(boot_password_prompt("linux")) {
                    Some(value) if !value.is_empty() => value,
                    _ => return BOOT_CANCELLED.to_string(),
                };
                let outcome = boot.enable_boot_linux(&credential, &user);
                match outcome {
                    BootSetupOutcome::Ok => break outcome,
                    // `setNotice` before the `continue`: the reason stays on
                    // the bar while the password box re-opens.
                    BootSetupOutcome::InvalidCredential(error) => {
                        q.note("", &boot_credential_rejected(Some(&error)));
                        continue;
                    }
                    BootSetupOutcome::Failed(_) => break outcome,
                }
            }
        };
        if !outcome.is_ok() {
            return boot_setup_failed(outcome.error());
        }
    }
    let unit = boot.enable_daemon_unit();
    if !unit.is_ok() {
        return boot_setup_failed(unit.error());
    }
    let r = actions::apply_autostart_choice(config, &target.name, AutostartChoice::Boot, deps);
    autostart_boot_notice(r.ok, r.error.as_deref())
}

/// Windows Boot: validate the account password (a stored credential is reused
/// first), re-register the persona's tasks in password mode, then keep the
/// credential in the persona's vault for task re-registration.
fn boot_windows(
    target: &AutostartTarget,
    config: &mut Config,
    q: &mut dyn AutostartRowQuestions,
    boot: &mut dyn AutostartBootDeps,
    deps: &mut dyn ActionDeps,
) -> String {
    let mut credential = boot.read_boot_credential();
    let who = match boot.windows_user() {
        Ok(who) => crate::js::trim(&who).to_string(),
        Err(error) => return boot_setup_failed(Some(&error)),
    };
    loop {
        if credential.as_deref().map(str::is_empty).unwrap_or(true) {
            let password = match q.ask_value(boot_password_prompt("windows")) {
                Some(value) if !value.is_empty() => value,
                _ => return BOOT_CANCELLED.to_string(),
            };
            credential = Some(password);
        }
        let password = credential.clone().unwrap_or_default();
        // An unverifiable store (no domain reachable) proceeds as requested —
        // only an explicit "invalid" downgrades, the same doctrine as install.
        let valid = boot
            .validate_windows_credential(&who, &password)
            .unwrap_or(true);
        let outcome = if valid {
            boot.enable_boot_windows(&who, &password)
        } else {
            BootSetupOutcome::InvalidCredential(WINDOWS_PASSWORD_INVALID.to_string())
        };
        match outcome {
            BootSetupOutcome::Ok => break,
            BootSetupOutcome::InvalidCredential(error) => {
                q.note("", &boot_credential_rejected(Some(&error)));
                // Force the re-prompt: the rejected credential is not reused.
                credential = None;
                continue;
            }
            BootSetupOutcome::Failed(error) => {
                return boot_setup_failed(Some(error.as_str()));
            }
        }
    }
    if let Some(password) = credential.as_deref() {
        if let Err(error) = boot.save_boot_credential(password) {
            return autostart_failed(&format!("could not save the boot credential: {error}"));
        }
    }
    let r = actions::apply_autostart_choice(config, &target.name, AutostartChoice::Boot, deps);
    autostart_boot_notice(r.ok, r.error.as_deref())
}

/// Off/Login: a BOOT-level persona leaving tears its boot start down first —
/// the unit and its login hook on Linux (only when no remaining persona is
/// boot), the LaunchDaemons set on macOS, the task set on Windows (deleted on
/// Off, downgraded to interactive on Login). Then the write lands.
fn change_autostart_off_or_login(
    target: &AutostartTarget,
    config: &mut Config,
    q: &mut dyn AutostartRowQuestions,
    boot: &mut dyn AutostartBootDeps,
    deps: &mut dyn ActionDeps,
    choice: AutostartChoice,
) -> String {
    let was_boot = target.autostart && target.autostart_mode == "boot";
    let mut teardown_note = String::new();
    if was_boot {
        let platform = boot.platform();
        if platform == Platform::Windows {
            let outcome = if choice == AutostartChoice::Off {
                boot.teardown_boot_windows()
            } else {
                boot.register_login_tasks_windows()
            };
            if !outcome.is_ok() {
                return boot_teardown_failed(outcome.error());
            }
            teardown_note = if choice == AutostartChoice::Off {
                BOOT_NOTE_TASKS_REMOVED.to_string()
            } else {
                BOOT_NOTE_TASKS_TO_LOGIN.to_string()
            };
        } else {
            // Records-only: the outgoing persona's record is stripped, and
            // whether any REMAINING persona still needs the host-level boot
            // start decides the unit teardown.
            let post_list: Vec<String> = config
                .autostart_personas
                .clone()
                .unwrap_or_default()
                .into_iter()
                .filter(|p| p != &target.name)
                .collect();
            let mut post_modes = config.autostart_modes.clone().unwrap_or_default();
            post_modes.remove(&target.name);
            let recorded: std::collections::HashMap<String, String> =
                post_modes.into_iter().collect();
            let unit_needed = autostart_boot::boot_hook_still_needed(&post_list, Some(&recorded));
            if !unit_needed {
                if platform == Platform::Linux {
                    let disable = boot.disable_daemon_unit();
                    if !disable.is_ok() {
                        return boot_teardown_failed(disable.error());
                    }
                    // Login-level start: keep/land the marked hook line when
                    // any remaining on-list persona still needs a login start.
                    let hook = autostart_boot::login_hook_needed(&post_list, Some(&recorded));
                    // A hook failure leaves the applied notice last (TS sets it
                    // then overwrites with the landing notice), so the note
                    // still names where the start went.
                    let _ = boot.write_login_hook(hook);
                    teardown_note = if hook {
                        BOOT_NOTE_START_MOVED_TO_LOGIN.to_string()
                    } else {
                        BOOT_NOTE_START_REMOVED.to_string()
                    };
                } else {
                    // macOS: inherited LaunchDaemon teardown (ours-only labels).
                    // Boot is not selectable here, so this is reachable only for
                    // a daemon an earlier install path created.
                    let passwordless = boot.probe_sudo_passwordless();
                    loop {
                        let outcome = if passwordless {
                            boot.teardown_boot_mac_passwordless()
                        } else {
                            let password = match q.ask_value(sudo_teardown_prompt()) {
                                Some(value) if !value.is_empty() => value,
                                _ => return BOOT_CANCELLED_TEARDOWN.to_string(),
                            };
                            boot.teardown_boot_mac(&password)
                        };
                        match outcome {
                            BootSetupOutcome::Ok => break,
                            BootSetupOutcome::InvalidCredential(error) => {
                                q.note("", &boot_credential_rejected(Some(&error)));
                                continue;
                            }
                            BootSetupOutcome::Failed(error) => {
                                return boot_teardown_failed(Some(error.as_str()));
                            }
                        }
                    }
                    teardown_note = BOOT_NOTE_START_REMOVED.to_string();
                }
            }
        }
    }
    let r = actions::apply_autostart_choice(config, &target.name, choice, deps);
    autostart_applied_notice(
        choice,
        &target.name,
        &teardown_note,
        r.ok,
        r.error.as_deref(),
    )
}

/// The row's live work: the config (loaded the way `App.tsx` loads it) and
/// [`change_autostart`] over the live platform machinery, the live write deps
/// and the platform's service control.
pub fn run_change_autostart(
    target: &AutostartTarget,
    q: &mut dyn AutostartRowQuestions,
) -> Option<String> {
    let mut config = match crate::config::load_for_persona(&target.name) {
        Ok(config) => config,
        Err(error) => return Some(autostart_failed(&error.to_string())),
    };
    let persona_dir = crate::pbot_host::persona_dir(&config, &target.name);
    let mut boot = LiveAutostartBootDeps::new(&target.name, persona_dir);
    change_autostart(target, &mut config, q, &mut boot, &mut LiveActionDeps)
}

/// `HostCommand::Configure(ConfigureAction::ChangeAutostart)` — the row on
/// its own `tui-flow` thread, its questions parked on their screens by the
/// loop through the app's question bridge ([`QuestionBridge`]).
///
/// The target is the persona the app has selected (`PersonaSnapshot` in
/// `App.tsx`); the boot machinery is built on the worker thread, where it is
/// used.
pub fn start_change_autostart(
    shell: &mut Shell,
    target: AutostartTarget,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    start_flow(shell, "autostart", wake, move |questions| {
        let mut bridge = QuestionBridge::new(questions);
        run_change_autostart(&target, &mut bridge).unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decision_model_cli::SetSecretResult;
    use crate::engine_scope::{run_in_engine_scope, EngineScope};
    use crate::memory::embed_job::EmbedProgress;
    use crate::services::lifecycle::ServiceControlResult;
    use crate::state::State;
    use crate::tui::app::RouterOptions;
    use crate::tui::app_questions::{ProbeAnswer, QuestionHost};
    use crate::tui::ask::{AskDescription, AskRequest};
    use crate::tui::brain_test::{BrainTestRequest, BrainTestResult};
    use crate::tui::chat_session::testing::test_config;
    use crate::tui::choose::ChooseRequest;
    use crate::tui::confirm::ConfirmRequest;
    use crate::tui::decision_model_flow::DecisionModelConfigUpdate;
    use crate::tui::memory_flow::EmbeddingConfigUpdate;
    use crate::tui::search_list::SearchListRequest;
    use crate::voice::VoiceConfig;
    use std::collections::VecDeque;
    use std::io::Write;
    use std::path::Path;

    fn target(name: &str, is_default: bool) -> AutostartTarget {
        AutostartTarget {
            name: name.to_string(),
            autostart: false,
            autostart_mode: String::new(),
            is_default,
            autostart_via_default: false,
        }
    }

    fn config_with(autostart_personas: &[&str], mods: &[(&str, &str)]) -> Config {
        let mut config = test_config(
            Path::new("/tmp/personas").to_path_buf(),
            Path::new("/tmp/memory.sqlite").to_path_buf(),
        );
        config.default_persona = "lena".to_string();
        config.autostart_personas = Some(
            autostart_personas
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>(),
        );
        config.autostart_modes = Some(
            mods.iter()
                .map(|(p, m)| (p.to_string(), m.to_string()))
                .collect(),
        );
        config
    }

    /// A question host with canned answers that records what it was asked.
    #[derive(Default)]
    struct Questions {
        choices: VecDeque<Option<String>>,
        values: VecDeque<Option<String>>,
        asked_choices: Vec<ChooseRequest>,
        asked_values: Vec<AskRequest>,
        notes: Vec<String>,
    }

    impl Questions {
        fn new(choices: Vec<Option<&str>>, values: Vec<Option<&str>>) -> Self {
            Questions {
                choices: choices.into_iter().map(|c| c.map(str::to_string)).collect(),
                values: values.into_iter().map(|c| c.map(str::to_string)).collect(),
                ..Default::default()
            }
        }
    }

    impl AutostartRowQuestions for Questions {
        fn ask_choice(&mut self, request: ChooseRequest) -> Option<String> {
            self.asked_choices.push(request);
            self.choices.pop_front().flatten()
        }
        fn ask_value(&mut self, request: AskRequest) -> Option<String> {
            self.asked_values.push(request);
            self.values.pop_front().flatten()
        }
        fn note(&mut self, _title: &str, body: &str) {
            self.notes.push(body.to_string());
        }
    }

    /// The boot machinery, scripted: every call is logged.
    struct Boot {
        platform: Platform,
        linux_user: String,
        linger: bool,
        passwordless_sudo: bool,
        calls: Vec<String>,
        enable_linux_passwordless: BootSetupOutcome,
        enable_linux: VecDeque<BootSetupOutcome>,
        enable_unit: BootSetupOutcome,
        disable_unit: BootSetupOutcome,
        write_hook: BootSetupOutcome,
        teardown_mac_passwordless: BootSetupOutcome,
        teardown_mac: VecDeque<BootSetupOutcome>,
        windows_user: Result<String, String>,
        validate: VecDeque<Result<bool, String>>,
        enable_windows: VecDeque<BootSetupOutcome>,
        login_tasks: BootSetupOutcome,
        teardown_windows: BootSetupOutcome,
        credential: Option<String>,
        save: Result<(), String>,
        saved: Vec<String>,
    }

    impl Boot {
        fn new(platform: Platform) -> Self {
            Boot {
                platform,
                linux_user: "lena".to_string(),
                linger: false,
                passwordless_sudo: false,
                calls: Vec::new(),
                enable_linux_passwordless: BootSetupOutcome::Ok,
                enable_linux: VecDeque::new(),
                enable_unit: BootSetupOutcome::Ok,
                disable_unit: BootSetupOutcome::Ok,
                write_hook: BootSetupOutcome::Ok,
                teardown_mac_passwordless: BootSetupOutcome::Ok,
                teardown_mac: VecDeque::new(),
                windows_user: Ok("LAPTOP\\lena".to_string()),
                validate: VecDeque::new(),
                enable_windows: VecDeque::new(),
                login_tasks: BootSetupOutcome::Ok,
                teardown_windows: BootSetupOutcome::Ok,
                credential: None,
                save: Ok(()),
                saved: Vec::new(),
            }
        }
    }

    impl AutostartBootDeps for Boot {
        fn platform(&self) -> Platform {
            self.platform
        }
        fn linux_user(&self) -> String {
            self.linux_user.clone()
        }
        fn probe_linger(&mut self, user: &str) -> bool {
            self.calls.push(format!("probe_linger:{user}"));
            self.linger
        }
        fn probe_sudo_passwordless(&mut self) -> bool {
            self.calls.push("probe_sudo_passwordless".to_string());
            self.passwordless_sudo
        }
        fn enable_boot_linux_passwordless(&mut self, user: &str) -> BootSetupOutcome {
            self.calls
                .push(format!("enable_boot_linux_passwordless:{user}"));
            self.enable_linux_passwordless.clone()
        }
        fn enable_boot_linux(&mut self, password: &str, user: &str) -> BootSetupOutcome {
            self.calls
                .push(format!("enable_boot_linux:{user}:{password}"));
            self.enable_linux
                .pop_front()
                .unwrap_or(BootSetupOutcome::Ok)
        }
        fn enable_daemon_unit(&mut self) -> BootSetupOutcome {
            self.calls.push("enable_daemon_unit".to_string());
            self.enable_unit.clone()
        }
        fn disable_daemon_unit(&mut self) -> BootSetupOutcome {
            self.calls.push("disable_daemon_unit".to_string());
            self.disable_unit.clone()
        }
        fn write_login_hook(&mut self, present: bool) -> BootSetupOutcome {
            self.calls.push(format!("write_login_hook:{present}"));
            self.write_hook.clone()
        }
        fn teardown_boot_mac_passwordless(&mut self) -> BootSetupOutcome {
            self.calls
                .push("teardown_boot_mac_passwordless".to_string());
            self.teardown_mac_passwordless.clone()
        }
        fn teardown_boot_mac(&mut self, password: &str) -> BootSetupOutcome {
            self.calls.push(format!("teardown_boot_mac:{password}"));
            self.teardown_mac
                .pop_front()
                .unwrap_or(BootSetupOutcome::Ok)
        }
        fn windows_user(&mut self) -> Result<String, String> {
            self.calls.push("windows_user".to_string());
            self.windows_user.clone()
        }
        fn validate_windows_credential(
            &mut self,
            username: &str,
            password: &str,
        ) -> Result<bool, String> {
            self.calls.push(format!("validate:{username}:{password}"));
            self.validate.pop_front().unwrap_or(Ok(true))
        }
        fn enable_boot_windows(&mut self, username: &str, password: &str) -> BootSetupOutcome {
            self.calls
                .push(format!("enable_boot_windows:{username}:{password}"));
            self.enable_windows
                .pop_front()
                .unwrap_or(BootSetupOutcome::Ok)
        }
        fn register_login_tasks_windows(&mut self) -> BootSetupOutcome {
            self.calls.push("register_login_tasks_windows".to_string());
            self.login_tasks.clone()
        }
        fn teardown_boot_windows(&mut self) -> BootSetupOutcome {
            self.calls.push("teardown_boot_windows".to_string());
            self.teardown_windows.clone()
        }
        fn read_boot_credential(&mut self) -> Option<String> {
            self.calls.push("read_boot_credential".to_string());
            self.credential.clone()
        }
        fn save_boot_credential(&mut self, value: &str) -> Result<(), String> {
            self.calls.push(format!("save_boot_credential:{value}"));
            if self.save.is_ok() {
                self.saved.push(value.to_string());
            }
            self.save.clone()
        }
    }

    /// The recording action deps: the autostart writes and the restart are
    /// logged; the config itself is mutated like the live deps do.
    struct FakeDeps {
        calls: Vec<String>,
        write_personas: Option<String>,
        restart_ok: bool,
        restart_stderr: Option<String>,
    }

    impl Default for FakeDeps {
        fn default() -> Self {
            FakeDeps {
                calls: Vec::new(),
                write_personas: None,
                restart_ok: true,
                restart_stderr: None,
            }
        }
    }

    impl ActionDeps for FakeDeps {
        fn agent_persona(&mut self) -> Option<String> {
            None
        }
        fn apply_embedding_config(
            &mut self,
            _config: &Config,
            _persona: &str,
            _update: &EmbeddingConfigUpdate,
        ) -> Result<(), String> {
            Ok(())
        }
        fn run_reembed(
            &mut self,
            _persona: &str,
            _on_progress: Option<&mut dyn FnMut(&EmbedProgress)>,
            _out: &mut dyn Write,
            _err: &mut dyn Write,
        ) -> i32 {
            0
        }
        fn apply_voice_config(
            &mut self,
            _config: &Config,
            _persona: &str,
            _voice: &VoiceConfig,
            _api_key: Option<&str>,
        ) -> Result<(), String> {
            Ok(())
        }
        fn apply_decision_model_config(
            &mut self,
            _config: &Config,
            _persona: &str,
            _update: &DecisionModelConfigUpdate,
        ) -> Result<(), String> {
            Ok(())
        }
        fn write_autostart_personas(
            &mut self,
            config: &mut Config,
            picked: &[String],
        ) -> Result<Vec<String>, String> {
            self.calls
                .push(format!("autostart_personas:{}", picked.join(",")));
            if let Some(error) = &self.write_personas {
                return Err(error.clone());
            }
            config.autostart_personas = Some(picked.to_vec());
            Ok(picked.to_vec())
        }
        fn write_autostart_mode(
            &mut self,
            config: &mut Config,
            persona: &str,
            mode: Option<&str>,
        ) -> Result<(), String> {
            self.calls
                .push(format!("autostart_mode:{persona}:{}", mode.unwrap_or("")));
            match mode {
                Some(m) => {
                    config
                        .autostart_modes
                        .get_or_insert_with(Default::default)
                        .insert(persona.to_string(), m.to_string());
                }
                None => {
                    if let Some(modes) = config.autostart_modes.as_mut() {
                        modes.remove(persona);
                    }
                }
            }
            Ok(())
        }
        fn sync_heartbeat_instances(&mut self, personas: &[String]) {
            self.calls
                .push(format!("sync_heartbeat:{}", personas.join(",")));
        }
        fn write_update_channel(
            &mut self,
            _config: &mut Config,
            _channel: &str,
        ) -> Result<(), String> {
            Ok(())
        }
        fn archive_persona(&mut self, _dir: &Path, _persona: &str) -> Result<String, String> {
            Ok(String::new())
        }
        fn remove_native_agent_dir(&mut self, _persona: &str) -> Result<(), String> {
            Ok(())
        }
        fn load_state(&mut self) -> Result<State, String> {
            Ok(State::default())
        }
        fn save_state(&mut self, _state: &State) -> Result<(), String> {
            Ok(())
        }
        fn set_secret(
            &mut self,
            _config: &Config,
            _name: &str,
            _value: &str,
            _persona: &str,
        ) -> SetSecretResult {
            SetSecretResult {
                ok: true,
                persona: None,
                error: None,
            }
        }
        fn unset_secret(
            &mut self,
            _config: &Config,
            _name: &str,
            _persona: &str,
        ) -> SetSecretResult {
            SetSecretResult {
                ok: true,
                persona: None,
                error: None,
            }
        }
        fn restart_service(&mut self) -> ServiceControlResult {
            self.calls.push("restart_service".to_string());
            ServiceControlResult {
                ok: self.restart_ok,
                stderr: self.restart_stderr.clone(),
            }
        }
    }

    fn options_of(request: &ChooseRequest) -> Vec<String> {
        request.options.iter().map(|o| o.value.clone()).collect()
    }

    #[test]
    fn the_default_persona_gets_off_login_and_boot() {
        let mut t = target("lena", true);
        t.autostart = true;
        t.autostart_mode = "login".to_string();
        let mut config = config_with(&["lena"], &[]);
        let mut q = Questions::new(vec![None], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(notice, None, "esc leaves the bar alone");
        assert_eq!(q.asked_choices.len(), 1);
        assert_eq!(q.asked_choices[0].title, "Autostart for lena?");
        assert_eq!(
            options_of(&q.asked_choices[0]),
            vec!["off", "login", "boot"]
        );
        assert_eq!(q.asked_choices[0].initial.as_deref(), Some("login"));
        assert!(deps.calls.is_empty());
    }

    #[test]
    fn off_is_withheld_when_the_default_is_served_unconditionally() {
        let mut t = target("lena", true);
        t.autostart = true;
        t.autostart_via_default = true;
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![None], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        let mut deps = FakeDeps::default();
        change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        let request = &q.asked_choices[0];
        assert_eq!(options_of(request), vec!["login", "boot"]);
        let Some(AskDescription::Plain(description)) = &request.description else {
            panic!("expected a plain description");
        };
        assert!(description.contains("The default persona always starts with the daemon"));
    }

    #[test]
    fn a_sibling_gets_on_and_off() {
        let t = target("kai", false);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![None], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        let mut deps = FakeDeps::default();
        change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        let request = &q.asked_choices[0];
        assert_eq!(options_of(request), vec!["login", "off"]);
        let labels: Vec<&str> = request.options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(labels, vec!["On", "Off"]);
        assert_eq!(request.initial.as_deref(), Some("off"));
    }

    #[test]
    fn enter_on_the_current_value_is_a_noop() {
        let t = target("kai", false);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("off")], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        let mut deps = FakeDeps::default();
        assert_eq!(
            change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps),
            None
        );
        assert!(deps.calls.is_empty(), "no write on the current value");

        let mut boot_target = target("kai", false);
        boot_target.autostart = true;
        boot_target.autostart_mode = "boot".to_string();
        let mut q = Questions::new(vec![Some("boot")], vec![]);
        let mut boot = Boot::new(Platform::Darwin);
        let mut deps = FakeDeps::default();
        assert_eq!(
            change_autostart(&boot_target, &mut config, &mut q, &mut boot, &mut deps),
            None
        );
        assert!(deps.calls.is_empty());
    }

    #[test]
    fn on_for_a_sibling_writes_login_and_lands_the_notice() {
        let t = target("kai", false);
        let mut config = config_with(&["lena", "kai"], &[]);
        let mut q = Questions::new(vec![Some("on")], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(notice.as_deref(), Some("autostart: login"));
        assert_eq!(
            deps.calls,
            vec![
                "autostart_personas:lena,kai",
                "sync_heartbeat:lena,kai",
                "restart_service",
                "autostart_mode:kai:",
            ]
        );
        assert!(boot.calls.is_empty(), "a login start needs no boot setup");
    }

    #[test]
    fn off_for_a_sibling_writes_it_off_the_list() {
        let mut t = target("kai", false);
        t.autostart = true;
        t.autostart_mode = "login".to_string();
        let mut config = config_with(&["lena", "kai"], &[]);
        let mut q = Questions::new(vec![Some("off")], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: off — kai no longer starts with the daemon")
        );
        assert_eq!(deps.calls[0], "autostart_personas:lena");
        assert!(
            boot.calls.is_empty(),
            "a login-level persona needs no teardown"
        );
    }

    #[test]
    fn boot_on_macos_is_refused_before_anything_runs() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![]);
        let mut boot = Boot::new(Platform::Darwin);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(notice.as_deref(), Some(BOOT_UNAVAILABLE_MACOS));
        assert!(boot.calls.is_empty());
        assert!(deps.calls.is_empty());
    }

    #[test]
    fn boot_on_linux_enables_linger_with_a_password_then_the_unit_then_writes() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![Some("s3cret")]);
        let mut boot = Boot::new(Platform::Linux);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: boot — starts without a login")
        );
        assert_eq!(
            boot.calls,
            vec![
                "probe_linger:lena",
                "probe_sudo_passwordless",
                "enable_boot_linux:lena:s3cret",
                "enable_daemon_unit",
            ]
        );
        assert_eq!(q.asked_values.len(), 1);
        assert!(q.asked_values[0].masked);
        assert_eq!(q.asked_values[0].title, "sudo password");
        assert_eq!(
            deps.calls,
            vec![
                "autostart_personas:lena",
                "sync_heartbeat:lena",
                "restart_service",
                "autostart_mode:lena:boot",
            ]
        );
    }

    #[test]
    fn linger_already_on_enables_only_the_unit() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        boot.linger = true;
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: boot — starts without a login")
        );
        assert_eq!(boot.calls, vec!["probe_linger:lena", "enable_daemon_unit"]);
        assert!(q.asked_values.is_empty());
    }

    #[test]
    fn passwordless_sudo_enables_linger_without_a_password() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        boot.passwordless_sudo = true;
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: boot — starts without a login")
        );
        assert_eq!(
            boot.calls,
            vec![
                "probe_linger:lena",
                "probe_sudo_passwordless",
                "enable_boot_linux_passwordless:lena",
                "enable_daemon_unit",
            ]
        );
        assert!(q.asked_values.is_empty());
    }

    #[test]
    fn a_rejected_sudo_password_re_prompts_then_a_good_one_lands() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![Some("wrong"), Some("right")]);
        let mut boot = Boot::new(Platform::Linux);
        boot.enable_linux = VecDeque::from(vec![
            BootSetupOutcome::InvalidCredential("incorrect password".to_string()),
            BootSetupOutcome::Ok,
        ]);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: boot — starts without a login")
        );
        assert_eq!(q.asked_values.len(), 2);
        assert_eq!(
            q.notes,
            vec!["incorrect password — try again, or esc to cancel".to_string()]
        );
        assert_eq!(
            boot.calls,
            vec![
                "probe_linger:lena",
                "probe_sudo_passwordless",
                "enable_boot_linux:lena:wrong",
                "enable_boot_linux:lena:right",
                "enable_daemon_unit",
            ]
        );
        assert_eq!(
            deps.calls.last().map(String::as_str),
            Some("autostart_mode:lena:boot")
        );
    }

    #[test]
    fn esc_at_the_sudo_password_lands_boot_cancelled_and_writes_nothing() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![None]);
        let mut boot = Boot::new(Platform::Linux);
        boot.enable_linux = VecDeque::from(vec![BootSetupOutcome::InvalidCredential(
            "nope".to_string(),
        )]);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(notice.as_deref(), Some(BOOT_CANCELLED));
        assert!(deps.calls.is_empty());
        assert!(!boot.calls.iter().any(|c| c == "enable_daemon_unit"));
    }

    #[test]
    fn a_failed_linger_setup_lands_the_failure_and_writes_nothing() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![Some("pw")]);
        let mut boot = Boot::new(Platform::Linux);
        boot.enable_linux = VecDeque::from(vec![BootSetupOutcome::Failed(
            "loginctl: permission denied".to_string(),
        )]);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("boot setup failed: loginctl: permission denied — nothing changed")
        );
        assert!(deps.calls.is_empty());
        assert!(!boot.calls.iter().any(|c| c == "enable_daemon_unit"));
    }

    #[test]
    fn a_failed_daemon_enable_lands_the_failure_and_writes_nothing() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        boot.linger = true;
        boot.enable_unit = BootSetupOutcome::Failed("Failed to enable unit".to_string());
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("boot setup failed: Failed to enable unit — nothing changed")
        );
        assert!(deps.calls.is_empty());
    }

    #[test]
    fn a_daemon_update_failure_after_boot_setup_lands_the_boot_notice_with_the_error() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        boot.linger = true;
        let mut deps = FakeDeps {
            restart_ok: false,
            restart_stderr: Some("restart failed: unit busy".to_string()),
            ..Default::default()
        };
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("boot set up, but the daemon update failed: restart failed: unit busy")
        );
    }

    #[test]
    fn boot_on_windows_reuses_the_stored_credential() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![]);
        let mut boot = Boot::new(Platform::Windows);
        boot.credential = Some("stored-pw".to_string());
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: boot — starts without a login")
        );
        assert!(q.asked_values.is_empty(), "the stored credential is reused");
        assert_eq!(
            boot.calls,
            vec![
                "read_boot_credential",
                "windows_user",
                "validate:LAPTOP\\lena:stored-pw",
                "enable_boot_windows:LAPTOP\\lena:stored-pw",
                "save_boot_credential:stored-pw",
            ]
        );
        assert_eq!(
            deps.calls.last().map(String::as_str),
            Some("autostart_mode:lena:boot")
        );
    }

    #[test]
    fn boot_on_windows_prompts_stores_and_validates_a_new_credential() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![Some("fresh-pw")]);
        let mut boot = Boot::new(Platform::Windows);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: boot — starts without a login")
        );
        assert_eq!(q.asked_values.len(), 1);
        assert_eq!(q.asked_values[0].title, "Windows account password");
        assert!(q.asked_values[0].masked);
        assert_eq!(boot.saved, vec!["fresh-pw".to_string()]);
        assert_eq!(
            boot.calls,
            vec![
                "read_boot_credential",
                "windows_user",
                "validate:LAPTOP\\lena:fresh-pw",
                "enable_boot_windows:LAPTOP\\lena:fresh-pw",
                "save_boot_credential:fresh-pw",
            ]
        );
    }

    #[test]
    fn a_windows_credential_that_fails_validation_re_prompts() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![Some("bad-pw"), Some("good-pw")]);
        let mut boot = Boot::new(Platform::Windows);
        boot.validate = VecDeque::from(vec![Ok(false), Ok(true)]);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: boot — starts without a login")
        );
        assert_eq!(q.asked_values.len(), 2);
        assert_eq!(
            q.notes,
            vec!["the password did not validate — try again, or esc to cancel".to_string()]
        );
        assert_eq!(boot.saved, vec!["good-pw".to_string()]);
        assert!(boot
            .calls
            .contains(&"enable_boot_windows:LAPTOP\\lena:good-pw".to_string()));
        assert!(!boot
            .calls
            .iter()
            .any(|c| c.starts_with("enable_boot_windows:LAPTOP\\lena:bad-pw")));
    }

    #[test]
    fn an_unverifiable_windows_store_proceeds_as_requested() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![Some("pw")]);
        let mut boot = Boot::new(Platform::Windows);
        boot.validate = VecDeque::from(vec![Err("no reachable account store".to_string())]);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: boot — starts without a login")
        );
        assert!(boot
            .calls
            .contains(&"enable_boot_windows:LAPTOP\\lena:pw".to_string()));
    }

    #[test]
    fn esc_at_the_windows_password_lands_boot_cancelled() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![None]);
        let mut boot = Boot::new(Platform::Windows);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(notice.as_deref(), Some(BOOT_CANCELLED));
        assert!(deps.calls.is_empty());
        assert!(boot.saved.is_empty());
    }

    #[test]
    fn a_failed_windows_boot_registration_lands_the_failure_and_writes_nothing() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut q = Questions::new(vec![Some("boot")], vec![Some("pw")]);
        let mut boot = Boot::new(Platform::Windows);
        boot.enable_windows = VecDeque::from(vec![BootSetupOutcome::Failed(
            "task registration did not complete".to_string(),
        )]);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("boot setup failed: task registration did not complete — nothing changed")
        );
        assert!(deps.calls.is_empty());
        assert!(boot.saved.is_empty());
    }

    #[test]
    fn off_for_a_boot_persona_on_linux_disables_the_unit_and_removes_the_hook() {
        let mut t = target("kai", false);
        t.autostart = true;
        t.autostart_mode = "boot".to_string();
        let mut config = config_with(&["kai"], &[("kai", "boot")]);
        let mut q = Questions::new(vec![Some("off")], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: off — kai no longer starts with the daemon — boot start removed")
        );
        assert_eq!(
            boot.calls,
            vec!["disable_daemon_unit", "write_login_hook:false"]
        );
        assert_eq!(
            deps.calls,
            vec![
                "autostart_personas:",
                "sync_heartbeat:lena",
                "restart_service",
                "autostart_mode:kai:",
            ]
        );
    }

    #[test]
    fn the_unit_stays_when_another_boot_persona_remains() {
        let mut t = target("kai", false);
        t.autostart = true;
        t.autostart_mode = "boot".to_string();
        let mut config = config_with(&["kai", "lena"], &[("kai", "boot"), ("lena", "boot")]);
        let mut q = Questions::new(vec![Some("off")], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: off — kai no longer starts with the daemon")
        );
        assert!(
            boot.calls.is_empty(),
            "no teardown while lena is still boot"
        );
        assert_eq!(deps.calls[0], "autostart_personas:lena");
    }

    #[test]
    fn login_for_a_leaving_boot_persona_moves_the_start_to_the_login_hook() {
        let mut t = target("kai", false);
        t.autostart = true;
        t.autostart_mode = "boot".to_string();
        // riley stays on the list with no mode record → a login start.
        let mut config = config_with(&["kai", "riley"], &[("kai", "boot")]);
        let mut q = Questions::new(vec![Some("on")], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some(
                "autostart: login — boot start moved to login (~/.profile; GUI-only sessions may not fire it)"
            )
        );
        assert_eq!(
            boot.calls,
            vec!["disable_daemon_unit", "write_login_hook:true"]
        );
    }

    #[test]
    fn a_failed_unit_disable_lands_the_teardown_failure_and_writes_nothing() {
        let mut t = target("kai", false);
        t.autostart = true;
        t.autostart_mode = "boot".to_string();
        let mut config = config_with(&["kai"], &[("kai", "boot")]);
        let mut q = Questions::new(vec![Some("off")], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        boot.disable_unit = BootSetupOutcome::Failed("Failed to disable unit".to_string());
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("boot teardown failed: Failed to disable unit — nothing changed")
        );
        assert!(deps.calls.is_empty());
    }

    #[test]
    fn off_for_a_boot_persona_on_windows_removes_the_tasks() {
        let mut t = target("kai", false);
        t.autostart = true;
        t.autostart_mode = "boot".to_string();
        let mut config = config_with(&["kai"], &[("kai", "boot")]);
        let mut q = Questions::new(vec![Some("off")], vec![]);
        let mut boot = Boot::new(Platform::Windows);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: off — kai no longer starts with the daemon — boot tasks removed")
        );
        assert_eq!(boot.calls, vec!["teardown_boot_windows"]);
    }

    #[test]
    fn login_for_a_boot_persona_on_windows_moves_the_tasks_to_login() {
        let mut t = target("kai", false);
        t.autostart = true;
        t.autostart_mode = "boot".to_string();
        let mut config = config_with(&["kai"], &[("kai", "boot")]);
        let mut q = Questions::new(vec![Some("on")], vec![]);
        let mut boot = Boot::new(Platform::Windows);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: login — boot tasks moved to login")
        );
        assert_eq!(boot.calls, vec!["register_login_tasks_windows"]);
    }

    #[test]
    fn a_failed_windows_teardown_lands_the_failure_and_writes_nothing() {
        let mut t = target("kai", false);
        t.autostart = true;
        t.autostart_mode = "boot".to_string();
        let mut config = config_with(&["kai"], &[("kai", "boot")]);
        let mut q = Questions::new(vec![Some("off")], vec![]);
        let mut boot = Boot::new(Platform::Windows);
        boot.teardown_windows =
            BootSetupOutcome::Failed("task deletion did not complete".to_string());
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("boot teardown failed: task deletion did not complete — nothing changed")
        );
        assert!(deps.calls.is_empty());
    }

    #[test]
    fn off_for_a_boot_persona_on_macos_tears_down_passwordless() {
        let mut t = target("kai", false);
        t.autostart = true;
        t.autostart_mode = "boot".to_string();
        let mut config = config_with(&["kai"], &[("kai", "boot")]);
        let mut q = Questions::new(vec![Some("off")], vec![]);
        let mut boot = Boot::new(Platform::Darwin);
        boot.passwordless_sudo = true;
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: off — kai no longer starts with the daemon — boot start removed")
        );
        assert_eq!(
            boot.calls,
            vec!["probe_sudo_passwordless", "teardown_boot_mac_passwordless"]
        );
        assert!(q.asked_values.is_empty());
    }

    #[test]
    fn macos_teardown_asks_for_sudo_and_a_rejection_re_prompts() {
        let mut t = target("kai", false);
        t.autostart = true;
        t.autostart_mode = "boot".to_string();
        let mut config = config_with(&["kai"], &[("kai", "boot")]);
        let mut q = Questions::new(vec![Some("off")], vec![Some("bad"), Some("good")]);
        let mut boot = Boot::new(Platform::Darwin);
        boot.teardown_mac = VecDeque::from(vec![
            BootSetupOutcome::InvalidCredential("incorrect password".to_string()),
            BootSetupOutcome::Ok,
        ]);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: off — kai no longer starts with the daemon — boot start removed")
        );
        assert_eq!(q.asked_values.len(), 2);
        assert_eq!(
            q.notes,
            vec!["incorrect password — try again, or esc to cancel".to_string()]
        );
        assert_eq!(q.asked_values[0].title, "sudo password");
        assert_eq!(
            q.asked_values[0].description,
            Some(AskDescription::Plain(
                "Needed once to remove the boot start — never stored.".to_string()
            ))
        );
        assert_eq!(
            boot.calls,
            vec![
                "probe_sudo_passwordless",
                "teardown_boot_mac:bad",
                "teardown_boot_mac:good",
            ]
        );
    }

    #[test]
    fn esc_at_the_macos_sudo_ask_keeps_the_boot_start() {
        let mut t = target("kai", false);
        t.autostart = true;
        t.autostart_mode = "boot".to_string();
        let mut config = config_with(&["kai"], &[("kai", "boot")]);
        let mut q = Questions::new(vec![Some("off")], vec![None]);
        let mut boot = Boot::new(Platform::Darwin);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(notice.as_deref(), Some(BOOT_CANCELLED_TEARDOWN));
        assert!(deps.calls.is_empty());
    }

    #[test]
    fn a_failed_write_lands_its_error() {
        let t = target("kai", false);
        let mut config = config_with(&["lena"], &[]);
        let mut q = Questions::new(vec![Some("on")], vec![]);
        let mut boot = Boot::new(Platform::Linux);
        let mut deps = FakeDeps {
            write_personas: Some("config.toml is read-only".to_string()),
            ..Default::default()
        };
        let notice = change_autostart(&t, &mut config, &mut q, &mut boot, &mut deps);
        assert_eq!(notice.as_deref(), Some("failed: config.toml is read-only"));
    }

    /// A question host for the bridge: the screens' answers, canned.
    #[derive(Default)]
    struct ScreenHost {
        choices: VecDeque<Option<String>>,
        values: VecDeque<Option<String>>,
        asked_choices: Vec<ChooseRequest>,
        asked_values: Vec<AskRequest>,
    }

    impl QuestionHost for ScreenHost {
        fn ask_confirm(&mut self, _request: ConfirmRequest) -> bool {
            false
        }
        fn ask_value(&mut self, request: AskRequest) -> Option<String> {
            self.asked_values.push(request);
            self.values.pop_front().flatten()
        }
        fn ask_choice(&mut self, request: ChooseRequest) -> Option<String> {
            self.asked_choices.push(request);
            self.choices.pop_front().flatten()
        }
        fn ask_search(&mut self, _request: SearchListRequest) -> Option<String> {
            None
        }
        fn ask_brain_test(
            &mut self,
            _request: BrainTestRequest,
            _probe: &mut dyn FnMut() -> ProbeAnswer,
        ) -> BrainTestResult {
            BrainTestResult::Failure {
                retry: false,
                detail: String::new(),
            }
        }
        fn note(&mut self, _title: &str, _body: &str) {}
    }

    #[test]
    fn the_question_bridge_answers_the_selector_and_the_password_box() {
        let t = target("lena", true);
        let mut config = config_with(&[], &[]);
        let mut host = ScreenHost {
            choices: [Some("boot".to_string())].into_iter().collect(),
            values: [Some("pw".to_string())].into_iter().collect(),
            ..Default::default()
        };
        let mut bridge = QuestionBridge::new(&mut host);
        let mut boot = Boot::new(Platform::Linux);
        let mut deps = FakeDeps::default();
        let notice = change_autostart(&t, &mut config, &mut bridge, &mut boot, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("autostart: boot — starts without a login")
        );
        assert_eq!(host.asked_choices.len(), 1);
        assert_eq!(host.asked_choices[0].title, "Autostart for lena?");
        assert_eq!(host.asked_values.len(), 1);
        assert_eq!(host.asked_values[0].title, "sudo password");
        assert!(host.asked_values[0].masked);
    }

    // --- the row on the loop ------------------------------------------------

    /// The host the threaded test runs on: a scratch config home, data home
    /// and persona directory, inside an engine scope so no real host is
    /// touched.
    fn on_a_host(body: impl FnOnce()) {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
            run_in_engine_scope(scope, body)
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

    fn shell() -> Shell {
        Shell::new(RouterOptions {
            start_persona: Some("lena".to_string()),
            default_persona: "lena".to_string(),
            ..Default::default()
        })
    }

    #[test]
    fn start_change_autostart_parks_the_selector_and_an_esc_lands_nothing() {
        on_a_host(|| {
            use crate::tui::app_dispatch::HostCommand;
            use crate::tui::question_queue::ScreenQuestion;
            let mut sh = shell();
            let pump = start_change_autostart(&mut sh, target("lena", true), || {})
                .expect("the row starts");
            assert!(sh.router.prompting(), "the latch is up while the row runs");
            let question = pump.next_question().expect("the selector is asked");
            let ScreenQuestion::Choice(request) = &question else {
                panic!("expected a Choose screen, got {question:?}");
            };
            assert_eq!(request.title, "Autostart for lena?");
            assert_eq!(options_of(request), vec!["off", "login", "boot"]);
            assert!(sh.park_question(question));
            // esc on the selector: nothing to change, the bar keeps its text.
            assert!(pump.answer_command(&HostCommand::Choose(None)));
            let done = pump.next_question().expect("the row ends");
            assert_eq!(done, ScreenQuestion::FlowDone(String::new()));
            assert!(sh.park_question(done));
            assert!(!sh.router.prompting());
        });
    }
}
