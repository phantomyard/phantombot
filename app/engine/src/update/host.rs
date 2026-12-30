//! Production wiring for `phantombot update` (R7): every side effect
//! [`super::action::UpdateHost`] declares, backed by the ported R7 backends
//! (releases / binary / externalUpdates / completionInstall / macSigning /
//! systemd / platform). Wired into `maintain.rs`'s `update` command.
//!
//! The pure mappings live as small free functions so they can be unit-tested
//! without a network, a binary or a service manager.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use super::action::{
    default_resign_enabled, ExternalManager, HealOutcome, ResignOutcome, UpdateChannel, UpdateHost,
    UpdateRelease,
};
use super::binary::{self, ApplyUpdateOpts, DownloadAndVerifyOpts, ReqwestFetch};
use super::external_updates::detect_external_update_manager;
use super::releases::{self, FindLatestOpts, ReqwestReleaseFetch, VaultProvenance};

/// The real host: `phantombot update` run from the CLI.
pub struct SystemUpdateHost {
    service_control: Box<dyn crate::services::lifecycle::ServiceControl>,
    env: BTreeMap<String, String>,
    /// Ring to use instead of re-reading config. `/update` resolved the ring it
    /// wrote the pending marker for, so the swap must not pick another.
    channel_override: Option<UpdateChannel>,
    /// `procPlatform` / `procArch` the caller resolved (`None` = this host's).
    proc_platform_override: Option<String>,
    proc_arch_override: Option<String>,
    /// `currentVersion` the caller named (`None` = this build's version).
    version_override: Option<String>,
    /// The program file this update was chosen for.
    #[cfg(target_os = "linux")]
    replaces: Option<(u64, u64)>,
}

impl SystemUpdateHost {
    pub fn new() -> Self {
        SystemUpdateHost {
            service_control: crate::services::platform::default_service_control(),
            env: std::env::vars().collect(),
            channel_override: None,
            proc_platform_override: None,
            proc_arch_override: None,
            version_override: None,
            #[cfg(target_os = "linux")]
            replaces: std::env::current_exe()
                .ok()
                .and_then(|exe| crate::desktop::home_copy::file_id(&exe)),
        }
    }

    /// Install from an already-resolved ring instead of re-reading config
    /// (`runUpdate`'s `channel` override).
    pub fn with_channel(mut self, channel: UpdateChannel) -> Self {
        self.channel_override = Some(channel);
        self
    }

    /// Answer with the platform/arch the caller resolved (`runUpdate`'s
    /// `procPlatform` / `procArch` overrides; `None` leaves this host's own).
    pub fn with_platform(mut self, platform: Option<&str>, arch: Option<&str>) -> Self {
        self.proc_platform_override = platform.map(str::to_string);
        self.proc_arch_override = arch.map(str::to_string);
        self
    }

    /// Compare against the version the caller named rather than this build's
    /// (`runUpdate`'s `currentVersion` override).
    pub fn with_version(mut self, version: &str) -> Self {
        self.version_override = Some(version.to_string());
        self
    }
}

impl Default for SystemUpdateHost {
    fn default() -> Self {
        Self::new()
    }
}

/// `LatestRelease` (releases.rs) → the shape `run_update` consumes.
fn to_update_release(r: &releases::LatestRelease) -> UpdateRelease {
    UpdateRelease {
        tag: r.tag.clone(),
        version: r.version.clone(),
        prerelease: r.prerelease,
        binary_name: r.binary.name.clone(),
        binary_url: r.binary.url.clone(),
        binary_size: r.binary.size.max(0) as u64,
        checksums_url: r.checksums.url.clone(),
        // `release.body ? …` — an empty body is falsy in TS, so no notes block.
        body: if r.body.is_empty() {
            None
        } else {
            Some(r.body.clone())
        },
    }
}

/// `detectSupportedTarget` for the ring the action asks for.
fn map_channel(c: UpdateChannel) -> releases::UpdateChannel {
    match c {
        UpdateChannel::Stable => releases::UpdateChannel::Stable,
        UpdateChannel::Preview => releases::UpdateChannel::Preview,
    }
}

