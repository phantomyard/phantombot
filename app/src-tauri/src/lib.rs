//! phantomyard-ai: the PhantomChat desktop app with Electron replaced by Tauri.
//!
//! The UI is the PhantomChat PWA, loaded unchanged from chat.phantomyard.ai
//! (it is GPL-3 and lives in the phantomchat repo; this app only loads it).
//! The page talks to the desktop through `window.phantomchatDesktop`
//! (src/api.js), the same API the Electron preload exposed. The phantombot
//! engine runs in this process (host.rs), opened on first use.
//!
//! This file is the Electron main process's job: window, tray, presence,
//! permission prompts and the command surface. Policy lives in the modules,
//! which are unit-tested without Tauri.

mod acl;
mod bridge;
mod clipboard;
mod diagnostics;
mod front;
#[cfg(target_os = "linux")]
mod home_copy;
mod host;
mod keystore;
mod methods;
mod notification;
#[cfg(target_os = "macos")]
mod notify_mac;
mod permissions;
mod presence;
mod prompt;
mod store;
mod update;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};

use phantomyard_engine::{
    channels::hosted,
    desktop::switch::{self, Switch},
    engine::dispatch::HostEvent,
    migrate::detect::Roots,
};
use serde_json::{json, Value};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    webview::{NewWindowResponse, PermissionKind, PermissionResponse},
    AppHandle, Emitter, Manager, RunEvent, Webview, WebviewUrl, WebviewWindowBuilder, WindowEvent,
};
use url::Url;

use crate::{
    bridge::{desktop_fallback, external_link, frontend_url, is_app_url, node_platform},
    diagnostics::Logger,
    host::{check_request, failure, HostClient, HostOptions},
    permissions::{Decision, PermissionSettings},
    presence::{PresenceCapability, PresenceSettings},
    prompt::PromptChoice,
    update::{InstallAction, Updater},
};

pub const IDENTIFIER: &str = "ai.phantomyard.desktop";
use presence::APP_NAME;
const MAIN: &str = "main";
const API_JS: &str = include_str!("api.js");
const NOT_AVAILABLE: &str = "not available to this page";

struct AppState {
    data_dir: PathBuf,
    frontend: Url,
    host: OnceLock<HostClient>,
    /// Moving in from the Electron app.
    switch: Arc<Switch>,
    permissions: Mutex<PermissionSettings>,
    presence: Mutex<PresenceSettings>,
    capability: Mutex<PresenceCapability>,
    /// Update state AND the staged update + verified bytes, under one lock
    /// so a stale check can never touch a newer download (see update.rs).
    updater: Mutex<AppUpdater>,
    /// A real quit: a closed window no longer hides to the tray.
    quitting: AtomicBool,
    /// A native permission prompt is open (see `on_permission`).
    prompting: AtomicBool,
    /// In-app prompts waiting for the page's answer, by id.
    prompts: Mutex<HashMap<String, tokio::sync::oneshot::Sender<PromptChoice>>>,
    /// In-app Allows waiting for the native request (see prompt.rs).
    grants: Mutex<prompt::Grants>,
    /// Files and images the last paste offered (see clipboard.rs).
    paste: Mutex<clipboard::Offer>,
    host_stopped: AtomicBool,
    logger: Arc<Logger>,
}

type AppUpdater = Updater<tauri_plugin_updater::Update, Vec<u8>>;

/// The file this program was started from, asked once at the start: after an
/// update has replaced the file Linux answers with another name.
fn own_program() -> &'static Path {
    static PROGRAM: OnceLock<PathBuf> = OnceLock::new();
    PROGRAM.get_or_init(|| std::env::current_exe().unwrap_or_default())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The bridge, built on first use: the app key comes from the OS keystore,
/// which can block, so never on the main thread.
fn ensure_host(app: &AppHandle) -> HostClient {
    let state = app.state::<AppState>();
    state
        .host
        .get_or_init(|| {
            let events = app.clone();
            let logger = state.logger.clone();
            HostClient::new(HostOptions {
                root: state.data_dir.join("phantombot"),
                data: state.data_dir.clone(),
                app_key: keystore::app_key(),
                switch: Some(state.switch.clone()),
                listen: Some(Arc::new(hosted::listen)),
                on_event: Arc::new(move |event| {
                    let payload = match event {
                        HostEvent::Turn { turn_id, data } => {
                            #[cfg(target_os = "linux")]
                            home_copy::turn_seen();
                            json!({"turnId": turn_id, "event": data})
                        }
                        HostEvent::Channel { persona, data } => {
                            json!({"persona": persona, "phantomchat": data})
                        }
                    };
                    let _ = events.emit_to(MAIN, "desktop:phantombot-event", payload);
                }),
                on_log: Arc::new(move |line: &str| logger.write("I", "phantombot", line)),
            })
        })
        .clone()
}

fn from_app(webview: &Webview, state: &AppState) -> bool {
    webview.label() == MAIN
        && webview
            .url()
            .map(|url| is_app_url(&url, &state.frontend))
            .unwrap_or(false)
}

// ─── Commands: keep in lockstep with src/api.js ────────────────────────────

#[tauri::command]
fn desktop_get_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
fn desktop_get_platform() -> &'static str {
    node_platform()
}

#[tauri::command]
fn desktop_open_external(
    app: AppHandle,
    webview: Webview,
    state: tauri::State<AppState>,
    url: Value,
) {
    if !from_app(&webview, &state) {
        return;
    }
    if let Some(url) = url.as_str().and_then(external_link) {
        use tauri_plugin_opener::OpenerExt;
        let _ = app.opener().open_url(url.as_str(), None::<&str>);
    }
}

fn publish_update(app: &AppHandle, state: &update::UpdateState) {
    let _ = app.emit_to(MAIN, "desktop:update-state", state);
}

/// The `phantombot` command of an app without an installer. Best effort: the
/// app itself does not need it.
#[cfg(unix)]
fn link_commands(logger: &Logger) {
    use phantomyard_engine::desktop::command_links;
    use tauri::utils::{config::BundleType, platform::bundle_type};
    let own_file = matches!(
        bundle_type(),
        Some(BundleType::App | BundleType::Dmg | BundleType::AppImage)
    );
    if cfg!(debug_assertions) || !own_file {
        return;
    }
    let appimage = std::env::var("APPIMAGE").ok();
    let exe = std::env::current_exe().unwrap_or_default();
    let Some(program) = command_links::program(appimage.as_deref(), &exe) else {
        return;
    };
    let env = |name: &str| std::env::var(name).ok();
    match command_links::ensure(&program, &phantomyard_engine::paths::home(), &env) {
        Ok(made) if made.is_empty() => {}
        Ok(made) => logger.write("I", "commands", &format!("linked {}", made.join(", "))),
        Err(err) => logger.write("W", "commands", &format!("not linked: {err}")),
    }
}

