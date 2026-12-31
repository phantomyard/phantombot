//! In-app updates for the PWA's Settings > Updates tab, ported from the
//! Electron app's updateSettings.ts / updateNotify.ts / updater.ts.
//!
//! FEED: the app ships INSIDE phantombot's own releases. Every `vX.Y.Z`
//! release cut by release.yml carries the phantombot binaries, the
//! Phantomyard Desktop installers and one Tauri static manifest,
//! `phantomyard-update.json`, whose platform URLs point at that same release.
//! The rings are therefore phantombot's rings, with no pointer releases:
//!  - stable  = `releases/latest/download/phantomyard-update.json`. GitHub's
//!    "latest" is exactly what promote.yml moves, so promoting a version
//!    promotes the app with it.
//!  - preview = the newest non-draft `vX.Y.Z` release that has the manifest,
//!    read from the releases list (the rule phantombot's preview ring uses,
//!    githubReleases.ts). [`preview_feed_from_releases`] picks it; the URL
//!    is built from the tag, never taken from the API.
//!
//! WAY BACK: choosing Stable on a Preview build offers the current stable
//! version although its number is lower ([`offers`]). Nobody else is ever
//! offered an older version.
//!
//! TRUST: the feed only says WHERE to download. tauri-plugin-updater checks
//! every download against `pubkey` in tauri.conf.json (minisign) before it
//! installs anything, so a wrong feed, a swapped asset or a hostile
//! `PHANTOMYARD_UPDATE_FEED` can fail an update, never install one.
//!
//! This file is the pure part: settings, the status machine, the ring URLs
//! and the capability rules. lib.rs owns the network and the install.

use serde::{Deserialize, Serialize};

use crate::store;

pub const SETTINGS_FILE: &str = "update-settings.json";
/// "Remind me later" silences the notification for one check interval.
pub const REMIND_LATER_MS: i64 = 24 * 60 * 60 * 1000;
/// Background checks run once a day; the clock is checked hourly so a laptop
/// that slept through the due time checks soon after it wakes.
pub const CHECK_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;
pub const CHECK_TICK_SECS: u64 = 60 * 60;
/// First background check waits for the window and the engine to settle.
pub const FIRST_CHECK_DELAY_SECS: u64 = 60;

/// The one repo every feed, download and release page lives in.
pub const REPO: &str = "phantomyard/phantombot";
/// Test hook: point every ring at another https feed (e.g. a scratch repo's
/// release). Downloads are still verified against the built-in public key.
pub const FEED_OVERRIDE_ENV: &str = "PHANTOMYARD_UPDATE_FEED";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    Preview,
}

impl Channel {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "stable" => Some(Self::Stable),
            "preview" => Some(Self::Preview),
            _ => None,
        }
    }
}

/// The update manifest every release carries (app/manifest, the
/// phantomyard-updater-manifest tool).
pub const MANIFEST_ASSET: &str = "phantomyard-update.json";
/// The releases list the preview ring reads. 30 newest is plenty: a release
/// without the manifest (pre-unification) is skipped, never followed.
pub const RELEASES_API: &str =
    "https://api.github.com/repos/phantomyard/phantombot/releases?per_page=30";

/// Where a ring's manifest lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Feed {
    /// A fixed URL: stable, or the test override.
    Url(url::Url),
    /// Preview: read [`RELEASES_API`], then [`preview_feed_from_releases`].
    NewestRelease,
}

/// The ring's feed. The override (tests only, see FEED_OVERRIDE_ENV) must be
/// https; anything else is ignored rather than trusted.
pub fn feed(channel: Channel, override_feed: Option<&str>) -> Feed {
    if let Some(feed) = override_feed
        .and_then(|f| url::Url::parse(f.trim()).ok())
        .filter(|u| u.scheme() == "https")
    {
        return Feed::Url(feed);
    }
    match channel {
        Channel::Stable => Feed::Url(
            url::Url::parse(&format!(
                "https://github.com/{REPO}/releases/latest/download/{MANIFEST_ASSET}"
            ))
            .expect("static feed url"),
        ),
        Channel::Preview => Feed::NewestRelease,
    }
}

/// True for a phantombot release tag, `v` + three numeric parts (the same
/// shape as isPhantombotReleaseTag in src/lib/githubReleases.ts).
fn is_release_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('v') else {
        return false;
    };
    let parts: Vec<&str> = rest.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// The preview manifest from a GitHub releases list (newest first): the
/// first non-draft `vX.Y.Z` release that carries [`MANIFEST_ASSET`]. Older
/// phantombot-only releases and any other tag (`app-v*`, ...) are skipped.
pub fn preview_feed_from_releases(releases: &serde_json::Value) -> Option<url::Url> {
    releases.as_array()?.iter().find_map(|release| {
        if release.get("draft").and_then(|d| d.as_bool()) != Some(false) {
            return None;
        }
        let tag = release.get("tag_name")?.as_str()?;
        if !is_release_tag(tag) {
            return None;
        }
        let has_manifest = release
            .get("assets")?
            .as_array()?
            .iter()
            .any(|asset| asset.get("name").and_then(|n| n.as_str()) == Some(MANIFEST_ASSET));
        if !has_manifest {
            return None;
        }
        url::Url::parse(&format!(
            "https://github.com/{REPO}/releases/download/{tag}/{MANIFEST_ASSET}"
        ))
        .ok()
    })
}

/// Whether a check offers `release` to an app on `current`. Newer always;
/// older only on the way back from Preview to Stable.
pub fn offers(current: &semver::Version, release: &semver::Version, back_to_stable: bool) -> bool {
    release > current || (back_to_stable && release < current)
}

/// The release page for a version: the only page a notify-only install sends
/// you to. Built from the version, never taken from the feed.
pub fn release_page(version: &str) -> Option<String> {
    semver::Version::parse(version)
        .ok()
        .filter(|v| v.pre.is_empty() && v.build.is_empty())
        .map(|v| format!("https://github.com/{REPO}/releases/tag/v{v}"))
}

/// Due for a background check? A clock that jumped backwards counts as due,
/// so a bad timestamp can't wedge checks off (Electron's isCheckDue).
pub fn is_check_due(last_checked_at: Option<i64>, now: i64) -> bool {
    match last_checked_at {
        None => true,
        Some(last) if last > now => true,
        Some(last) => now - last >= CHECK_INTERVAL_MS,
    }
}