/// The `EnsureUnitsCurrentResult` slice the action prints.
fn heal_outcome(r: &crate::services::systemd::EnsureUnitsCurrentResult) -> HealOutcome {
    HealOutcome::Healed {
        rewrote: r.rewrote.clone(),
        repaired_timers: r.repaired_timers.clone(),
    }
}

/// `ResignAfterUpdateResult` → the action's outcome enum.
fn resign_outcome(r: crate::mac_signing::ResignAfterUpdateResult) -> ResignOutcome {
    match r {
        crate::mac_signing::ResignAfterUpdateResult::Resigned => ResignOutcome::Resigned,
        crate::mac_signing::ResignAfterUpdateResult::Failed { reason } => {
            ResignOutcome::Failed(reason)
        }
    }
}

/// `defaultInstallEditorExtensions`: the fresh binary's own report verbatim —
/// `(stdout.trim() || stderr.trim()).trim()`, `ok = exit 0 && !timedOut`.
fn editor_extensions_from(
    res: &crate::mac_signing::CommandResult,
) -> super::action::EditorExtensions {
    let out = crate::js::trim(&res.stdout);
    let message = if !out.is_empty() {
        out
    } else {
        crate::js::trim(&res.stderr)
    };
    super::action::EditorExtensions {
        ok: res.exit_code == 0 && !res.timed_out,
        message: message.to_string(),
    }
}

/// `defaultConfirmInstall`'s summary note body.
fn confirm_install_summary(release: &UpdateRelease, current_version: &str) -> String {
    let mut s = format!(
        "current:   {current_version}\navailable: {} ({})\nasset:     {} ({})\n",
        release.version,
        release.tag,
        release.binary_name,
        super::action::format_bytes(release.binary_size)
    );
    if let Some(body) = &release.body {
        if !body.is_empty() {
            s.push_str(&format!(
                "\n--- release notes ---\n{}\n",
                super::action::truncate(body, 800)
            ));
        }
    }
    s
}

/// A y/n answer to a `[Y/n]`-style prompt; Enter takes `default`.
fn parse_confirm(line: &str, default: bool) -> bool {
    match crate::js::trim(line).to_ascii_lowercase().as_str() {
        "" => default,
        "y" | "yes" => true,
        "n" | "no" => false,
        _ => default,
    }
}

/// Read one confirm answer from the terminal (default y). Non-TTY (cron,
/// CI) answers "no" — an unattended box must pass `--force` to install.
fn default_confirm(prompt: &str) -> bool {
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return false;
    }
    print!("{prompt} [Y/n] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    parse_confirm(&line, true)
}

impl UpdateHost for SystemUpdateHost {
    fn is_desktop_build(&self) -> bool {
        crate::build_kind::updates_as_bundle()
    }

    fn proc_arch(&self) -> String {
        self.proc_arch_override
            .clone()
            .unwrap_or_else(super::notify::default_proc_arch)
    }

    fn proc_platform(&self) -> String {
        self.proc_platform_override
            .clone()
            .unwrap_or_else(super::notify::default_proc_platform)
    }