/// What this install can do about updates (see update::capability).
fn update_capability() -> (&'static str, Option<&'static str>) {
    use tauri::utils::{config::BundleType, platform::bundle_type};
    let install = match bundle_type() {
        None => update::Install::Unbundled,
        Some(BundleType::Nsis) => update::Install::Nsis,
        Some(BundleType::App) | Some(BundleType::Dmg) => update::Install::App,
        Some(BundleType::AppImage) => update::Install::AppImage,
        #[cfg(target_os = "linux")]
        Some(BundleType::Deb) if home_copy::running() => update::Install::HomeCopy,
        Some(BundleType::Deb) => update::Install::Deb,
        Some(_) => update::Install::Other,
    };
    let exe = std::env::current_exe().unwrap_or_default();
    let exe = exe.to_string_lossy();
    update::capability(update::CapabilityInput {
        install,
        debug_build: cfg!(debug_assertions),
        has_pkexec: on_path("pkexec"),
        read_only_location: cfg!(target_os = "macos")
            && (exe.starts_with("/Volumes/") || exe.contains("/AppTranslocation/")),
    })
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

/// The ring's manifest URL. Preview reads the releases list (update.rs FEED);
/// any failure is a failed check, never a fallback to some other feed.
async fn resolve_feed(channel: update::Channel) -> Result<url::Url, String> {
    let override_feed = std::env::var(update::FEED_OVERRIDE_ENV).ok();
    match update::feed(channel, override_feed.as_deref()) {
        update::Feed::Url(url) => Ok(url),
        update::Feed::NewestRelease => {
            // Same TLS stack as tauri-plugin-updater (rustls + ring), set up
            // the way it does (updater.rs, same call), so this adds no second
            // HTTP/TLS stack. Deprecated in rustls only for lacking
            // post-quantum key exchange, which the updater shares.
            if rustls::crypto::CryptoProvider::get_default().is_none() {
                #[allow(deprecated)]
                let _ = rustls::crypto::ring::default_provider().install_default();
            }
            let client = reqwest::Client::builder()
                .user_agent(concat!("phantomyard-desktop/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|e| e.to_string())?;
            let response = client
                .get(update::RELEASES_API)
                .header("accept", "application/vnd.github+json")
                .send()
                .await
                .map_err(|e| format!("cannot read releases: {e}"))?;
            if !response.status().is_success() {
                return Err(format!("cannot read releases: HTTP {}", response.status()));
            }
            let body = response.bytes().await.map_err(|e| e.to_string())?;
            let releases: serde_json::Value =
                serde_json::from_slice(&body).map_err(|e| format!("bad releases list: {e}"))?;
            update::preview_feed_from_releases(&releases)
                .ok_or_else(|| "no preview release carries a Phantomyard update yet".to_string())
        }
    }
}

fn updater_for(
    app: &AppHandle,
    feed: url::Url,
    auto: bool,
    back_to_stable: bool,
) -> Result<tauri_plugin_updater::Updater, String> {
    use tauri_plugin_updater::UpdaterExt;
    let mut builder = app
        .updater_builder()
        .endpoints(vec![feed])
        .map_err(|e| e.to_string())?
        .timeout(Duration::from_secs(30))
        .version_comparator(move |current, release| {
            update::offers(&current, &release.version, back_to_stable)
        });
    if !auto {
        // Notify-only: ask with a key the manifest has, we only want the version.
        if let Some(target) = update::probe_target(std::env::consts::OS, std::env::consts::ARCH) {
            builder = builder.target(target);
        }
    }
    #[cfg(target_os = "linux")]
    if home_copy::running() {
        builder = builder.target(home_copy::UPDATE_TARGET);
    }
    builder.build().map_err(|e| e.to_string())
}

/// One check on the current ring; an auto install then downloads in the
/// background and reports "ready". Never holds the updater lock across I/O.
async fn run_update_check(app: AppHandle) {
    let state = app.state::<AppState>();
    let (generation, channel, auto, back_to_stable) = {
        let mut updater = state.updater.lock().unwrap();
        let Some(generation) = updater.begin_check() else {
            return;
        };
        publish_update(&app, updater.state());
        (
            generation,
            updater.channel(),
            updater.is_auto(),
            updater.back_to_stable(),
        )
    };
    let found = match resolve_feed(channel)
        .await
        .and_then(|feed| updater_for(&app, feed, auto, back_to_stable))
    {
        Ok(checker) => checker.check().await.map_err(|e| e.to_string()),
        Err(err) => Err(err),
    };
    if let Err(err) = &found {
        state
            .logger
            .write("W", "update", &format!("check failed: {err}"));
    }
    let found = found.map(|u| u.map(|u| (u.version.clone(), u)));
    let download = {
        // Generation check, state and staged update change together.
        let mut updater = state.updater.lock().unwrap();
        if !updater.finish_check(generation, found, now_ms()) {
            return;
        }
        let download = updater.begin_download(generation);
        publish_update(&app, updater.state());
        download
    };
    if download {
        download_update(app.clone(), generation).await;
    }
}

async fn download_update(app: AppHandle, generation: u64) {
    let state = app.state::<AppState>();
    let Some(update) = state
        .updater
        .lock()
        .unwrap()
        .download_target(generation)
        .cloned()
    else {
        return;
    };
    let mut received: u64 = 0;
    let progress_app = app.clone();
    // download() verifies the minisign signature before it returns bytes.
    let result = update
        .download(
            move |chunk, total| {
                received += chunk as u64;
                let Some(total) = total.filter(|t| *t > 0) else {
                    return;
                };
                let percent = ((received.min(total) * 100) / total) as u8;
                let state = progress_app.state::<AppState>();
                let mut updater = state.updater.lock().unwrap();
                if updater.download_progress(generation, percent) {
                    publish_update(&progress_app, updater.state());
                }
            },
            || {},
        )
        .await
        .map_err(|e| e.to_string());
    if let Err(err) = &result {
        state
            .logger
            .write("W", "update", &format!("download failed: {err}"));
    }
    let mut updater = state.updater.lock().unwrap();
    if updater.finish_download(generation, result, now_ms()) {
        publish_update(&app, updater.state());
    }
}

/// Stop the engine, install the staged update, restart. Windows never
/// returns: the plugin hands over to the NSIS installer and exits.
async fn install_update(app: AppHandle, update: tauri_plugin_updater::Update, bytes: Vec<u8>) {
    let state = app.state::<AppState>();
    state.quitting.store(true, Ordering::SeqCst);
    if let Some(host) = state.host.get().cloned() {
        if host.running() {
            host.shutdown(Duration::from_secs(5)).await;
        }
        state.host_stopped.store(true, Ordering::SeqCst);
    }
    state
        .logger
        .write("I", "update", &format!("installing {}", update.version));
    // Blocking: dpkg under pkexec waits for the password prompt, the copy in
    // the user's folder for the phantom to run on the new program.
    let result = tauri::async_runtime::spawn_blocking(move || {
        #[cfg(target_os = "linux")]
        if home_copy::running() {
            return home_copy::install(&bytes, &update.version);
        }
        update.install(bytes).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    match result {
        #[cfg(target_os = "linux")]
        Ok(()) if home_copy::running() => home_copy::restart(&app),
        Ok(()) => app.restart(),
        Err(err) => {
            state
                .logger
                .write("W", "update", &format!("install failed: {err}"));
            // The engine was stopped for the install: bring the app back to
            // a working state rather than leaving it half-quit.
            state.quitting.store(false, Ordering::SeqCst);
            state.host_stopped.store(false, Ordering::SeqCst);
            let mut updater = state.updater.lock().unwrap();
            updater.install_failed(format!("install failed: {err}"));
            publish_update(&app, updater.state());
        }
    }
}

#[tauri::command]
fn update_get_state(state: tauri::State<AppState>) -> update::UpdateState {
    state.updater.lock().unwrap().state().clone()
}

#[tauri::command]
async fn update_set_channel(app: AppHandle, channel: Value) -> update::UpdateState {
    let switched = {
        let state = app.state::<AppState>();
        let mut updater = state.updater.lock().unwrap();
        let switched = updater.set_channel(channel.as_str().unwrap_or_default());
        if switched {
            publish_update(&app, updater.state());
        }
        switched
    };
    // A ring switch is an explicit act: check now, not up to a day later.
    if switched {
        run_update_check(app.clone()).await;
    }
    app.state::<AppState>()
        .updater
        .lock()
        .unwrap()
        .state()
        .clone()
}

#[tauri::command]
async fn update_check_now(app: AppHandle) -> update::UpdateState {
    run_update_check(app.clone()).await;
    app.state::<AppState>()
        .updater
        .lock()
        .unwrap()
        .state()
        .clone()
}

#[tauri::command]
fn update_install_now(app: AppHandle, state: tauri::State<AppState>) -> bool {
    let action = {
        let mut updater = state.updater.lock().unwrap();
        let action = updater.install();
        publish_update(&app, updater.state());
        action
    };
    match action {
        InstallAction::Nothing => false,
        InstallAction::OpenPage(url) => {
            use tauri_plugin_opener::OpenerExt;
            app.opener().open_url(url, None::<&str>).is_ok()
        }
        InstallAction::Restart => {
            #[cfg(target_os = "linux")]
            home_copy::restart(&app);
            true
        }
        InstallAction::InstallAndRestart((update, bytes)) => {
            tauri::async_runtime::spawn(install_update(app.clone(), update, bytes));
            true
        }
    }
}

/// Background checks: once FIRST_CHECK_DELAY_SECS after launch if one is
/// due, then hourly ticks that check when a day has passed (sleep-safe).
fn schedule_update_checks(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(update::FIRST_CHECK_DELAY_SECS)).await;
        loop {
            let due = app
                .state::<AppState>()
                .updater
                .lock()
                .unwrap()
                .check_due(now_ms());
            if due {
                run_update_check(app.clone()).await;
            }
            tokio::time::sleep(Duration::from_secs(update::CHECK_TICK_SECS)).await;
        }
    });
}

#[tauri::command]
fn update_remind_later(app: AppHandle, state: tauri::State<AppState>) -> update::UpdateState {
    let mut updater = state.updater.lock().unwrap();
    updater.remind_later(now_ms());
    publish_update(&app, updater.state());
    updater.state().clone()
}

#[tauri::command]
fn update_dismiss(app: AppHandle, state: tauri::State<AppState>) -> update::UpdateState {
    let mut updater = state.updater.lock().unwrap();
    updater.dismiss();
    updater.refresh_notify(now_ms());
    publish_update(&app, updater.state());
    updater.state().clone()
}

fn save_permissions(state: &AppState, settings: &PermissionSettings) {
    let file = state.data_dir.join(permissions::PERMISSION_SETTINGS_FILE);
    if let Err(err) = store::write_json(&file, settings) {
        state
            .logger
            .write("W", "permissions", &format!("could not persist: {err}"));
    }
}

#[tauri::command]
fn permissions_get(state: tauri::State<AppState>) -> PermissionSettings {
    state.permissions.lock().unwrap().clone()
}

/// The renderer is untrusted input for our own config file: both arguments
/// are validated, and the returned state is the source of truth.
#[tauri::command]
fn permissions_set(
    state: tauri::State<AppState>,
    permission: Value,
    setting: Value,
) -> PermissionSettings {
    let mut settings = state.permissions.lock().unwrap();
    let (Some(permission), Some(setting)) = (
        permission
            .as_str()
            .filter(|p| permissions::is_valid_name(p)),
        setting
            .as_str()
            .and_then(permissions::PermissionSetting::parse),
    ) else {
        return settings.clone();
    };
    permissions::apply_setting(&mut settings, permission, setting);
    save_permissions(&state, &settings);
    settings.clone()
}

/// Atomic reset: grants for permissions the tab never lists go too.
#[tauri::command]
fn permissions_reset(state: tauri::State<AppState>) -> PermissionSettings {
    let mut settings = state.permissions.lock().unwrap();
    *settings = PermissionSettings::default();
    save_permissions(&state, &settings);
    settings.clone()
}

fn presence_state(state: &AppState) -> presence::PresenceState {
    presence::state(
        *state.presence.lock().unwrap(),
        state.capability.lock().unwrap().clone(),
    )
}

#[tauri::command]
fn presence_get(state: tauri::State<AppState>) -> presence::PresenceState {
    presence_state(&state)
}

#[tauri::command]
fn presence_set(
    app: AppHandle,
    state: tauri::State<AppState>,
    patch: Value,
) -> presence::PresenceState {
    {
        let mut settings = state.presence.lock().unwrap();
        presence::apply_patch(&mut settings, &patch);
        let file = state.data_dir.join(presence::PRESENCE_FILE);
        if let Err(err) = store::write_json(&file, &*settings) {
            state
                .logger
                .write("W", "presence", &format!("could not persist: {err}"));
        }
    }
    apply_start_at_login(&app);
    presence_state(&state)
}

/// The phantombot bridge: one general channel into the bundled engine, so a
/// new PWA feature needs no new desktop build.
#[tauri::command]
async fn phantombot_call(
    app: AppHandle,
    webview: Webview,
    method: Value,
    params: Option<Value>,
) -> Value {
    let state = app.state::<AppState>();
    if !from_app(&webview, &state) {
        return failure("forbidden", NOT_AVAILABLE);
    }
    let method = method.as_str().unwrap_or_default();
    match check_request(method, params, false) {
        Ok(params) => ensure_host(&app).call(method, params).await,
        Err(refused) => refused,
    }
}

/// The other page APIs (decisionModel, embeddings, voiceModels, localPersonas,
/// localTools): run by the engine with the page's positional arguments.
#[tauri::command]
async fn desktop_call(
    app: AppHandle,
    webview: Webview,
    method: Value,
    args: Option<Value>,
) -> Value {
    let state = app.state::<AppState>();
    let method = method.as_str().unwrap_or_default().to_string();
    if !from_app(&webview, &state) {
        return desktop_fallback(&method, NOT_AVAILABLE);
    }
    let args = args.filter(Value::is_array).unwrap_or_else(|| json!([]));
    let params = match check_request(&method, Some(json!({"args": args})), true) {
        Ok(params) => params,
        Err(refused) => {
            let message = refused["error"]["message"]
                .as_str()
                .unwrap_or("refused")
                .to_string();
            return desktop_fallback(&method, &message);
        }
    };
    let result = ensure_host(&app).call(&method, params).await;
    if result["ok"] == json!(true) {
        return result["value"].clone();
    }
    let message = result["error"]["message"]
        .as_str()
        .unwrap_or("phantombot is unavailable");
    desktop_fallback(&method, message)
}

/// Web Notifications for macOS WKWebView, which has none (see api.js).
/// Resolves true once the OS accepted the notification, so the shim can fire
/// `show` or `error` the way a real Notification would.
#[tauri::command]
async fn desktop_notify(
    app: AppHandle,
    webview: Webview,
    id: String,
    title: String,
    body: String,
    silent: Option<bool>,
) -> bool {
    let state = app.state::<AppState>();
    if !from_app(&webview, &state) || !notification::valid_id(&id) {
        return false;
    }
    let decision = permissions::resolve("notifications", true, &state.permissions.lock().unwrap());
    if decision != Decision::Allow {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        notify_mac::show(&id, &title, &body, silent.unwrap_or(false), move |ok| {
            let _ = tx.send(ok);
        });
        rx.await.unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        // The shim only installs where the webview lacks Notification
        // (macOS); this path is a plain banner with no lifecycle.
        let _ = (id, silent);
        use tauri_plugin_notification::NotificationExt;
        app.notification()
            .builder()
            .title(title)
            .body(body)
            .show()
            .is_ok()
    }
}

/// `Notification.close()` from the shim: remove that one notification from
/// Notification Center, shown or pending.
#[tauri::command]
fn desktop_notify_close(webview: Webview, state: tauri::State<AppState>, id: String) {
    if from_app(&webview, &state) && notification::valid_id(&id) {
        #[cfg(target_os = "macos")]
        notify_mac::close(&id);
    }
}

#[tauri::command]
async fn desktop_notify_permission(
    app: AppHandle,
    webview: Webview,
    ask: Option<bool>,
) -> &'static str {
    let state = app.state::<AppState>();
    if !from_app(&webview, &state) {
        return "denied";
    }
    let decision = permissions::resolve("notifications", true, &state.permissions.lock().unwrap());
    match decision {
        Decision::Allow => "granted",
        Decision::Deny => "denied",
        Decision::Prompt if !ask.unwrap_or(true) => "default",
        Decision::Prompt => {
            let choice = ask_in_app(&app, "show notifications").await;
            if remember(&state, "notifications", choice) {
                "granted"
            } else {
                "denied"
            }
        }
    }
}

#[tauri::command]
fn diag_heartbeat(state: tauri::State<AppState>, visible: bool, frame_wait_ms: u64) {
    state.logger.heartbeat(visible, frame_wait_ms);
}

// ─── Permissions ───────────────────────────────────────────────────────────

/// Electron's permission names, which permissions.json and the PWA's
/// Permissions tab use. Unknown kinds are denied.
fn permission_name(kind: PermissionKind) -> Option<(&'static str, &'static str)> {
    Some(match kind {
        PermissionKind::Microphone => ("media", "use your microphone"),
        PermissionKind::Camera => ("media", "use your camera"),
        PermissionKind::Geolocation => ("geolocation", "know your location"),
        PermissionKind::Notifications => ("notifications", "show notifications"),
        PermissionKind::ClipboardRead => ("clipboard-read", "read your clipboard"),
        PermissionKind::DisplayCapture => ("display-capture", "capture your screen"),
        PermissionKind::Midi => ("midi", "use MIDI devices"),
        PermissionKind::Sensors => ("sensors", "use motion sensors"),
        PermissionKind::MediaKeySystemAccess => ("mediaKeySystem", "play protected media"),
        PermissionKind::LocalFonts => ("local-fonts", "see your installed fonts"),
        PermissionKind::WindowManagement => ("window-management", "manage windows"),
        _ => return None,
    })
}

fn prompt_text(what: &str) -> String {
    format!(
        "{APP_NAME} wants to {what}.\n\nYou can change this later in Settings → Privacy & Security → Permissions."
    )
}

/// Linux: a GTK dialog run on the GTK main thread we are already on (the
/// permission callback is a WebKitGTK signal). rfd must NOT be used here: its
/// GTK backend runs dialogs on its own GTK thread and queues them on the
/// default main context, which is this thread, blocked waiting for the
/// answer. That deadlock froze the whole app on the first mic prompt.
#[cfg(target_os = "linux")]
fn ask_permission(app: &AppHandle, what: &str) -> PromptChoice {
    use gtk::prelude::*;
    const ALLOW: u16 = 1;
    const ALWAYS: u16 = 2;
    const DENY: u16 = 3;
    let parent = app
        .get_webview_window(MAIN)
        .and_then(|window| window.gtk_window().ok());
    let dialog = gtk::MessageDialog::new(
        parent.as_ref(),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        gtk::MessageType::Question,
        gtk::ButtonsType::None,
        &prompt_text(what),
    );
    dialog.set_title(APP_NAME);
    dialog.add_button("Deny", gtk::ResponseType::Other(DENY));
    dialog.add_button("Always allow", gtk::ResponseType::Other(ALWAYS));
    dialog.add_button("Allow", gtk::ResponseType::Other(ALLOW));
    dialog.set_default_response(gtk::ResponseType::Other(ALLOW));
    let response = dialog.run();
    // SAFETY: the dialog is ours, modal and finished; nothing else holds it.
    unsafe { dialog.destroy() };
    match response {
        gtk::ResponseType::Other(ALLOW) => PromptChoice::Allow,
        gtk::ResponseType::Other(ALWAYS) => PromptChoice::AlwaysAllow,
        _ => PromptChoice::Deny,
    }
}

/// macOS (NSAlert) and Windows (TaskDialog): rfd's blocking dialog runs a
/// modal loop on the calling (main) thread, which is where these callbacks run.
#[cfg(not(target_os = "linux"))]
fn ask_permission(app: &AppHandle, what: &str) -> PromptChoice {
    let mut dialog = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Info)
        .set_title(APP_NAME)
        .set_description(prompt_text(what))
        .set_buttons(rfd::MessageButtons::YesNoCancelCustom(
            "Allow".into(),
            "Always allow".into(),
            "Deny".into(),
        ));
    if let Some(window) = app.get_webview_window(MAIN) {
        dialog = dialog.set_parent(&window);
    }
    match dialog.show() {
        rfd::MessageDialogResult::Custom(label) if label == "Allow" => PromptChoice::Allow,
        rfd::MessageDialogResult::Custom(label) if label == "Always allow" => {
            PromptChoice::AlwaysAllow
        }
        rfd::MessageDialogResult::Yes => PromptChoice::Allow,
        _ => PromptChoice::Deny,
    }
}

