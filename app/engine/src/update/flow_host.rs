//! Production wiring for `/update`'s [`UpdateFlowDeps`] seam (R7).
//!
//! The flow core in `update/notify.rs` declares what it reaches for — external
//! package-manager detection, release-target detection, GitHub release
//! discovery, the in-process `runUpdate` swap and `selfRestart`. This module
//! backs that seam with the same ported backends `phantombot update` drives
//! ([`SystemUpdateHost`], `update/releases.rs`, `services/platform.rs`), so a
//! channel runner can hand `/update` a real host instead of a fake.

use std::collections::BTreeMap;

use super::action::{self, RunUpdateInput, UpdateChannel, DESKTOP_UPDATE_REFUSAL};
use super::external_updates::{detect_external_update_manager, external_update_message};
use super::host::SystemUpdateHost;
use super::notify::{HeartbeatNotifyDeps, RunUpdateRequest, UpdateFlowDeps, UpdateRelease};
use super::releases::{self, FindLatestOpts, ReqwestReleaseFetch, VaultProvenance};
use crate::services::platform::{self, SelfRestartSeams};
use crate::telegram_send::{HttpTelegramSender, ReqwestTelegramHttp};

/// [`UpdateFlowDeps`] over the real backends: what a channel runner hands
/// `/update` in production.
pub struct SystemUpdateFlowDeps {
    env: BTreeMap<String, String>,
    /// The desktop app updates as a bundle, so `/update` only says where.
    desktop: bool,
    /// Windows only: the run loop's graceful shutdown
    /// (`process.emit("SIGTERM")` in TypeScript). The native binary has no run
    /// loop yet (R9), so the default exits the process directly; a runner that
    /// owns a drain passes its own with [`with_shutdown`](Self::with_shutdown).
    shutdown: Box<dyn FnMut()>,
}

impl SystemUpdateFlowDeps {
    pub fn new() -> Self {
        SystemUpdateFlowDeps {
            env: std::env::vars().collect(),
            desktop: crate::build_kind::updates_as_bundle(),
            shutdown: Box::new(|| std::process::exit(0)),
        }
    }

    /// Hand over the run loop's graceful shutdown for the Windows restart path.
    pub fn with_shutdown(mut self, shutdown: Box<dyn FnMut()>) -> Self {
        self.shutdown = shutdown;
        self
    }
}

impl Default for SystemUpdateFlowDeps {
    fn default() -> Self {
        Self::new()
    }
}

/// The ring a string names: only `"preview"` is the preview ring (mirrors
/// `channel === "preview"` in `githubReleases.ts`; anything else is stable).
fn ring_from(channel: &str) -> releases::UpdateChannel {
    if channel == "preview" {
        releases::UpdateChannel::Preview
    } else {
        releases::UpdateChannel::Stable
    }
}

/// The action's ring from the same string (`asUpdateChannel` fail-closed to
/// stable).
fn action_ring_from(channel: &str) -> UpdateChannel {
    UpdateChannel::parse(channel).unwrap_or(UpdateChannel::Stable)
}

/// `input.binPath ?? process.execPath`.
fn bin_or_current(bin_path: Option<&str>) -> String {
    match bin_path {
        Some(p) => p.to_string(),
        None => std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
    }
}

/// `findLatestRelease`, reduced to the three fields the notify flows read.
fn latest_release(target: &str, channel: &str) -> Result<UpdateRelease, String> {
    let opts = FindLatestOpts {
        target,
        channel: ring_from(channel),
        repo: None,
    };
    let latest =
        releases::find_latest_release(&opts, &ReqwestReleaseFetch, VaultProvenance::default())?;
    // The flow reads only these three fields off the release.
    Ok(UpdateRelease {
        version: latest.version,
        tag: latest.tag,
        published_at: latest.published_at,
    })
}

/// [`HeartbeatNotifyDeps`] over the real backends: what `phantombot heartbeat`
/// hands the "new version available" check.
pub struct SystemHeartbeatNotifyDeps {
    /// The desktop app announces its own updates, and `/update` cannot install
    /// one there.
    desktop: bool,
    http: ReqwestTelegramHttp,
}

impl SystemHeartbeatNotifyDeps {
    pub fn new() -> Self {
        SystemHeartbeatNotifyDeps {
            desktop: crate::build_kind::updates_as_bundle(),
            http: ReqwestTelegramHttp,
        }
    }
}

impl Default for SystemHeartbeatNotifyDeps {
    fn default() -> Self {
        Self::new()
    }
}

impl HeartbeatNotifyDeps for SystemHeartbeatNotifyDeps {
    fn externally_managed(
        &mut self,
        bin_path: Option<&str>,
        env: Option<&BTreeMap<String, String>>,
    ) -> bool {
        if self.desktop {
            return true;
        }
        let env = env
            .cloned()
            .unwrap_or_else(|| std::env::vars().collect::<BTreeMap<_, _>>());
        detect_external_update_manager(&bin_or_current(bin_path), &env).is_some()
    }

    fn detect_target(&mut self, platform: &str, arch: &str) -> Option<String> {
        let target = releases::detect_supported_target(platform, arch)?;
        crate::build_kind::update_target(target).map(str::to_string)
    }

    fn find_latest_release(
        &mut self,
        target: &str,
        channel: &str,
    ) -> Result<UpdateRelease, String> {
        latest_release(target, channel)
    }

    fn send_telegram(&mut self, token: &str, chat_id: &str, message: &str) -> Result<(), String> {
        HttpTelegramSender {
            token: token.to_string(),
            http: &self.http,
        }
        .send_message(chat_id, message)
    }
}