/// What the running install is, for [`capability`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Install {
    /// Not a bundled build (`tauri dev`, a bare `cargo run`).
    Unbundled,
    Nsis,
    App,
    AppImage,
    Deb,
    /// Linux: the one file in the user's own folder (home_copy.rs).
    HomeCopy,
    /// A bundle type we do not ship updates for (msi, rpm, pacman).
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityInput {
    pub install: Install,
    pub debug_build: bool,
    /// Linux .deb: a graphical root prompt exists (the plugin runs
    /// `pkexec dpkg -i`). Without one the install could not ask, so notify.
    pub has_pkexec: bool,
    /// macOS: running from the mounted DMG or an App Translocation copy,
    /// which cannot be replaced in place.
    pub read_only_location: bool,
}

/// 'auto' = this install can download and install itself; otherwise
/// 'notify' with the reason shown in Settings > Updates.
pub fn capability(input: CapabilityInput) -> (&'static str, Option<&'static str>) {
    if input.debug_build {
        return (
            "notify",
            Some("Development builds do not update themselves."),
        );
    }
    match input.install {
        Install::Unbundled => (
            "notify",
            Some("This copy was not installed from a release package, so it cannot update itself."),
        ),
        Install::Other => (
            "notify",
            Some("Updates install automatically only for the packages on the releases page."),
        ),
        Install::Deb if !input.has_pkexec => (
            "notify",
            Some("Installing a .deb update needs pkexec (polkit) to ask for your password. Install it, or update from the releases page."),
        ),
        Install::App if input.read_only_location => (
            "notify",
            Some("Move Phantomyard Desktop to Applications to get automatic updates."),
        ),
        _ => ("auto", None),
    }
}

/// The manifest key that exists for this OS and CPU, for a notify-only
/// install whose own bundle type has none: the check only needs the version.
pub fn probe_target(os: &str, arch: &str) -> Option<String> {
    match os {
        "linux" => Some(format!("linux-{arch}-appimage")),
        "macos" => Some(format!("darwin-{arch}-app")),
        "windows" => Some(format!("windows-{arch}-nsis")),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSettings {
    pub channel: Channel,
    pub last_checked_at: Option<i64>,
    pub remind_later_until: Option<i64>,
    /// The version that was running when the user left Preview for Stable.
    /// Only that build may be offered an older version: any other one has
    /// already made the way back, or was never on it.
    #[serde(default)]
    pub back_to_stable_from: Option<String>,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            channel: Channel::Stable,
            last_checked_at: None,
            remind_later_until: None,
            back_to_stable_from: None,
        }
    }
}

fn positive(v: Option<&serde_json::Value>) -> Option<i64> {
    v.and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n as i64)
}