/// Native Allow / Always allow / Deny prompt. Main thread only. "Always"
/// is remembered in permissions.json.
fn prompt_and_remember(app: &AppHandle, permission: &str, what: &str) -> bool {
    let state = app.state::<AppState>();
    // The dialog runs a nested event loop, so a second request can arrive
    // while one is open. It is denied rather than stacked; the page can ask
    // again.
    if state.prompting.swap(true, Ordering::SeqCst) {
        return false;
    }
    let choice = ask_permission(app, what);
    state.prompting.store(false, Ordering::SeqCst);
    remember(&state, permission, choice)
}

/// Apply a prompt answer: "Always" is saved to permissions.json.
fn remember(state: &AppState, permission: &str, choice: PromptChoice) -> bool {
    match choice {
        PromptChoice::Allow => true,
        PromptChoice::AlwaysAllow => {
            let mut settings = state.permissions.lock().unwrap();
            permissions::grant_always(&mut settings, permission);
            save_permissions(state, &settings);
            true
        }
        PromptChoice::Deny => false,
    }
}

fn random_id() -> String {
    format!("{:016x}", rand::random::<u64>())
}

/// Allow / Always allow / Deny, drawn by api.js in the app's own popup style.
/// Never on the main thread: it waits for the page.
async fn ask_in_app(app: &AppHandle, what: &str) -> PromptChoice {
    ask_page(app, json!({"what": what, "text": prompt_text(what)})).await
}