impl UpdateFlowDeps for SystemUpdateFlowDeps {
    fn external_manager_reply(
        &mut self,
        bin_path: Option<&str>,
        env: Option<&BTreeMap<String, String>>,
    ) -> Option<String> {
        // Before the network and the marker, like a package manager's answer:
        // the swap would only refuse, and the chat would see "failed (exit 1)".
        if self.desktop {
            return Some(DESKTOP_UPDATE_REFUSAL.trim_end().to_string());
        }
        // `detectExternalUpdateManager(input.binPath ?? process.execPath,
        // input.env ?? process.env)`.
        let env = env.unwrap_or(&self.env);
        detect_external_update_manager(&bin_or_current(bin_path), env)
            .map(|m| external_update_message(&m))
    }

    fn detect_target(&mut self, platform: &str, arch: &str) -> Option<String> {
        let target = releases::detect_supported_target(platform, arch)?;
        crate::build_kind::update_target(target).map(str::to_string)
    }

    fn find_latest_release(
        &mut self,
        target: &str,
        channel: &str,
    ) -> Result<UpdateRelease, String> {
        latest_release(target, channel)
    }

    fn run_update(&mut self, request: &RunUpdateRequest<'_>) -> i32 {
        // The swap installs the ring the flow resolved and compares against the
        // version the flow named — never its own re-read of config.
        let mut host = SystemUpdateHost::new()
            .with_channel(action_ring_from(request.channel))
            .with_platform(request.proc_platform, request.proc_arch)
            .with_version(request.current_version);
        action::run_update(
            &RunUpdateInput {
                check: false,
                force: request.force,
                restart: request.restart,
            },
            &mut host,
        )
    }

    fn self_restart(&mut self, platform: &str) -> Result<(), String> {
        let mut control = platform::default_service_control();
        let r = platform::self_restart(
            &mut *control,
            SelfRestartSeams {
                proc_platform: Some(platform),
                trigger_shutdown: &mut *self.shutdown,
                schedule_relaunch: None,
                self_pid: std::process::id(),
            },
        );
        if r.ok {
            Ok(())
        } else {
            Err(r.stderr.unwrap_or_else(|| "unknown".to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn only_preview_names_the_preview_ring() {
        assert_eq!(ring_from("preview"), releases::UpdateChannel::Preview);
        assert_eq!(ring_from("stable"), releases::UpdateChannel::Stable);
        assert_eq!(ring_from(""), releases::UpdateChannel::Stable);
        assert_eq!(ring_from("Preview"), releases::UpdateChannel::Stable);
    }

    #[test]
    fn action_ring_is_fail_closed_to_stable() {
        assert_eq!(action_ring_from("preview"), UpdateChannel::Preview);
        assert_eq!(action_ring_from("stable"), UpdateChannel::Stable);
        assert_eq!(action_ring_from("nightly"), UpdateChannel::Stable);
    }

    #[test]
    fn detect_target_answers_for_shipped_pairs_only() {
        let mut deps = SystemUpdateFlowDeps::new();
        assert_eq!(
            deps.detect_target("linux", "x64").as_deref(),
            Some("linux-x64")
        );
        assert_eq!(
            deps.detect_target("win32", "arm64").as_deref(),
            Some("windows-arm64")
        );
        assert_eq!(
            deps.detect_target("darwin", "x64").as_deref(),
            Some("darwin-x64")
        );
        assert_eq!(
            deps.detect_target("darwin", "arm64").as_deref(),
            Some("darwin-arm64")
        );
        assert_eq!(deps.detect_target("linux", "ia32"), None);
    }

    #[test]
    fn external_manager_reply_names_mise_when_the_env_says_mise_owns_it() {
        let mut deps = SystemUpdateFlowDeps::new();
        deps.desktop = false;
        let env = env_with(&[("MISE_DATA_DIR", "/opt/mise")]);
        let mise_bin = "/opt/mise/installs/phantombot/1.1.561/phantombot";
        let reply = deps.external_manager_reply(Some(mise_bin), Some(&env));
        let reply = reply.expect("mise-managed binary must be refused");
        assert!(reply.contains("mise upgrade phantombot"), "{reply}");
        assert!(reply.contains("mise"), "{reply}");

        // A binary outside mise is phantombot's own.
        assert_eq!(
            deps.external_manager_reply(Some("/usr/local/bin/phantombot"), Some(&env)),
            None
        );
    }

    #[test]
    fn external_manager_reply_ignores_a_mise_install_of_another_tool() {
        let mut deps = SystemUpdateFlowDeps::new();
        deps.desktop = false;
        let env = env_with(&[]);
        assert_eq!(
            deps.external_manager_reply(
                Some("~/.local/share/mise/installs/bun/1.2.0/bin/bun"),
                Some(&env)
            ),
            None
        );
    }

    #[test]
    fn the_desktop_app_answers_update_with_where_to_update_and_never_announces() {
        let env = env_with(&[]);
        let bin = Some("/usr/bin/phantomyard-ai");
        let mut flow = SystemUpdateFlowDeps::new();
        flow.desktop = true;
        let reply = flow.external_manager_reply(bin, Some(&env)).unwrap();
        assert!(reply.contains("Settings > Updates"), "{reply}");
        assert!(!reply.ends_with('\n'));

        let mut notice = SystemHeartbeatNotifyDeps::new();
        notice.desktop = true;
        assert!(notice.externally_managed(bin, Some(&env)));
        notice.desktop = false;
        assert!(!notice.externally_managed(bin, Some(&env)));
        assert!(notice.externally_managed(
            Some("/opt/mise/installs/phantombot/1.1.561/phantombot"),
            Some(&env_with(&[("MISE_DATA_DIR", "/opt/mise")])),
        ));
    }
}