pub fn normalize(raw: Option<&serde_json::Value>) -> UpdateSettings {
    UpdateSettings {
        channel: raw
            .and_then(|r| r.get("channel"))
            .and_then(|c| c.as_str())
            .and_then(Channel::parse)
            .unwrap_or(Channel::Stable),
        last_checked_at: positive(raw.and_then(|r| r.get("lastCheckedAt"))),
        remind_later_until: positive(raw.and_then(|r| r.get("remindLaterUntil"))),
        back_to_stable_from: raw
            .and_then(|r| r.get("backToStableFrom"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    pub channel: Channel,
    /// 'auto' = installs itself; 'notify' = tells you, you install it.
    pub capability: &'static str,
    pub capability_reason: Option<String>,
    pub current_version: String,
    pub last_checked_at: Option<i64>,
    pub status: &'static str,
    pub available_version: Option<String>,
    pub release_url: Option<String>,
    pub progress_percent: Option<u8>,
    pub error: Option<String>,
    pub notify_pending: bool,
}

/// A snooze further out than one interval is a corrupt or hand-edited file,
/// not a real "remind me later": ignore it.
pub fn is_snoozed(remind_later_until: Option<i64>, now: i64) -> bool {
    match remind_later_until {
        Some(until) if until - now <= REMIND_LATER_MS => now < until,
        _ => false,
    }
}

pub fn should_notify(
    status: &str,
    available: Option<&str>,
    remind_later_until: Option<i64>,
    handled: Option<&str>,
    now: i64,
) -> bool {
    if status != "available" && status != "ready" {
        return false;
    }
    let Some(version) = available else {
        return false;
    };
    if handled == Some(version) {
        return false;
    }
    !is_snoozed(remind_later_until, now)
}

/// The staged update vanished between "ready" and the install.
pub const GONE: &str = "the downloaded update is gone; check again";
const NOT_SAVED: &str =
    "nothing was installed: the update settings could not be saved; check again";

/// What `install` asks lib.rs to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallAction<S = ()> {
    Nothing,
    /// Notify-only install: open the release page (pinned, see release_page).
    OpenPage(String),
    /// The download is verified and staged: install it and restart. Carries
    /// the staged update + bytes, handed over under the same lock that
    /// checked them.
    InstallAndRestart(S),
    /// The new program is in place already ([`Updater::replaced`]).
    Restart,
}

/// The updater: settings on disk, the page's state and the session-only
/// "handled" version. Network results come back through the `finish_*` /
/// `download_*` calls, tagged with the generation they were started under,
/// so a result from before a ring switch is dropped instead of applied.
///
/// The updater also OWNS the update a check found (`P`) and its verified
/// bytes once downloaded (`B`). They change only inside the same
/// generation-checked calls that change `state`, so a stale result can
/// never touch the artifact of a newer check (#848 review: a held Stable
/// check used to wipe a ready Preview download before being rejected).
pub struct Updater<P = (), B = ()> {
    file: std::path::PathBuf,
    settings: UpdateSettings,
    state: UpdateState,
    handled_version: Option<String>,
    generation: u64,
    staged: Option<Staged<P, B>>,
    /// The staged update has been handed to lib.rs for install. Latched
    /// until `install_failed` (success restarts the app), so a second
    /// "Restart and install" — e.g. pressed during the pkexec prompt — is a
    /// no-op instead of reporting the handed-off download as gone (#848).
    installing: bool,
    /// Another process put the available version in place.
    in_place: bool,
}

struct Staged<P, B> {
    generation: u64,
    update: P,
    bytes: Option<B>,
}

impl<P, B> Updater<P, B> {
    pub fn new(
        data_dir: &std::path::Path,
        current_version: String,
        capability: (&'static str, Option<&'static str>),
    ) -> Self {
        let file = data_dir.join(SETTINGS_FILE);
        let raw: Option<serde_json::Value> = store::read_json(&file);
        let mut settings = normalize(raw.as_ref());
        // Another build than the one that was switched: the way back is over,
        // also if that version ever runs here again.
        let way_back_over = settings
            .back_to_stable_from
            .as_ref()
            .is_some_and(|from| *from != current_version);
        if way_back_over {
            settings.back_to_stable_from = None;
        }
        let state = UpdateState {
            channel: settings.channel,
            capability: capability.0,
            capability_reason: capability.1.map(str::to_string),
            current_version,
            last_checked_at: settings.last_checked_at,
            status: "idle",
            available_version: None,
            release_url: None,
            progress_percent: None,
            error: None,
            notify_pending: false,
        };
        let updater = Self {
            file,
            settings,
            state,
            handled_version: None,
            generation: 0,
            staged: None,
            installing: false,
            in_place: false,
        };
        if way_back_over {
            updater.save();
        }
        updater
    }

    pub fn state(&self) -> &UpdateState {
        &self.state
    }

    pub fn channel(&self) -> Channel {
        self.settings.channel
    }

    /// See [`offers`].
    pub fn back_to_stable(&self) -> bool {
        self.settings.channel == Channel::Stable
            && self.settings.back_to_stable_from.as_deref()
                == Some(self.state.current_version.as_str())
    }

    pub fn is_auto(&self) -> bool {
        self.state.capability == "auto"
    }

    pub fn check_due(&self, now: i64) -> bool {
        is_check_due(self.settings.last_checked_at, now)
    }

    /// While another version is being put in place, the file no longer holds
    /// the way back: that version may be too old to know the setting, so it
    /// would leave it for a later reinstall of this one. Memory keeps it, so a
    /// failed install can be tried again.
    fn save(&self) {
        // Logged in try_save; only an install has to know.
        let _ = self.try_save();
    }

    fn try_save(&self) -> std::io::Result<()> {
        let mut settings = self.settings.clone();
        if self.installing || self.in_place {
            settings.back_to_stable_from = None;
        }
        store::write_json(&self.file, &settings)
            .inspect_err(|err| log::warn!("could not persist update settings: {err}"))
    }

    /// Whether a way back is in memory or still in the file. An earlier save
    /// that failed can leave one in the file only. A file that is there but
    /// cannot be read counts as holding one: it may be readable again later.
    fn may_hold_way_back(&self) -> bool {
        if self.settings.back_to_stable_from.is_some() {
            return true;
        }
        match std::fs::read(&self.file) {
            Ok(bytes) => {
                let raw: Option<serde_json::Value> = serde_json::from_slice(&bytes).ok();
                normalize(raw.as_ref()).back_to_stable_from.is_some()
            }
            Err(err) => err.kind() != std::io::ErrorKind::NotFound,
        }
    }

    /// Switch ring. Unknown values and the current ring change nothing.
    /// Anything in flight on the old ring is abandoned.
    pub fn set_channel(&mut self, channel: &str) -> bool {
        let Some(channel) = Channel::parse(channel) else {
            return false;
        };
        if channel == self.settings.channel || self.installing || self.in_place {
            return false;
        }
        self.generation += 1;
        self.staged = None;
        self.handled_version = None;
        self.settings = UpdateSettings {
            channel,
            last_checked_at: None,
            remind_later_until: None,
            back_to_stable_from: (channel == Channel::Stable)
                .then(|| self.state.current_version.clone()),
        };
        self.save();
        self.state = UpdateState {
            channel,
            last_checked_at: None,
            status: "idle",
            available_version: None,
            release_url: None,
            progress_percent: None,
            error: None,
            notify_pending: false,
            ..self.state.clone()
        };
        true
    }

    /// Start a check. None while one is already running or an update is
    /// downloading or staged: those finish first.
    pub fn begin_check(&mut self) -> Option<u64> {
        if self.installing || matches!(self.state.status, "checking" | "downloading" | "ready") {
            return None;
        }
        self.generation += 1;
        self.state.status = "checking";
        self.state.error = None;
        Some(self.generation)
    }

    /// A check finished: `Ok(Some((v, update)))` = v is on offer ([`offers`]),
    /// `Ok(None)` = up to date. Returns whether the result applied (same
    /// generation). A stale result changes NOTHING, the staged update included.
    pub fn finish_check(
        &mut self,
        generation: u64,
        result: Result<Option<(String, P)>, String>,
        now: i64,
    ) -> bool {
        if generation != self.generation {
            return false;
        }
        self.staged = None;
        match result {
            Ok(found) => {
                self.settings.last_checked_at = Some(now);
                // Nothing older or newer on offer: this IS the stable build,
                // so the way back is done.
                if found.is_none() {
                    self.settings.back_to_stable_from = None;
                }
                self.save();
                self.state.last_checked_at = Some(now);
                self.state.error = None;
                self.state.progress_percent = None;
                match found {
                    Some((version, update)) => {
                        self.staged = Some(Staged {
                            generation,
                            update,
                            bytes: None,
                        });
                        self.state.status = "available";
                        self.state.release_url = release_page(&version);
                        self.state.available_version = Some(version);
                    }
                    None => {
                        self.state.status = "up-to-date";
                        self.state.available_version = None;
                        self.state.release_url = None;
                    }
                }
            }
            Err(err) => {
                self.state.status = "error";
                self.state.error = Some(err);
            }
        }
        self.refresh_notify(now);
        true
    }

    /// Start downloading the available update (auto installs only).
    pub fn begin_download(&mut self, generation: u64) -> bool {
        if generation != self.generation || self.state.status != "available" || !self.is_auto() {
            return false;
        }
        self.state.status = "downloading";
        self.state.progress_percent = Some(0);
        self.state.notify_pending = false;
        true
    }

    /// `/update` replaced the program with `version` while the app runs: only a
    /// restart is left. False when there is nothing to offer.
    pub fn replaced(&mut self, version: &str, now: i64) -> bool {
        if self.installing || version == self.state.current_version {
            return false;
        }
        if self.in_place && self.state.available_version.as_deref() == Some(version) {
            return true;
        }
        // Whatever was being checked or downloaded is overtaken.
        self.generation += 1;
        self.staged = None;
        self.in_place = true;
        self.save();
        self.state.status = "ready";
        self.state.error = None;
        self.state.progress_percent = Some(100);
        self.state.available_version = Some(version.into());
        self.state.release_url = release_page(version);
        self.refresh_notify(now);
        true
    }

    pub fn is_installing(&self) -> bool {
        self.installing
    }

    /// The update to download for this generation, while it is downloading.
    pub fn download_target(&self, generation: u64) -> Option<&P> {
        if generation != self.generation || self.state.status != "downloading" {
            return None;
        }
        self.staged
            .as_ref()
            .filter(|s| s.generation == generation)
            .map(|s| &s.update)
    }

    /// Progress; true when the page should hear about it (whole percent moved).
    pub fn download_progress(&mut self, generation: u64, percent: u8) -> bool {
        if generation != self.generation || self.state.status != "downloading" {
            return false;
        }
        let percent = percent.min(100);
        if self.state.progress_percent == Some(percent) {
            return false;
        }
        self.state.progress_percent = Some(percent);
        true
    }

    /// A download finished. Its verified bytes are staged only when this is
    /// still the current generation; a stale download is dropped whole.
    pub fn finish_download(
        &mut self,
        generation: u64,
        result: Result<B, String>,
        now: i64,
    ) -> bool {
        if generation != self.generation || self.state.status != "downloading" {
            return false;
        }
        let result = result.and_then(|bytes| {
            match self.staged.as_mut().filter(|s| s.generation == generation) {
                Some(staged) => {
                    staged.bytes = Some(bytes);
                    Ok(())
                }
                None => Err(GONE.to_string()),
            }
        });
        match result {
            Ok(()) => {
                self.state.status = "ready";
                self.state.progress_percent = Some(100);
            }
            Err(err) => {
                self.state.status = "error";
                self.state.progress_percent = None;
                self.state.error = Some(err);
            }
        }
        self.refresh_notify(now);
        true
    }

    pub fn remind_later(&mut self, now: i64) {
        self.settings.remind_later_until = Some(now + REMIND_LATER_MS);
        self.save();
        self.state.notify_pending = false;
    }

    pub fn dismiss(&mut self) {
        if let Some(v) = &self.state.available_version {
            self.handled_version = Some(v.clone());
        }
        self.state.notify_pending = false;
    }

    /// Whether the page should raise the notification for the current state.
    pub fn refresh_notify(&mut self, now: i64) {
        self.state.notify_pending = should_notify(
            self.state.status,
            self.state.available_version.as_deref(),
            self.settings.remind_later_until,
            self.handled_version.as_deref(),
            now,
        );
    }

    /// "Update now". Auto installs act once the download is staged, taking
    /// the staged update + bytes with them; notify installs open the release
    /// page. Either way the version is handled.
    pub fn install(&mut self) -> InstallAction<(P, B)> {
        if self.installing {
            return InstallAction::Nothing;
        }
        let action = match (self.is_auto(), self.state.status) {
            (_, "ready") if self.in_place => {
                self.installing = true;
                InstallAction::Restart
            }
            (true, "ready") => {
                let staged = self
                    .staged
                    .take()
                    .filter(|s| s.generation == self.generation)
                    .and_then(|s| s.bytes.map(|bytes| (s.update, bytes)));
                match staged {
                    Some(staged) => {
                        self.installing = true;
                        InstallAction::InstallAndRestart(staged)
                    }
                    None => {
                        self.install_failed(GONE.into());
                        return InstallAction::Nothing;
                    }
                }
            }
            (false, "available") => match &self.state.release_url {
                Some(url) => InstallAction::OpenPage(url.clone()),
                None => InstallAction::Nothing,
            },
            _ => InstallAction::Nothing,
        };
        if self.installing {
            let saved = self.try_save();
            // No hand-over while the file may keep the way back. A restart is
            // not held up: `/update` has already put the other version in place.
            if saved.is_err()
                && matches!(action, InstallAction::InstallAndRestart(_))
                && self.may_hold_way_back()
            {
                self.install_failed(NOT_SAVED.into());
                return InstallAction::Nothing;
            }
        }
        if !matches!(action, InstallAction::Nothing) {
            self.dismiss();
        }
        action
    }

    /// The install itself failed after "ready": surface it, start over.
    pub fn install_failed(&mut self, err: String) {
        self.installing = false;
        self.save();
        self.generation += 1;
        self.staged = None;
        self.state.status = "error";
        self.state.progress_percent = None;
        self.state.error = Some(err);
        self.state.notify_pending = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_is_strict() {
        assert_eq!(normalize(None), UpdateSettings::default());
        let s = normalize(Some(
            &json!({"channel": "preview", "lastCheckedAt": 5, "remindLaterUntil": -1}),
        ));
        assert_eq!(s.channel, Channel::Preview);
        assert_eq!(s.last_checked_at, Some(5));
        assert_eq!(s.remind_later_until, None);
        assert_eq!(
            normalize(Some(&json!({"channel": "nightly"}))).channel,
            Channel::Stable
        );
    }

    #[test]
    fn snooze_and_notify_rules() {
        let now = 1_000_000_000;
        assert!(is_snoozed(Some(now + 10), now));
        assert!(!is_snoozed(Some(now - 10), now));
        assert!(
            !is_snoozed(Some(now + REMIND_LATER_MS + 1), now),
            "a snooze past one interval is ignored"
        );
        assert!(should_notify("available", Some("0.2.0"), None, None, now));
        assert!(should_notify(
            "ready",
            Some("0.2.0"),
            Some(now - 1),
            None,
            now
        ));
        assert!(!should_notify(
            "downloading",
            Some("0.2.0"),
            None,
            None,
            now
        ));
        assert!(!should_notify("available", None, None, None, now));
        assert!(!should_notify(
            "available",
            Some("0.2.0"),
            None,
            Some("0.2.0"),
            now
        ));
        assert!(!should_notify(
            "available",
            Some("0.2.0"),
            Some(now + 5),
            None,
            now
        ));
    }

    const AUTO: (&str, Option<&str>) = ("auto", None);

    fn updater(dir: &std::path::Path) -> Updater {
        Updater::new(dir, "0.1.7".into(), AUTO)
    }

    #[test]
    fn state_shape_and_ring_switch_persist() {
        let dir = tempfile::tempdir().unwrap();
        let mut u: Updater = Updater::new(dir.path(), "0.1.7".into(), ("notify", Some("why")));
        let v = serde_json::to_value(u.state()).unwrap();
        assert_eq!(v["channel"], json!("stable"));
        assert_eq!(v["capability"], json!("notify"));
        assert_eq!(v["capabilityReason"], json!("why"));
        assert_eq!(v["currentVersion"], json!("0.1.7"));
        assert_eq!(v["status"], json!("idle"));
        assert_eq!(v["notifyPending"], json!(false));
        assert!(!u.set_channel("nightly"));
        assert!(!u.set_channel("stable"));
        assert!(u.set_channel("preview"));
        u.remind_later(1000);
        let again = updater(dir.path());
        assert_eq!(again.state().channel, Channel::Preview);
        assert_eq!(
            again.settings.remind_later_until,
            Some(1000 + REMIND_LATER_MS)
        );
        assert_eq!(u.install(), InstallAction::Nothing);
    }

    #[test]
    fn feeds_follow_phantombot_rings() {
        assert_eq!(
            feed(Channel::Stable, None),
            Feed::Url(
                url::Url::parse(
                    "https://github.com/phantomyard/phantombot/releases/latest/download/phantomyard-update.json"
                )
                .unwrap()
            )
        );
        assert_eq!(feed(Channel::Preview, None), Feed::NewestRelease);
        // The test override must be https; anything else falls back.
        let o = "https://github.com/someone/scratch/releases/download/feed/latest.json";
        assert_eq!(
            feed(Channel::Stable, Some(o)),
            Feed::Url(url::Url::parse(o).unwrap())
        );
        for bad in [
            "http://evil.example/latest.json",
            "file:///tmp/latest.json",
            "nonsense",
            "",
        ] {
            assert_eq!(
                feed(Channel::Preview, Some(bad)),
                Feed::NewestRelease,
                "{bad}"
            );
        }
    }

    #[test]
    fn preview_takes_the_newest_release_with_the_manifest() {
        let manifest =
            serde_json::json!([{"name": "phantomyard-update.json"}, {"name": "SHA256SUMS"}]);
        let bare = serde_json::json!([{"name": "SHA256SUMS"}]);
        let releases = serde_json::json!([
            {"tag_name": "v1.1.560", "draft": true, "assets": manifest},
            {"tag_name": "app-v0.1.9", "draft": false, "assets": manifest},
            {"tag_name": "v1.1.559-rc1", "draft": false, "assets": manifest},
            {"tag_name": "v1.1.558", "draft": false, "assets": bare},
            {"tag_name": "v1.1.557", "draft": false, "assets": manifest},
            {"tag_name": "v1.1.556", "draft": false, "assets": manifest},
        ]);
        assert_eq!(
            preview_feed_from_releases(&releases)
                .map(|u| u.to_string())
                .as_deref(),
            Some("https://github.com/phantomyard/phantombot/releases/download/v1.1.557/phantomyard-update.json")
        );
        // Nothing usable (or not a list) = no feed, never a guess.
        let none = serde_json::json!([{"tag_name": "v1.1.544", "draft": false, "assets": bare}]);
        assert_eq!(preview_feed_from_releases(&none), None);
        let limited = serde_json::json!({"message": "rate limited"});
        assert_eq!(preview_feed_from_releases(&limited), None);
        // A missing draft flag is not "published".
        let unflagged = serde_json::json!([{"tag_name": "v1.1.557", "assets": manifest}]);
        assert_eq!(preview_feed_from_releases(&unflagged), None);
    }

    #[test]
    fn release_page_is_built_never_taken() {
        assert_eq!(
            release_page("1.1.557").as_deref(),
            Some("https://github.com/phantomyard/phantombot/releases/tag/v1.1.557")
        );
        for bad in ["0.1", "0.1.12-rc1", "0.1.12+x", "../../evil", "", "v0.1.12"] {
            assert_eq!(release_page(bad), None, "{bad}");
        }
    }

    #[test]
    fn check_due_survives_sleep_and_clock_skew() {
        let now = 10 * CHECK_INTERVAL_MS;
        assert!(is_check_due(None, now));
        assert!(is_check_due(Some(now - CHECK_INTERVAL_MS), now));
        assert!(!is_check_due(Some(now - CHECK_INTERVAL_MS + 1), now));
        assert!(is_check_due(Some(now + 5), now), "future stamp = due");
    }

    #[test]
    fn capability_rules() {
        let base = CapabilityInput {
            install: Install::Nsis,
            debug_build: false,
            has_pkexec: true,
            read_only_location: false,
        };
        for install in [Install::Nsis, Install::App, Install::AppImage, Install::Deb] {
            assert_eq!(
                capability(CapabilityInput { install, ..base }).0,
                "auto",
                "{install:?}"
            );
        }
        let notify = |input: CapabilityInput| {
            let (cap, reason) = capability(input);
            cap == "notify" && reason.is_some()
        };
        assert!(notify(CapabilityInput {
            debug_build: true,
            ..base
        }));
        assert!(notify(CapabilityInput {
            install: Install::Unbundled,
            ..base
        }));
        assert!(notify(CapabilityInput {
            install: Install::Other,
            ..base
        }));
        assert!(notify(CapabilityInput {
            install: Install::Deb,
            has_pkexec: false,
            ..base
        }));
        assert!(notify(CapabilityInput {
            install: Install::App,
            read_only_location: true,
            ..base
        }));
        // pkexec only matters to .deb, read-only only to macOS.
        assert_eq!(
            capability(CapabilityInput {
                install: Install::AppImage,
                has_pkexec: false,
                ..base
            })
            .0,
            "auto"
        );
        assert_eq!(
            capability(CapabilityInput {
                install: Install::Nsis,
                read_only_location: true,
                ..base
            })
            .0,
            "auto"
        );
    }

    #[test]
    fn probe_targets_match_the_published_manifest_keys() {
        assert_eq!(
            probe_target("linux", "x86_64").as_deref(),
            Some("linux-x86_64-appimage")
        );
        assert_eq!(
            probe_target("macos", "aarch64").as_deref(),
            Some("darwin-aarch64-app")
        );
        assert_eq!(
            probe_target("windows", "aarch64").as_deref(),
            Some("windows-aarch64-nsis")
        );
        assert_eq!(probe_target("freebsd", "x86_64"), None);
    }

    #[test]
    fn auto_flow_check_download_ready_install() {
        let dir = tempfile::tempdir().unwrap();
        let mut u = updater(dir.path());
        let g = u.begin_check().unwrap();
        assert_eq!(u.state().status, "checking");
        assert_eq!(u.begin_check(), None, "one check at a time");
        assert!(u.finish_check(g, Ok(Some(("0.1.9".into(), ()))), 50));
        assert_eq!(u.state().status, "available");
        assert_eq!(u.state().last_checked_at, Some(50));
        assert_eq!(
            u.state().release_url.as_deref(),
            Some("https://github.com/phantomyard/phantombot/releases/tag/v0.1.9")
        );
        assert!(u.state().notify_pending);
        assert_eq!(u.install(), InstallAction::Nothing, "not downloaded yet");
        assert!(u.begin_download(g));
        assert!(!u.state().notify_pending, "no nagging mid-download");
        assert!(u.download_progress(g, 40));
        assert!(!u.download_progress(g, 40), "same percent is not news");
        assert_eq!(u.begin_check(), None, "no check over a download");
        assert!(u.finish_download(g, Ok(()), 60));
        assert_eq!(u.state().status, "ready");
        assert!(u.state().notify_pending);
        assert_eq!(u.install(), InstallAction::InstallAndRestart(((), ())));
        assert!(!u.state().notify_pending);
        u.install_failed("disk full".into());
        assert_eq!(u.state().status, "error");
        assert!(
            u.begin_check().is_some(),
            "an install failure can be retried"
        );
        // lastCheckedAt survives a restart.
        assert_eq!(updater(dir.path()).state().last_checked_at, Some(50));
    }

    #[test]
    fn a_second_install_while_one_is_in_flight_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let mut u = updater(dir.path());
        let g = u.begin_check().unwrap();
        assert!(u.finish_check(g, Ok(Some(("0.1.9".into(), ()))), 1));
        assert!(u.begin_download(g));
        assert!(u.finish_download(g, Ok(()), 2));
        assert_eq!(u.install(), InstallAction::InstallAndRestart(((), ())));
        // Pressed again while the first install runs (pkexec prompt up).
        assert_eq!(u.install(), InstallAction::Nothing);
        assert_eq!(u.state().status, "ready", "no error over a live install");
        assert_eq!(u.state().error, None);
        assert_eq!(u.begin_check(), None, "no check over a live install");
        assert!(
            !u.set_channel("preview"),
            "no ring switch over a live install"
        );
        // A real failure releases the latch and can be retried.
        u.install_failed("disk full".into());
        assert_eq!(u.state().status, "error");
        assert!(u.begin_check().is_some());
    }

    #[test]
    fn notify_flow_opens_the_pinned_page_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut u: Updater = Updater::new(dir.path(), "0.1.7".into(), ("notify", Some("r")));
        let g = u.begin_check().unwrap();
        u.finish_check(g, Ok(Some(("0.1.9".into(), ()))), 1);
        assert!(!u.begin_download(g), "notify installs never download");
        assert_eq!(
            u.install(),
            InstallAction::OpenPage(
                "https://github.com/phantomyard/phantombot/releases/tag/v0.1.9".into()
            )
        );
        assert!(!u.state().notify_pending);
        u.refresh_notify(2);
        assert!(!u.state().notify_pending, "handled for the session");
    }

    #[test]
    fn up_to_date_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut u = updater(dir.path());
        let g = u.begin_check().unwrap();
        u.finish_check(g, Ok(None), 7);
        assert_eq!(u.state().status, "up-to-date");
        assert!(!u.state().notify_pending);
        let g = u.begin_check().unwrap();
        u.finish_check(g, Err("offline".into()), 8);
        assert_eq!(u.state().status, "error");
        assert_eq!(u.state().error.as_deref(), Some("offline"));
        assert_eq!(
            u.state().last_checked_at,
            Some(7),
            "a failed check is not a check"
        );
    }

    #[test]
    fn ring_switch_drops_in_flight_results() {
        let dir = tempfile::tempdir().unwrap();
        let mut u = updater(dir.path());
        let g = u.begin_check().unwrap();
        u.finish_check(g, Ok(Some(("0.1.9".into(), ()))), 1);
        assert!(u.begin_download(g));
        assert!(u.set_channel("preview"));
        assert_eq!(u.state().status, "idle");
        assert!(!u.download_progress(g, 50));
        assert!(
            !u.finish_download(g, Ok(()), 2),
            "old ring's download is dropped"
        );
        assert_eq!(u.state().status, "idle");
        let g2 = u.begin_check().unwrap();
        assert!(
            !u.finish_check(g, Ok(Some(("0.2.0".into(), ()))), 3),
            "stale check dropped"
        );
        assert!(u.finish_check(g2, Ok(None), 3));
        assert_eq!(u.state().status, "up-to-date");
    }

    #[test]
    fn only_the_way_back_to_stable_offers_an_older_version() {
        let v = |s: &str| semver::Version::parse(s).unwrap();
        for back in [false, true] {
            assert!(offers(&v("1.1.9"), &v("1.1.10"), back));
            assert!(!offers(&v("1.1.9"), &v("1.1.9"), back));
        }
        assert!(offers(&v("1.1.10"), &v("1.1.9"), true));
        assert!(!offers(&v("1.1.10"), &v("1.1.9"), false));
    }

    #[test]
    fn the_way_back_lasts_until_the_app_is_on_stable() {
        let dir = tempfile::tempdir().unwrap();
        // A Preview build put there by hand, on the default ring: left alone.
        assert!(!updater(dir.path()).back_to_stable());

        let mut u = updater(dir.path());
        assert!(u.set_channel("preview"));
        assert!(!u.back_to_stable());
        assert!(u.set_channel("stable"));
        assert!(u.back_to_stable());

        // Offered, not installed yet, or the check failed: a restart keeps it.
        let g = u.begin_check().unwrap();
        assert!(u.finish_check(g, Ok(Some(("0.1.6".into(), ()))), 1));
        assert_eq!(u.state().available_version.as_deref(), Some("0.1.6"));
        let mut u = updater(dir.path());
        assert!(u.back_to_stable());
        let g = u.begin_check().unwrap();
        assert!(u.finish_check(g, Err("offline".into()), 2));
        assert!(updater(dir.path()).back_to_stable());

        // On the stable build: done, also after a restart.
        let g = u.begin_check().unwrap();
        assert!(u.finish_check(g, Ok(None), 3));
        assert!(!u.back_to_stable());
        assert!(!updater(dir.path()).back_to_stable());

        // Changing one's mind takes it back as well.
        assert!(u.set_channel("preview"));
        assert!(u.set_channel("stable"));
        assert!(u.set_channel("preview"));
        assert!(!updater(dir.path()).back_to_stable());
    }

    /// #1287 review (Kai): the permission belongs to the build that was
    /// switched, so an installed way back cannot lead to a second one.
    #[test]
    fn the_way_back_ends_when_another_version_runs() {
        let dir = tempfile::tempdir().unwrap();
        let run = |v: &str| -> Updater { Updater::new(dir.path(), v.into(), AUTO) };
        let mut u = run("1.1.577");
        assert!(u.set_channel("preview"));
        assert!(u.set_channel("stable"));
        let g = u.begin_check().unwrap();
        assert!(u.finish_check(g, Ok(Some(("1.1.575".into(), ()))), 1));

        // Restarted before installing: still the switched build.
        assert!(run("1.1.577").back_to_stable());
        // Installed: over before the first check, wherever the feed points.
        assert!(!run("1.1.575").back_to_stable());
        // And over for good, also when that version comes back later.
        assert!(!run("1.1.577").back_to_stable());

        // A file that still names a build only counts on Stable.
        let file = dir.path().join(SETTINGS_FILE);
        let named =
            |channel: &str| serde_json::json!({"channel": channel, "backToStableFrom": "1.1.577"});
        store::write_json(&file, &named("preview")).unwrap();
        assert!(!run("1.1.577").back_to_stable());
        store::write_json(&file, &named("stable")).unwrap();
        assert!(run("1.1.577").back_to_stable());
    }

    /// #1287 review (Kai): the Stable that gets installed may predate the
    /// setting and quit without ever writing the file. Reinstalling the same
    /// Preview must then not find the permission still there.
    #[test]
    fn installing_uses_up_the_way_back_unless_it_fails() {
        let dir = tempfile::tempdir().unwrap();
        let run = |v: &str| -> Updater { Updater::new(dir.path(), v.into(), AUTO) };
        let ready = |u: &mut Updater| {
            let g = u.begin_check().unwrap();
            assert!(u.finish_check(g, Ok(Some(("1.1.574".into(), ()))), 1));
            assert!(u.begin_download(g));
            assert!(u.finish_download(g, Ok(()), 2));
        };
        let mut u = run("1.1.577");
        assert!(u.set_channel("preview"));
        assert!(u.set_channel("stable"));
        ready(&mut u);
        assert!(run("1.1.577").back_to_stable(), "downloaded, not installed");

        // A failed install can be tried again, also after a restart.
        assert_eq!(u.install(), InstallAction::InstallAndRestart(((), ())));
        u.install_failed("no password given".into());
        assert!(u.back_to_stable());
        let mut u = run("1.1.577");
        assert!(u.back_to_stable());

        // Installed. No run of 1.1.574 here: it leaves the file as it is.
        ready(&mut u);
        assert_eq!(u.install(), InstallAction::InstallAndRestart(((), ())));
        assert!(!run("1.1.577").back_to_stable());
        u.remind_later(3);
        assert!(!run("1.1.577").back_to_stable(), "a later save");

        // The same when `/update` put the older version in place.
        let mut u = run("1.1.577");
        assert!(u.set_channel("preview"));
        assert!(u.set_channel("stable"));
        assert!(u.replaced("1.1.574", 4));
        assert!(!run("1.1.577").back_to_stable());
    }

    /// The way back must be off the disk before the installer starts. When that
    /// cannot be saved nothing is installed, and it can be tried again.
    #[test]
    fn no_install_while_the_way_back_cannot_be_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let run = || -> Updater { Updater::new(dir.path(), "1.1.577".into(), AUTO) };
        // A directory in the place of the temporary file: every save fails and
        // the settings file stays as it was (also when run as root).
        let block = dir.path().join(SETTINGS_FILE).with_extension("json.tmp");
        let ready = |u: &mut Updater| {
            let g = u.begin_check().unwrap();
            assert!(u.finish_check(g, Ok(Some(("1.1.574".into(), ()))), 1));
            assert!(u.begin_download(g));
            assert!(u.finish_download(g, Ok(()), 2));
        };
        let mut u = run();
        assert!(u.set_channel("preview"));
        assert!(u.set_channel("stable"));
        ready(&mut u);

        std::fs::create_dir(&block).unwrap();
        assert_eq!(u.install(), InstallAction::Nothing);
        assert!(!u.is_installing());
        assert_eq!(u.state().status, "error");
        assert_eq!(u.state().error.as_deref(), Some(NOT_SAVED));
        assert!(u.back_to_stable() && run().back_to_stable());

        // Preview chosen, but not saved: only the file still has the way back.
        let mut p = run();
        assert!(p.set_channel("preview"));
        ready(&mut p);
        assert_eq!(p.install(), InstallAction::Nothing);

        // The file cannot even be read (a directory in its place, for root's
        // sake): it may still hold the way back, and here it does.
        let file = dir.path().join(SETTINGS_FILE);
        let aside = dir.path().join("aside");
        std::fs::rename(&file, &aside).unwrap();
        std::fs::create_dir(&file).unwrap();
        ready(&mut p);
        assert_eq!(p.install(), InstallAction::Nothing);
        assert_eq!(p.state().error.as_deref(), Some(NOT_SAVED));
        std::fs::remove_dir(&file).unwrap();
        // No file at all holds nothing, so that install goes ahead.
        ready(&mut p);
        assert_eq!(p.install(), InstallAction::InstallAndRestart(((), ())));
        std::fs::rename(&aside, &file).unwrap();
        assert!(run().back_to_stable());

        // Saving works again: the retry installs and uses it up.
        std::fs::remove_dir(&block).unwrap();
        ready(&mut u);
        assert_eq!(u.install(), InstallAction::InstallAndRestart(((), ())));
        assert!(!run().back_to_stable());

        // Without a way back a failed save holds up nothing.
        let mut u = run();
        ready(&mut u);
        std::fs::create_dir(&block).unwrap();
        assert_eq!(u.install(), InstallAction::InstallAndRestart(((), ())));
    }

    /// #848 review (Kai): Stable check held, switch to Preview, Preview
    /// downloads and reaches "ready", THEN the old Stable check returns
    /// "up to date". The stale result must not touch the staged download.
    #[test]
    fn stale_check_cannot_wipe_a_newer_staged_download() {
        let dir = tempfile::tempdir().unwrap();
        let mut u: Updater<&str, Vec<u8>> = Updater::new(dir.path(), "0.1.7".into(), AUTO);
        let stable = u.begin_check().unwrap();
        assert!(u.set_channel("preview"));
        let preview = u.begin_check().unwrap();
        assert!(u.finish_check(preview, Ok(Some(("0.2.0".into(), "preview-update"))), 1));
        assert!(u.begin_download(preview));
        assert_eq!(u.download_target(preview), Some(&"preview-update"));
        assert_eq!(
            u.download_target(stable),
            None,
            "old ring gets nothing to download"
        );
        assert!(u.finish_download(preview, Ok(vec![1, 2, 3]), 2));
        assert_eq!(u.state().status, "ready");

        // The held Stable results land now, both shapes, plus a stale download.
        assert!(!u.finish_check(stable, Ok(None), 3));
        assert!(!u.finish_check(stable, Ok(Some(("0.1.9".into(), "stable-update"))), 3));
        assert!(!u.finish_check(stable, Err("offline".into()), 3));
        assert!(!u.finish_download(stable, Ok(vec![9]), 3));
        assert_eq!(u.state().status, "ready");
        assert_eq!(u.state().progress_percent, Some(100));

        assert_eq!(
            u.install(),
            InstallAction::InstallAndRestart(("preview-update", vec![1, 2, 3])),
            "Update now installs the Preview download"
        );
    }

    /// A ring switch drops the old ring's staged update and its bytes, and a
    /// "ready" whose artifact vanished fails loudly instead of installing.
    #[test]
    fn ring_switch_drops_the_staged_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let mut u: Updater<&str, Vec<u8>> = Updater::new(dir.path(), "0.1.7".into(), AUTO);
        let g = u.begin_check().unwrap();
        assert!(u.finish_check(g, Ok(Some(("0.1.9".into(), "stable-update"))), 1));
        assert!(u.begin_download(g));
        assert!(u.set_channel("preview"));
        assert_eq!(u.download_target(g), None);
        assert!(
            !u.finish_download(g, Ok(vec![1]), 2),
            "old download dropped"
        );
        assert_eq!(u.install(), InstallAction::Nothing);
        assert_eq!(
            u.state().status,
            "idle",
            "nothing staged, nothing to install"
        );
        assert!(u.staged.is_none());
    }

    /// The pubkey baked into every build must belong to the key in the
    /// release-signing secrets. A mismatch would make every published update
    /// fail verification, forever, on every install that has this key. The
    /// fixture was signed with that private key (`tauri signer sign`).
    #[test]
    fn built_in_pubkey_verifies_the_release_key() {
        use base64::Engine;
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let b64 = |s: &str| {
            String::from_utf8(
                base64::engine::general_purpose::STANDARD
                    .decode(s.trim())
                    .unwrap(),
            )
            .unwrap()
        };
        let pubkey = b64(conf["plugins"]["updater"]["pubkey"].as_str().unwrap());
        assert!(
            pubkey.contains("minisign public key: D9BAB9EBD40EDFEB"),
            "{pubkey}"
        );
        let key = minisign_verify::PublicKey::from_base64(pubkey.lines().nth(1).unwrap()).unwrap();
        let sig = minisign_verify::Signature::decode(&b64(include_str!(
            "../tests/fixtures/updater-key-check.txt.sig"
        )))
        .unwrap();
        let data = include_bytes!("../tests/fixtures/updater-key-check.txt");
        key.verify(data, &sig, false)
            .expect("release key signed the fixture");
        let mut tampered = data.to_vec();
        tampered[0] ^= 1;
        assert!(key.verify(&tampered, &sig, false).is_err());
    }

    #[test]
    fn a_program_replaced_from_outside_only_needs_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut u: Updater = Updater::new(dir.path(), "1.1.20".into(), ("auto", None));
        assert!(!u.replaced("1.1.20", 0), "this version again");
        // It overtakes a check that is still out.
        let old = u.begin_check().unwrap();
        assert!(u.replaced("1.1.21", 0));
        assert!(!u.finish_check(old, Ok(None), 0));
        assert_eq!(u.state().status, "ready");
        assert!(u.state().notify_pending);
        u.dismiss();
        u.refresh_notify(0);
        assert!(
            u.replaced("1.1.21", 0) && !u.state().notify_pending,
            "told once"
        );
        assert!(!u.set_channel("preview"));
        assert_eq!(u.install(), InstallAction::Restart);
        assert_eq!(u.install(), InstallAction::Nothing);
    }

    #[test]
    fn the_copy_in_the_users_folder_needs_no_password_tool() {
        let input = CapabilityInput {
            install: Install::HomeCopy,
            debug_build: false,
            has_pkexec: false,
            read_only_location: false,
        };
        assert_eq!(capability(input), ("auto", None));
    }
}