/// A yes or no question of the app itself, in the same popup.
#[cfg(target_os = "linux")]
async fn ask_question(app: &AppHandle, question: &str, yes: &str, no: &str) -> bool {
    let request = json!({"question": question, "yes": yes, "no": no});
    ask_page(app, request).await == PromptChoice::Allow
}

async fn ask_page(app: &AppHandle, mut request: Value) -> PromptChoice {
    let state = app.state::<AppState>();
    let id = random_id();
    let (tx, rx) = tokio::sync::oneshot::channel();
    state.prompts.lock().unwrap().insert(id.clone(), tx);
    request["id"] = json!(id);
    request["app"] = json!(APP_NAME);
    let shown = app.emit_to(MAIN, "desktop:prompt", request);
    let choice = if shown.is_ok() {
        tokio::time::timeout(prompt::ANSWER_TIMEOUT, rx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(PromptChoice::Deny)
    } else {
        PromptChoice::Deny
    };
    state.prompts.lock().unwrap().remove(&id);
    choice
}

/// The page asks before `getUserMedia` / `getDisplayMedia`: "allow" (a grant
/// now waits for the native request) or "deny" (the page rejects at once).
#[tauri::command]
async fn desktop_permission_preflight(
    app: AppHandle,
    webview: Webview,
    kind: String,
) -> &'static str {
    let state = app.state::<AppState>();
    if !from_app(&webview, &state) {
        return "deny";
    }
    let Some((permission, what)) = prompt::preflight_kind(&kind) else {
        return "deny";
    };
    let decision = permissions::resolve(permission, true, &state.permissions.lock().unwrap());
    let allowed = match decision {
        Decision::Allow => true,
        Decision::Deny => false,
        Decision::Prompt => {
            let choice = ask_in_app(&app, what).await;
            remember(&state, permission, choice)
        }
    };
    if !allowed {
        return "deny";
    }
    state
        .grants
        .lock()
        .unwrap()
        .grant(permission, std::time::Instant::now());
    "allow"
}