    fn exec_path(&self) -> String {
        std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    fn version(&self) -> String {
        self.version_override
            .clone()
            .unwrap_or_else(|| crate::version::VERSION.to_string())
    }

    /// `resolveHostChannel`: config `update_channel` (which already resolves
    /// `PHANTOMBOT_UPDATE_CHANNEL` first) falling back to stable when the
    /// config cannot be read.
    fn resolve_channel(&mut self) -> UpdateChannel {
        if let Some(channel) = self.channel_override {
            return channel;
        }
        crate::config::load(None)
            .ok()
            .and_then(|c| c.update_channel)
            .and_then(|s| UpdateChannel::parse(&s))
            .unwrap_or(UpdateChannel::Stable)
    }

    fn detect_target(&self, platform: &str, arch: &str) -> Option<String> {
        let target = releases::detect_supported_target(platform, arch)?;
        crate::build_kind::update_target(target).map(str::to_string)
    }

    fn find_release(
        &mut self,
        target: &str,
        channel: UpdateChannel,
    ) -> Result<UpdateRelease, String> {
        let opts = FindLatestOpts {
            target,
            channel: map_channel(channel),
            repo: None,
        };
        let latest =
            releases::find_latest_release(&opts, &ReqwestReleaseFetch, VaultProvenance::default())?;
        Ok(to_update_release(&latest))
    }

    fn detect_manager(&self, bin_path: &str) -> Option<ExternalManager> {
        detect_external_update_manager(bin_path, &self.env).map(|m| ExternalManager {
            name: m.name.to_string(),
            upgrade_command: m.upgrade_command,
        })
    }

    fn confirm_install(&mut self, release: &UpdateRelease, current_version: &str) -> bool {
        self.out("┌  phantombot update\n");
        self.out("│  Update available\n");
        for line in confirm_install_summary(release, current_version).lines() {
            self.out(&format!("│  {line}\n"));
        }
        self.out("└\n");
        default_confirm(&format!("Install {}?", release.tag))
    }

    fn confirm_restart(&mut self) -> bool {
        default_confirm("phantombot is currently running. Restart now to load the new binary?")
    }

    fn writable(&self, bin_path: &str) -> Result<(), String> {
        binary::check_writable(&PathBuf::from(bin_path))
    }

    fn download(&mut self, opts: &DownloadAndVerifyOpts) -> Result<usize, String> {
        binary::download_and_verify_with(opts, &ReqwestFetch).map(|v| v.bytes)
    }

    fn swap(&mut self, opts: &ApplyUpdateOpts) -> Result<(), String> {
        let swap = || binary::apply_update(opts);
        // The desktop app may be moving or proving this very file.
        #[cfg(target_os = "linux")]
        let outcome = crate::desktop::home_copy::replace(&opts.target_path, self.replaces, swap)?;
        #[cfg(not(target_os = "linux"))]
        let outcome = swap()?;
        // Not fatal (the new binary is in place), but never silent: the typed
        // `phantombot` may still start the old build.
        if let Some(Err(e)) = outcome.alias {
            self.err(&format!(
                "warning: could not refresh the phantombot alias: {e}\n"
            ));
        }
        Ok(())
    }

    /// `defaultHealUnits`: linux, user-systemd bus reachable; the roster comes
    /// from the config when it loads (`None` skips instance management, per
    /// TS, rather than disabling every instance).
    fn heal_units(&mut self, bin_path: &str) -> HealOutcome {
        use crate::services::systemd::{self, EnsureUnitsCurrentOptions, ProcessSystemctlRunner};
        let sys_env = systemd::ensure_user_systemd_env_process(None);
        if !sys_env.ready {
            return HealOutcome::Skipped;
        }
        let ambient: BTreeMap<String, String> = std::env::vars().collect();
        let env = systemd::build_systemctl_env(&sys_env, &ambient);
        let mut systemctl = ProcessSystemctlRunner { env };
        let personas = match crate::config::load(None) {
            Ok(cfg) => Some(crate::maintenance_heal::served_personas(
                &cfg.default_persona,
                cfg.autostart_personas.as_deref().unwrap_or(&[]),
            )),
            Err(_) => None,
        };
        let opts = EnsureUnitsCurrentOptions {
            bin_path: bin_path.to_string(),
            personas,
            ..Default::default()
        };
        match systemd::ensure_systemd_units_current(&mut systemctl, &opts) {
            Ok(r) => heal_outcome(&r),
            Err(e) => HealOutcome::Failed(e.to_string()),
        }
    }

    /// `defaultResignBinary` behind `defaultResignEnabled`: open the active
    /// persona's vault, then the fail-safe resign step. A vault-open failure
    /// is reported as a `Failed` warning — the swap is already done.
    fn resign_binary(&mut self, bin_path: &str) -> ResignOutcome {
        if !default_resign_enabled(&|k| std::env::var(k).ok()) {
            return ResignOutcome::Skipped;
        }
        let Some(host) = crate::vault::resolve::host() else {
            return ResignOutcome::Failed("vault unavailable: host vault not found".into());
        };
        let Some(mut vault) = host.target(None) else {
            return ResignOutcome::Failed(
                "vault unavailable: persona vault could not be opened".into(),
            );
        };
        let mut runner = crate::mac_signing::ProcessCommandRunner;
        let r =
            crate::mac_signing::resign_after_update(crate::mac_signing::ResignAfterUpdateOptions {
                runner: &mut runner,
                vault: &mut vault,
                bin_path: PathBuf::from(bin_path),
                home: None,
                timeout_ms: None,
            });
        resign_outcome(r)
    }

    fn refresh_completions(&mut self) -> Result<(), String> {
        let outcome = crate::completion_install::install_completions(
            &crate::completion_install::CompletionInstallOptions::default(),
        );
        for m in &outcome.messages {
            self.out(m);
        }
        Ok(())
    }

    /// `defaultInstallEditorExtensions`: shell out to the freshly-swapped
    /// binary's `acp install vscode` (this process still carries the old
    /// embedded .vsix). 120 s cap; never throws.
    fn install_editor_extensions(
        &mut self,
        bin_path: &str,
    ) -> Result<super::action::EditorExtensions, String> {
        use crate::mac_signing::{CommandRunner, ProcessCommandRunner};
        let mut runner = ProcessCommandRunner;
        let res = runner.run(bin_path, &["acp", "install", "vscode"], Some(120_000));
        Ok(editor_extensions_from(&res))
    }

    fn service_is_active(&mut self) -> bool {
        self.service_control.is_active()
    }

    fn service_restart(&mut self) -> Result<(), Option<String>> {
        let r = self.service_control.restart();
        if r.ok {
            Ok(())
        } else {
            Err(r.stderr)
        }
    }

    fn restart_command(&mut self) -> String {
        crate::services::lifecycle::restart_command(None, None)
    }

    fn out(&mut self, line: &str) {
        print!("{line}");
        let _ = std::io::stdout().flush();
    }

    fn err(&mut self, line: &str) {
        eprint!("{line}");
        let _ = std::io::stderr().flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mac_signing::CommandResult;
    use crate::services::systemd::EnsureUnitsCurrentResult;

    fn release() -> UpdateRelease {
        UpdateRelease {
            tag: "v1.2.3".into(),
            version: "1.2.3".into(),
            prerelease: false,
            binary_name: "phantombot-linux-x64".into(),
            binary_url: "https://example.invalid/bin".into(),
            binary_size: 2 * 1024 * 1024,
            checksums_url: "https://example.invalid/SHA256SUMS".into(),
            body: None,
        }
    }

    #[test]
    fn channel_override_answers_without_reading_config() {
        let mut host = SystemUpdateHost::new().with_channel(UpdateChannel::Preview);
        assert_eq!(host.resolve_channel(), UpdateChannel::Preview);
        let mut host = SystemUpdateHost::new().with_channel(UpdateChannel::Stable);
        assert_eq!(host.resolve_channel(), UpdateChannel::Stable);
    }

    #[test]
    fn platform_and_version_overrides_answer_for_the_flow_caller() {
        let host = SystemUpdateHost::new()
            .with_platform(Some("win32"), Some("arm64"))
            .with_version("9.9.9");
        assert_eq!(host.proc_platform(), "win32");
        assert_eq!(host.proc_arch(), "arm64");
        assert_eq!(host.version(), "9.9.9");
    }

    #[test]
    fn partial_platform_override_keeps_the_hosts_own_arch() {
        let host = SystemUpdateHost::new().with_platform(Some("linux"), None);
        assert_eq!(host.proc_platform(), "linux");
        assert_eq!(host.proc_arch(), super::super::notify::default_proc_arch());
    }

    #[test]
    fn latest_release_maps_empty_body_to_no_notes() {
        let lr = releases::LatestRelease {
            version: "1.2.3".into(),
            tag: "v1.2.3".into(),
            published_at: None,
            body: String::new(),
            binary: releases::ReleaseAsset {
                name: "phantombot-linux-x64".into(),
                url: "https://example.invalid/bin".into(),
                size: 2_097_152,
            },
            checksums: releases::ReleaseAsset {
                name: "SHA256SUMS".into(),
                url: "https://example.invalid/SHA256SUMS".into(),
                size: 40,
            },
            prerelease: true,
        };
        let u = to_update_release(&lr);
        assert_eq!(u.body, None);
        assert_eq!(u.binary_size, 2_097_152);
        assert!(u.prerelease);
        assert_eq!(u.checksums_url, "https://example.invalid/SHA256SUMS");
    }

    #[test]
    fn settle_channel_maps_every_ring() {
        assert_eq!(
            map_channel(UpdateChannel::Stable),
            releases::UpdateChannel::Stable
        );
        assert_eq!(
            map_channel(UpdateChannel::Preview),
            releases::UpdateChannel::Preview
        );
    }

    #[test]
    fn confirm_summary_has_the_three_fields_and_no_notes_when_body_empty() {
        let s = confirm_install_summary(&release(), "1.2.0");
        assert_eq!(
            s,
            "current:   1.2.0\navailable: 1.2.3 (v1.2.3)\nasset:     phantombot-linux-x64 (2.0 MB)\n"
        );
    }

    #[test]
    fn confirm_summary_appends_truncated_notes_when_body_present() {
        let mut r = release();
        r.body = Some("hello".into());
        let s = confirm_install_summary(&r, "1.2.0");
        assert!(s.ends_with("\n--- release notes ---\nhello\n"), "{s}");
        let long = "x".repeat(900);
        r.body = Some(long);
        let s = confirm_install_summary(&r, "1.2.0");
        assert!(s.contains(&format!(
            "{}\n…[release notes truncated]\n",
            "x".repeat(800)
        )));
    }

    #[test]
    fn parse_confirm_accepts_y_yes_and_enter_as_true_by_default() {
        assert!(parse_confirm("y\n", true));
        assert!(parse_confirm("YES", true));
        assert!(parse_confirm("\n", true));
        assert!(!parse_confirm("n", true));
        assert!(!parse_confirm("no\n", false));
        assert!(parse_confirm("  ", true));
        assert!(!parse_confirm("maybe", false));
    }

    #[test]
    fn heal_outcome_carries_rewrote_and_repaired_timers() {
        let r = EnsureUnitsCurrentResult {
            rewrote: vec!["phantombot.service".into()],
            backups: vec![],
            repaired_timers: vec!["heartbeat.timer".into()],
            removed_retired: vec![],
            disabled_instances: vec!["stale".into()],
        };
        assert_eq!(
            heal_outcome(&r),
            HealOutcome::Healed {
                rewrote: vec!["phantombot.service".into()],
                repaired_timers: vec!["heartbeat.timer".into()],
            }
        );
    }

    #[test]
    fn resign_outcome_maps_both_variants() {
        assert_eq!(
            resign_outcome(crate::mac_signing::ResignAfterUpdateResult::Resigned),
            ResignOutcome::Resigned
        );
        assert_eq!(
            resign_outcome(crate::mac_signing::ResignAfterUpdateResult::Failed {
                reason: "boom".into()
            }),
            ResignOutcome::Failed("boom".into())
        );
    }

    #[test]
    fn editor_extensions_prefers_stdout_then_stderr_and_gates_on_exit_code() {
        let ok = editor_extensions_from(&CommandResult {
            exit_code: 0,
            stdout: " installed vscode extension \n".into(),
            stderr: "noise".into(),
            timed_out: false,
        });
        assert!(ok.ok);
        assert_eq!(ok.message, "installed vscode extension");

        let fail = editor_extensions_from(&CommandResult {
            exit_code: 1,
            stdout: "  ".into(),
            stderr: " code cli missing \n".into(),
            timed_out: false,
        });
        assert!(!fail.ok);
        assert_eq!(fail.message, "code cli missing");

        let timed_out = editor_extensions_from(&CommandResult {
            exit_code: 0,
            stdout: "x".into(),
            stderr: String::new(),
            timed_out: true,
        });
        assert!(!timed_out.ok, "a timed-out child is not a success");
    }
}