#[tauri::command]
fn desktop_prompt_answer(
    webview: Webview,
    state: tauri::State<AppState>,
    id: String,
    choice: String,
) {
    if !from_app(&webview, &state) {
        return;
    }
    if let Some(tx) = state.prompts.lock().unwrap().remove(&id) {
        let _ = tx.send(PromptChoice::parse(&choice));
    }
}

/// What the clipboard holds that the page's paste event did not get (see
/// clipboard.rs): the files and image on offer, by id. Empty off Linux.
#[tauri::command]
async fn desktop_clipboard_files(
    app: AppHandle,
    webview: Webview,
    stamp: Option<String>,
) -> Vec<clipboard::Offered> {
    let state = app.state::<AppState>();
    if !from_app(&webview, &state) {
        return Vec::new();
    }
    let content = read_clipboard(&app).await;
    let stamp = stamp.unwrap_or_default();
    let mut offer = state.paste.lock().unwrap();
    offer.replace(content, random_id, &stamp)
}

/// One offered file's bytes, once.
#[tauri::command]
fn desktop_clipboard_read(
    webview: Webview,
    state: tauri::State<AppState>,
    id: String,
) -> Result<tauri::ipc::Response, String> {
    if !from_app(&webview, &state) {
        return Err(NOT_AVAILABLE.into());
    }
    let taken = state.paste.lock().unwrap().take(&id);
    match taken {
        Some(Ok(bytes)) => Ok(tauri::ipc::Response::new(bytes)),
        Some(Err(err)) => Err(err.to_string()),
        None => Err("not on offer".into()),
    }
}

/// The Electron app's bundle waiting for this page, or null.
#[tauri::command]
fn switch_get(webview: Webview, state: tauri::State<AppState>) -> Value {
    if !from_app(&webview, &state) {
        return Value::Null;
    }
    state
        .switch
        .pending()
        .map(|ready| json!({"id": ready.id, "npub": ready.npub}))
        .unwrap_or_default()
}

/// The page's part of that bundle from `offset`; empty at its end.
#[tauri::command(async)]
fn switch_read(
    webview: Webview,
    state: tauri::State<AppState>,
    offset: u64,
) -> Result<tauri::ipc::Response, String> {
    if !from_app(&webview, &state) {
        return Err(NOT_AVAILABLE.into());
    }
    let bytes = state.switch.read_page(offset);
    bytes
        .map(tauri::ipc::Response::new)
        .map_err(|e| e.to_string())
}

/// The page is signed in as `npub`: put the old app away.
#[tauri::command]
async fn switch_finish(
    app: AppHandle,
    webview: Webview,
    id: String,
    npub: String,
) -> Result<Value, String> {
    let state = app.state::<AppState>();
    if !from_app(&webview, &state) {
        return Err(NOT_AVAILABLE.into());
    }
    // The engine takes the in-app phantoms over when it opens.
    ensure_host(&app).call("info", json!({})).await;
    let switch = state.switch.clone();
    let done = tauri::async_runtime::spawn_blocking(move || {
        let (stamp, created) = switch::backup_names();
        switch.finish(&id, &npub, &stamp, &created)
    })
    .await
    .map_err(|e| e.to_string())?;
    match &done {
        Ok(finished) => state
            .logger
            .write("I", "switch", &format!("finished: {finished:?}")),
        Err(err) => state.logger.write("W", "switch", err),
    }
    done.map(|finished| switch::finished_json(&finished))
}

/// The page keeps its own account: drop the bundle, the old app stays.
#[tauri::command(async)]
fn switch_decline(webview: Webview, state: tauri::State<AppState>) -> Result<(), String> {
    if !from_app(&webview, &state) {
        return Err(NOT_AVAILABLE.into());
    }
    state.switch.decline().map_err(|e| e.to_string())
}

/// GTK's clipboard, read on the main thread with its async requests (no
/// nested loop): copied files first, else an image as PNG.
#[cfg(target_os = "linux")]
async fn read_clipboard(app: &AppHandle) -> clipboard::Content {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let ran = app.run_on_main_thread(move || {
        let board = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
        board.request_uris(move |board, uris| {
            let uris: Vec<String> = uris.iter().map(|u| u.to_string()).collect();
            if !uris.is_empty() {
                let _ = tx.send(clipboard::Content::Uris(uris));
                return;
            }
            board.request_image(move |_, image| {
                let png = image.and_then(|pixbuf| pixbuf.save_to_bufferv("png", &[]).ok());
                let _ = tx.send(match png {
                    Some(bytes) => clipboard::Content::Png(bytes),
                    None => clipboard::Content::Nothing,
                });
            });
        });
    });
    if ran.is_err() {
        return clipboard::Content::Nothing;
    }
    tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(clipboard::Content::Nothing)
}

/// WKWebView and WebView2 give the paste event its files themselves.
#[cfg(not(target_os = "linux"))]
async fn read_clipboard(_app: &AppHandle) -> clipboard::Content {
    clipboard::Content::Nothing
}

fn on_permission(app: &AppHandle, webview: &Webview, kind: PermissionKind) -> PermissionResponse {
    let state = app.state::<AppState>();
    let Some((permission, what)) = permission_name(kind) else {
        return PermissionResponse::Deny;
    };
    let trusted = from_app(webview, &state);
    let decision = permissions::resolve(permission, trusted, &state.permissions.lock().unwrap());
    let allowed = match decision {
        Decision::Allow => true,
        Decision::Deny => false,
        // Asked in the app first (desktop_permission_preflight); only a
        // request that skipped that gets the native dialog.
        Decision::Prompt => {
            state
                .grants
                .lock()
                .unwrap()
                .granted(permission, std::time::Instant::now())
                || prompt_and_remember(app, permission, what)
        }
    };
    if allowed {
        PermissionResponse::Allow
    } else {
        PermissionResponse::Deny
    }
}

// ─── Presence ──────────────────────────────────────────────────────────────

fn detect_capability() -> PresenceCapability {
    let sandboxed = std::env::var_os("SNAP").is_some() || std::env::var_os("FLATPAK_ID").is_some();
    let (autostart, autostart_reason) =
        presence::autostart_capability(!cfg!(debug_assertions), sandboxed);
    if !cfg!(target_os = "linux") {
        return PresenceCapability {
            tray: true,
            autostart,
            tray_reason: None,
            autostart_reason,
        };
    }
    let (tray, detail) = presence::probe_status_notifier(run_probe);
    PresenceCapability {
        tray,
        autostart,
        tray_reason: (!tray).then_some(detail),
        autostart_reason,
    }
}

/// One dbus probe, given 1.5 s.
fn run_probe(command: &str, args: &[String]) -> presence::ProbeOutcome {
    let child = std::process::Command::new(command)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return presence::ProbeOutcome::Missing
        }
        Err(_) => return presence::ProbeOutcome::Exit(None),
    };
    let deadline = std::time::Instant::now() + Duration::from_millis(1500);
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return presence::ProbeOutcome::Exit(status.code());
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            return presence::ProbeOutcome::Exit(None);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Reconcile the OS login entry with the stored choice, on boot and on every
/// change, so a wiped entry heals.
fn apply_start_at_login(app: &AppHandle) {
    let state = app.state::<AppState>();
    let capability = state.capability.lock().unwrap().clone();
    if !capability.autostart {
        return;
    }
    let on = presence::effective(&state.presence.lock().unwrap(), &capability).start_at_login;
    if cfg!(target_os = "linux") {
        let Ok(home) = app.path().home_dir() else {
            return;
        };
        let file = presence::autostart_path(&home);
        let appimage = std::env::var("APPIMAGE").ok();
        let target = presence::autostart_target(appimage.as_deref(), own_program());
        let result = if on {
            file.parent()
                .map(std::fs::create_dir_all)
                .unwrap_or(Ok(()))
                .and_then(|_| std::fs::write(&file, presence::autostart_entry(&target)))
        } else {
            match std::fs::remove_file(&file) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
                _ => Ok(()),
            }
        };
        if let Err(err) = result {
            state
                .logger
                .write("W", "presence", &format!("login entry: {err}"));
        }
        return;
    }
    use tauri_plugin_autostart::ManagerExt;
    let launcher = app.autolaunch();
    let result = if on {
        launcher.enable()
    } else {
        launcher.disable()
    };
    if let Err(err) = result {
        state
            .logger
            .write("W", "presence", &format!("login entry: {err}"));
    }
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn quit(app: &AppHandle) {
    app.state::<AppState>()
        .quitting
        .store(true, Ordering::SeqCst);
    app.exit(0);
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", format!("Open {APP_NAME}"), true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", format!("Quit {APP_NAME}"), true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[&open, &PredefinedMenuItem::separator(app)?, &quit_item],
    )?;
    let mut tray = TrayIconBuilder::with_id("main")
        .tooltip(APP_NAME)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_main_window(app),
            "quit" => quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

// ─── Window ────────────────────────────────────────────────────────────────

fn create_window(app: &AppHandle, start_hidden: bool) -> tauri::Result<()> {
    let state = app.state::<AppState>();
    let frontend = state.frontend.clone();
    let nav_app = app.clone();
    let nav_frontend = frontend.clone();
    let popup_app = app.clone();
    let perm_app = app.clone();
    let window = WebviewWindowBuilder::new(app, MAIN, WebviewUrl::External(frontend))
        .title(APP_NAME)
        .inner_size(1200.0, 800.0)
        .min_inner_size(420.0, 560.0)
        .visible(!start_hidden)
        .initialization_script(API_JS)
        // Copy in the PWA goes through document.execCommand("copy"), which
        // WebKitGTK refuses unless the page may access the clipboard (Electron
        // allows it). Also lets WebView2 pages use it without a prompt.
        .enable_clipboard_access()
        // The PWA takes attachments through HTML5 drag/drop (dragover/drop +
        // DataTransfer). On Windows Tauri's native handler replaces
        // WebView2's, so those DOM events would never fire.
        .disable_drag_drop_handler()
        // Navigation away from the app is blocked; https links go to the OS.
        .on_navigation(move |url| {
            if is_app_url(url, &nav_frontend) {
                return true;
            }
            if let Some(url) = external_link(url.as_str()) {
                use tauri_plugin_opener::OpenerExt;
                let _ = nav_app.opener().open_url(url.as_str(), None::<&str>);
            }
            false
        })
        // No renderer-created windows; https links go to the OS.
        .on_new_window(move |url, _features| {
            if let Some(url) = external_link(url.as_str()) {
                use tauri_plugin_opener::OpenerExt;
                let _ = popup_app.opener().open_url(url.as_str(), None::<&str>);
            }
            NewWindowResponse::Deny
        })
        .on_permission_request(move |webview, kind| on_permission(&perm_app, &webview, kind))
        .build()?;
    let close_app = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            let state = close_app.state::<AppState>();
            let hides = presence::close_hides_window(
                state.quitting.load(Ordering::SeqCst),
                &state.presence.lock().unwrap(),
                &state.capability.lock().unwrap(),
            );
            if hides {
                api.prevent_close();
                if let Some(window) = close_app.get_webview_window(MAIN) {
                    let _ = window.hide();
                }
            }
        }
    });
    Ok(())
}

/// `--log-path` and `--phantombot-probe` answer and exit before any GUI.
fn run_cli(args: &[String]) -> Option<i32> {
    if args.iter().any(|a| a == "--log-path") {
        match diagnostics::log_dir(IDENTIFIER) {
            Some(dir) => println!("{}", dir.join(diagnostics::LOG_FILE_NAME).display()),
            None => return Some(1),
        }
        return Some(0);
    }
    if args.iter().any(|a| a == "--phantombot-probe") {
        // Packaging probe: the installed program starts again as a command
        // line run and its engine answers with this build's version.
        let ok = std::env::current_exe()
            .and_then(|exe| std::process::Command::new(exe).arg("--version").output())
            .is_ok_and(|o| {
                o.status.success()
                    && String::from_utf8_lossy(&o.stdout).trim()
                        == phantomyard_engine::version::VERSION
            });
        println!(
            "{}",
            if ok {
                "phantombot probe: ok"
            } else {
                "phantombot probe: FAILED"
            }
        );
        return Some(if ok { 0 } else { 1 });
    }
    None
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    own_program();
    let args: Vec<String> = std::env::args().collect();
    // The front door: a command line run never reaches the GUI (front.rs).
    let called_as = front::call_name(args.first().map(String::as_str).unwrap_or_default());
    match front::route_named(
        &called_as,
        args.get(1..).unwrap_or_default(),
        front::interactive(),
    ) {
        front::Route::Desktop => {}
        route => std::process::exit(front::launch(route)),
    }
    if let Some(code) = run_cli(&args) {
        std::process::exit(code);
    }
    // Windows: the GUI must not hold the console it was started from.
    front::detach_console();
    #[cfg(target_os = "linux")]
    home_copy::enter(&args);

    let app = tauri::Builder::default()
        // Single instance: a second launch brings the window back, even from the tray.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app)
        }))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![presence::HIDDEN_FLAG]),
        ))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        // pubkey + feed come from tauri.conf.json / update.rs; the PWA's
        // capability grants none of the plugin's own JS commands.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            desktop_get_version,
            desktop_get_platform,
            desktop_open_external,
            update_get_state,
            update_set_channel,
            update_check_now,
            update_install_now,
            update_remind_later,
            update_dismiss,
            permissions_get,
            permissions_set,
            permissions_reset,
            presence_get,
            presence_set,
            phantombot_call,
            desktop_call,
            desktop_notify,
            desktop_notify_close,
            desktop_notify_permission,
            desktop_permission_preflight,
            desktop_prompt_answer,
            desktop_clipboard_files,
            desktop_clipboard_read,
            switch_get,
            switch_read,
            switch_finish,
            switch_decline,
            diag_heartbeat,
        ])
        .setup(move |app| {
            let handle = app.handle().clone();
            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir)?;
            let logger = Arc::new(Logger::new(diagnostics::log_dir(IDENTIFIER).as_deref()));
            logger.write(
                "I",
                "boot",
                &format!("phantomyard-ai {}", handle.package_info().version),
            );
            #[cfg(unix)]
            link_commands(&logger);
            // Before anything reads the settings files.
            let switch = Arc::new(Switch::new(Roots::from_env(), data_dir.clone()));
            if let Err(err) = switch.take_settings() {
                logger.write("W", "switch", &format!("settings not taken over: {err}"));
            }
            let frontend = frontend_url(
                cfg!(debug_assertions),
                std::env::var("PHANTOMYARD_FRONTEND_ORIGIN").ok().as_deref(),
            );
            // A debug build's local PWA gets pwa.json's permissions for its
            // own origin; release builds never add a capability at runtime.
            #[cfg(debug_assertions)]
            if let Some(origin) = acl::dev_capability_origin(true, &frontend) {
                let mut dev = tauri::ipc::CapabilityBuilder::new(acl::DEV_CAPABILITY_ID)
                    .remote(origin.clone())
                    .window(MAIN);
                for permission in acl::pwa_permissions() {
                    dev = dev.permission(permission);
                }
                app.add_capability(dev)?;
                logger.write("I", "boot", &format!("debug frontend override: {origin}"));
            }
            let permissions =
                store::read_json::<Value>(&data_dir.join(permissions::PERMISSION_SETTINGS_FILE))
                    .map(|raw| permissions::parse_settings(&raw))
                    .unwrap_or_default();
            let presence_settings = presence::normalize(
                store::read_json::<Value>(&data_dir.join(presence::PRESENCE_FILE)).as_ref(),
            );
            let capability = detect_capability();
            if let Some(reason) = &capability.tray_reason {
                logger.write("I", "presence", &format!("no tray: {reason}"));
            }
            let start_hidden = presence::should_start_hidden(&args, &capability);
            let update_capability = update_capability();
            if let Some(reason) = update_capability.1 {
                logger.write("I", "update", &format!("notify-only: {reason}"));
            }
            let updater = Updater::new(
                &data_dir,
                handle.package_info().version.to_string(),
                update_capability,
            );
            app.manage(AppState {
                data_dir: data_dir.clone(),
                frontend,
                host: OnceLock::new(),
                switch: switch.clone(),
                permissions: Mutex::new(permissions),
                presence: Mutex::new(presence_settings),
                capability: Mutex::new(capability.clone()),
                updater: Mutex::new(updater),
                quitting: AtomicBool::new(false),
                prompting: AtomicBool::new(false),
                prompts: Mutex::new(HashMap::new()),
                grants: Mutex::new(prompt::Grants::default()),
                paste: Mutex::new(clipboard::Offer::default()),
                host_stopped: AtomicBool::new(false),
                logger: logger.clone(),
            });
            apply_start_at_login(&handle);
            schedule_update_checks(handle.clone());
            create_window(&handle, start_hidden)?;
            #[cfg(target_os = "linux")]
            home_copy::start(&handle);
            #[cfg(target_os = "macos")]
            {
                let events = handle.clone();
                let ready = notify_mac::init(move |id, kind| {
                    if kind == "click" {
                        show_main_window(&events);
                    }
                    let _ = events.emit_to(
                        MAIN,
                        "desktop:notification",
                        json!({"id": id, "kind": kind}),
                    );
                });
                if !ready {
                    logger.write("W", "notify", "not a bundled app: native notifications off");
                }
            }
            if capability.tray {
                if let Err(err) = build_tray(&handle) {
                    // No tray means close must quit again, and a hidden start
                    // has no way back: drop the capability and show.
                    logger.write("W", "presence", &format!("tray failed: {err}"));
                    let state = handle.state::<AppState>();
                    let mut cap = state.capability.lock().unwrap();
                    cap.tray = false;
                    cap.tray_reason = Some(format!("tray could not be built: {err}"));
                    show_main_window(&handle);
                }
            }
            // Provider contacts answer while the app is open, before any page
            // call: the host starts every hosted channel with an allowlist.
            if data_dir.join("phantombot").exists() || switch.pending().is_some() {
                let boot = handle.clone();
                tauri::async_runtime::spawn(async move {
                    ensure_host(&boot).call("info", json!({})).await;
                });
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building phantomyard-ai");

    app.run(|app, event| match event {
        // Let the engine cancel its turns and release its root before the app goes.
        RunEvent::ExitRequested { api, code, .. } => {
            let state = app.state::<AppState>();
            state.quitting.store(true, Ordering::SeqCst);
            let Some(host) = state.host.get().cloned() else {
                return;
            };
            if state.host_stopped.load(Ordering::SeqCst) || !host.running() {
                return;
            }
            api.prevent_exit();
            let handle = app.clone();
            tauri::async_runtime::spawn(async move {
                host.shutdown(Duration::from_secs(5)).await;
                handle
                    .state::<AppState>()
                    .host_stopped
                    .store(true, Ordering::SeqCst);
                handle.exit(code.unwrap_or(0));
            });
        }
        #[cfg(target_os = "linux")]
        RunEvent::Exit => home_copy::relaunch(),
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => show_main_window(app),
        _ => {}
    });
}
