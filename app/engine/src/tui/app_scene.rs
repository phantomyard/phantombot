//! `App.tsx`'s derived screen data: the per-screen snapshots read off the
//! loaded host snapshot (R8b).
//!
//! `App.tsx` loads ONE `hostSnapshot()` and derives every screen's view from
//! it: the dashboard's table row, the settings screen's `ConfigureSnapshot`
//! (with the host-wide `canSetDefault` / `canSetRelease` / `releaseChannel`
//! props), the vault screen's `KeysSnapshot`, the System screen's host
//! snapshot and the chat banner's status line. Keeping those derivations here
//! (and not inline in whichever host builds the scene) means every field a
//! screen reads is pinned by a test without a config directory, a vault or a
//! terminal.
//!
//! Deliberately pure: the values come from the already-loaded
//! [`snapshot::HostSnapshot`] and an explicit env value, never from the disk or
//! `std::env` directly, except through the two `*_now` helpers the mount calls
//! and [`inbox_for_persona`]'s `inboxDir` (which reads `XDG_DATA_HOME`).

use std::cell::RefCell;
use std::rc::Rc;

use super::app_dispatch::{self, DispatchEnv, ScreenStates, SystemScope};
use super::app_render::{RenderEnv, SystemLogs};
use super::app_shell::Shell;
use super::canvas::Color;
use super::chat::{ChatBusy, ChatRuntime, ChatView};
use super::configure::ConfigureSnapshot;
use super::dashboard;
use super::doctor::{DoctorReport, Platform};
use super::driver::DriverScene;
use super::keys::{key_rows, KeyRow, KeysSnapshot, NativeKey as KeysNativeKey};
use super::log_buffer::{self, LogLine};
use super::log_sources::{self, LogSource, LogSourcePersona, LogSourcesInput};
use super::mcp::McpServerRow;
use super::snapshot::{HostSnapshot, PersonaSnapshot};
use super::status::StatusRows;
use super::system::SystemTab;
use super::system::{self, SnapshotPersona, SystemHostSnapshot, SystemSnapshot};
use super::theme::COLOR_BAD;

/// `App.tsx`'s `canSetRelease`: `!process.env.PHANTOMBOT_PERSONA?.trim()`.
///
/// The release ring is a HOST-only setting: a human running the TUI as a
/// persona (the operator sets `PHANTOMBOT_PERSONA` for them) must not be able
/// to change the whole host's update ring from inside one persona.
pub fn can_set_release(env_persona: Option<&str>) -> bool {
    match env_persona {
        Some(value) => value.trim().is_empty(),
        None => true,
    }
}

/// [`Platform`] as the log sources' `lifecycle::Platform`: the same four
/// OSes under two names.
fn lifecycle_platform(platform: Platform) -> crate::services::lifecycle::Platform {
    match platform {
        Platform::Linux => crate::services::lifecycle::Platform::Linux,
        Platform::Darwin => crate::services::lifecycle::Platform::Darwin,
        Platform::Windows => crate::services::lifecycle::Platform::Windows,
        Platform::Unsupported => crate::services::lifecycle::Platform::Unsupported,
    }
}

/// `inboxDir(tuiConversationKey(persona))` — where a dropped image is stashed
/// for the active persona's chat session (`Chat.tsx` reads it off
/// `props.session.conversation`, and `App.tsx` opens the session for the
/// active persona on every switch).
pub fn inbox_for_persona(persona: &str) -> String {
    crate::channels::telegram_parse::inbox_dir(&super::transcript_store::tui_conversation_key(
        persona,
    ))
    .to_string_lossy()
    .into_owned()
}

/// [`can_set_release`] against the process environment (`PHANTOMBOT_PERSONA`).
pub fn can_set_release_now() -> bool {
    can_set_release(std::env::var("PHANTOMBOT_PERSONA").ok().as_deref())
}

/// The chat screen's title-bar status and its loud-state override
/// (`App.tsx`'s `status` / `statusColor` props on `<ChatScreen>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatStatus {
    /// `channel: <ring>` or `channel: <ring> · autostart: <label>`.
    pub status: String,
    /// Red only for the default phantom with nothing starting it.
    pub color: Option<Color>,
}

/// Derive the chat banner from the host and the persona the open session
/// belongs to (`host.personas.find(hp => hp.name === session?.persona)`).
///
/// `persona` is `None` while no session is open or when the session's persona
/// is no longer in the host snapshot: the banner then carries the release ring
/// alone, exactly as the TS early-return does.
pub fn chat_status(persona: Option<&PersonaSnapshot>, host: &HostSnapshot) -> ChatStatus {
    let Some(persona) = persona else {
        return ChatStatus {
            status: format!("channel: {}", host.update_channel),
            color: None,
        };
    };
    // The default phantom's autostart state is the one fact that decides
    // whether it will be here after a reboot; an Off there is LOUD (red).
    let label = if persona.is_default {
        if persona.autostart {
            if persona.autostart_mode.is_empty() {
                "login".to_string()
            } else {
                persona.autostart_mode.clone()
            }
        } else {
            "off".to_string()
        }
    } else if persona.autostart {
        "on".to_string()
    } else {
        "off".to_string()
    };
    let color = if persona.is_default && !persona.autostart {
        Some(COLOR_BAD)
    } else {
        None
    };
    ChatStatus {
        status: format!("channel: {} · autostart: {}", host.update_channel, label),
        color,
    }
}

/// The dashboard's view of one persona (`App.tsx` → `<Dashboard>`).
///
/// `brain` is `resolvedHarness?.id ?? chain[0]`: the harness the table shows,
/// or `None` when the chain is empty (rendered as `—`).
pub fn dashboard_persona(persona: &PersonaSnapshot) -> dashboard::PersonaSnapshot {
    let brain = persona
        .resolved_harness
        .as_ref()
        .map(|h| h.id.clone())
        .or_else(|| persona.chain.first().cloned());
    dashboard::PersonaSnapshot {
        name: persona.name.clone(),
        is_default: persona.is_default,
        autostart: persona.autostart,
        complete: persona.completeness.complete,
        brain,
        channels: persona.channels.clone(),
        memory_db_bytes: persona.memory.db_bytes,
    }
}

/// The dashboard's whole view of the host.
///
/// `service_active` is the probe effect's answer
/// (`<Dashboard host={{ ...host, ...(serviceActive === undefined ? {} : { serviceActive }) }}>`
/// in `App.tsx`): `snapshot::host_snapshot()` never probes the service, so the
/// answer overrides the snapshot's `None` whenever it has landed.
pub fn dashboard_host(
    host: &HostSnapshot,
    service_active: Option<bool>,
) -> dashboard::HostSnapshot {
    dashboard::HostSnapshot {
        version: host.version.clone(),
        service_active: service_active.or(host.service_active),
        update_channel: host.update_channel.clone(),
        default_persona: host.default_persona.clone(),
        personas_dir: host.personas_dir.clone(),
        personas: host.personas.iter().map(dashboard_persona).collect(),
    }
}

/// The settings screen's snapshot for `persona` (`App.tsx` → `<PersonaDetail>`
/// props plus the fields the screen reads off `PersonaSnapshot`).
///
/// `can_set_release` is the host-only gate ([`can_set_release`]);
/// `can_set_default` is `host.personas.length > 1` — the only phantom on a
/// host is already the default, and there is nothing to switch it to.
pub fn configure_snapshot(
    persona: &PersonaSnapshot,
    host: &HostSnapshot,
    can_set_release: bool,
) -> ConfigureSnapshot {
    // Only SOUL.md / IDENTITY.md are load-bearing (the loader needs one);
    // AGENTS.md is an optional tools-hints file, so its absence must not trip
    // the `required` badge.
    let identity_missing = persona
        .identity
        .files
        .iter()
        .any(|f| !f.present && (f.name == "SOUL.md" || f.name == "IDENTITY.md"));
    ConfigureSnapshot {
        name: persona.name.clone(),
        is_default: persona.is_default,
        autostart: persona.autostart,
        autostart_mode: if persona.autostart_mode.is_empty() {
            None
        } else {
            Some(persona.autostart_mode.clone())
        },
        complete: persona.completeness.complete,
        release_channel: host.update_channel.clone(),
        can_set_default: host.personas.len() > 1,
        can_set_release,
        identity_missing,
        brain_configured: persona.brain_configured,
        resolved_harness: persona.resolved_harness.as_ref().map(|h| h.id.clone()),
        mcp_servers: persona.mcp_servers,
    }
}

/// The vault screen's snapshot for `persona` (`Keys.tsx`'s `props.persona`,
/// narrowed to the fields `expectedSecrets` / `keyRows` read).
pub fn keys_snapshot(persona: &PersonaSnapshot) -> KeysSnapshot {
    KeysSnapshot {
        name: persona.name.clone(),
        channels: persona.channels.clone(),
        native_keys: persona
            .native_keys
            .iter()
            .map(|k| KeysNativeKey {
                id: k.id.clone(),
                name: k.name.clone(),
            })
            .collect(),
        embedding_provider: persona
            .memory
            .embedding
            .as_ref()
            .map(|e| e.provider.clone()),
        voice_provider: persona.voice_provider.clone(),
        voice_key_env: persona.voice_key_env.clone(),
        secret_names: persona.secret_names.clone().unwrap_or_default(),
    }
}

/// The System screen's host snapshot (`systemSnapshot({ ...host,
/// ...(serviceActive === undefined ? {} : { serviceActive }) })`).
///
/// `service_active` is the probe effect's answer, overriding the snapshot's
/// `None` exactly as in the screen's call site.
pub fn system_host_snapshot(
    host: &HostSnapshot,
    service_active: Option<bool>,
) -> SystemHostSnapshot {
    SystemHostSnapshot {
        service_active: service_active.or(host.service_active),
        personas: host
            .personas
            .iter()
            .map(|p| SnapshotPersona {
                name: p.name.clone(),
                is_default: p.is_default,
                autostart: p.autostart,
                memory_db_path: p.memory.db_path.clone(),
            })
            .collect(),
    }
}

/// The chat's running turn, as the frame paints it: when it started
/// (`TurnState::busySince`) and the step the phantom is on (`thinking`, a
/// tool title).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnActivity {
    pub since_ms: u64,
    pub activity: String,
}

/// The Logs tab's read: every source on this host
/// ([`super::log_sources::log_sources`]) and the lines the source at
/// `system_state.source_idx` last read.
#[derive(Debug)]
pub struct LogRead {
    pub sources: Vec<LogSource>,
    pub lines: Vec<LogLine>,
    /// The read is still in flight (`reading…` in the status bar).
    pub loading: bool,
}

/// What the System screen's `useInput` reads, measured here in `sync` the
/// way [`system::render_system_logs`] measures it for the frame.
#[derive(Debug, Clone, Copy, Default)]
struct SystemScopeCache {
    body_rows: i64,
    filtered_len: i64,
    source_count: usize,
}

/// The chat's live data the production host owns: the session's transcript
/// view and the running turn's activity. The scene paints it and the host
/// ([`super::driver_host::RuntimeHost`]) writes it — one shared cell, because
/// only the host can see the session and only the scene can paint.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ChatMirror {
    pub chat: Option<ChatView>,
    pub busy: Option<TurnActivity>,
}

/// The shared chat cell between the scene and the production host.
pub type SharedChat = Rc<RefCell<ChatMirror>>;

/// The production scene: the app's host-side data (what the mount loaded)
/// plus the shell's own screen state, assembled into the two scopes the key
/// dispatch and the render switch read ([`DriverScene`]).
///
/// The split is `App.tsx`'s: the loaded fields are the host hooks above the
/// router (`host` / `doctorReport` / `mcpServers` / …), and the state copied
/// in [`AppScene::sync`] is the screens' own `useState`s plus the effect
/// answers the shell holds. Everything derived per frame (the configured
/// phantom's snapshots, the log scope) is recomputed there from those two —
/// the driver calls `sync` ahead of every dispatch and every paint.
pub struct AppScene {
    // --- loaded from the host (the mount writes these) ---
    /// `host` — `hostSnapshot()`, refreshed whenever a write lands.
    pub host: HostSnapshot,
    /// The open chat session's view (`Chat.tsx`'s props); `None` while no
    /// session is open — the chat screen paints its opening frame until then.
    pub chat: Option<ChatView>,
    /// The turn in flight; `None` while the session is idle.
    pub busy: Option<TurnActivity>,
    /// The MCP screen's rows (`mcpServers` state in `App.tsx`): the shell's
    /// loaded rows, copied on every sync. Empty until the registry was read.
    pub mcp_servers: Vec<McpServerRow>,
    /// `listArchives().length`; `None` until the count was read.
    pub archive_count: Option<usize>,
    /// The System overview's snapshot (`systemSnapshot({...host,
    /// serviceActive})`), built when the System screen opens.
    pub system: Option<SystemSnapshot>,
    /// The Logs tab's read; `None` until the screen opened the tab.
    pub logs: Option<LogRead>,
    /// What the last log read was for: `(source_idx, reloads)` from the
    /// screen state. The source is re-read only when one of those moves,
    /// so a frame never re-runs `journalctl`.
    logs_for: Option<(usize, u64)>,
    /// When the re-embed job started (`Date.now()`), for the elapsed row.
    pub reembed_since_ms: Option<u64>,

    // --- the window and the conversation's inbox ---
    /// Terminal rows — the editor's text window and the log pane's budget.
    /// Follows the terminal: [`DriverScene::resize`] sets it on a resize.
    rows: usize,
    /// `inboxDir(conversation)` — where a dropped image is stashed. The
    /// launch persona's at mount; [`Self::sync`] recomputes it from the active
    /// persona (`Chat.tsx`'s `props.session.conversation`).
    inbox: String,

    // --- the shell's state, copied in `sync` ---
    /// The screens' own state (the `useState`s lifted out of React).
    states: ScreenStates,
    /// The settings screen's live `/status` reading (the effects' answer).
    configure_status: Option<StatusRows>,
    /// The doctor run's live probes, report and running flag.
    doctor_status: StatusRows,
    doctor_report: Option<DoctorReport>,
    doctor_running: bool,

    // --- derived in `sync` from the above ---
    /// The dashboard's view of the host ([`dashboard_host`]): what the frame
    /// paints the persona table and resolves the selected phantom from.
    view: dashboard::HostSnapshot,
    /// Index into `host.personas` of the selected phantom
    /// (`selected_persona`: the router's name, falling back to the first).
    persona: Option<usize>,
    configure: Option<ConfigureSnapshot>,
    keys: Option<KeysSnapshot>,
    keys_rows: Vec<KeyRow>,
    system_types: Vec<String>,
    system_personas: Vec<String>,
    scope: SystemScopeCache,

    // --- loop facts, copied in `sync` ---
    /// `useSpinnerFrame`: the frame the 80 ms spinner clock is showing.
    spinner: &'static str,
    /// `Date.now()` at the last sync.
    now_ms: u64,

    // --- fixed when the scene is mounted ---
    /// `!process.env.PHANTOMBOT_PERSONA?.trim()` (held by the host).
    can_set_release: bool,
    platform: Platform,
    /// `hostSnapshot()` again, for the `refresh()` that follows every write
    /// (`await refresh()` → `setHost(await hostSnapshot())`). `None` until the
    /// mount hands one over ([`AppScene::with_host_loader`]): a scene with no
    /// loader keeps the snapshot it was mounted on.
    host_loader: Option<Box<dyn Fn() -> Result<HostSnapshot, String>>>,
    /// The effects' refresh nonce the snapshot was last read at: a bump is
    /// `refresh()`'s second half (`setDetailNonce`), the first being the
    /// reload.
    host_nonce: u64,
    /// The shared chat cell, when the mount shares one with the production
    /// host: `sync` copies the host's chat view and turn activity from it.
    chat_mirror: Option<SharedChat>,
}

impl AppScene {
    /// Mount a scene on the host snapshot the boot loaded: the window's rows
    /// start at `rows` and follow the terminal through [`DriverScene::resize`];
    /// the inbox starts on the launch persona's and follows the active one on
    /// sync.
    pub fn new(host: HostSnapshot, inbox: impl Into<String>, rows: usize) -> Self {
        let view = dashboard_host(&host, None);
        AppScene {
            host,
            view,
            chat: None,
            busy: None,
            mcp_servers: Vec::new(),
            archive_count: None,
            system: None,
            logs: None,
            logs_for: None,
            reembed_since_ms: None,
            rows,
            inbox: inbox.into(),
            states: ScreenStates::default(),
            configure_status: None,
            doctor_status: Vec::new(),
            doctor_report: None,
            doctor_running: false,
            persona: None,
            configure: None,
            keys: None,
            keys_rows: Vec::new(),
            system_types: Vec::new(),
            system_personas: Vec::new(),
            scope: SystemScopeCache::default(),
            spinner: super::brain_test::spinner_frame(0),
            now_ms: 0,
            can_set_release: can_set_release_now(),
            platform: Platform::current(),
            host_loader: None,
            host_nonce: 0,
            chat_mirror: None,
        }
    }

    /// Share the chat's live view with the production host: every
    /// [`DriverScene::sync`] copies the cell's chat view and turn activity in
    /// before the shell's own chat state is applied, so the transcript and
    /// the running turn are painted from what the session last reported.
    pub fn with_chat_mirror(mut self, chat: SharedChat) -> Self {
        self.chat_mirror = Some(chat);
        self
    }

    /// Give the scene the host read its `refresh()` uses (`hostSnapshot()`):
    /// every write a row lands bumps the effects' refresh nonce
    /// ([`super::app_effects::AppEffects::refresh`]) and the scene re-reads
    /// the host snapshot on the next [`DriverScene::sync`]. A read that fails
    /// keeps the snapshot the scene already had — the row's notice is the
    /// outcome to show, never a reload error on top of it.
    pub fn with_host_loader(
        mut self,
        load: impl Fn() -> Result<HostSnapshot, String> + 'static,
    ) -> Self {
        self.host_loader = Some(Box::new(load));
        self
    }

    /// The Logs tab's read: every source this host offers, and the lines of
    /// the source at `source_idx` (`<SystemScreen>`'s `logSources({ host })`
    /// plus the one read the tab effect does when it opens, the source
    /// changes or `r` bumps `reloads`).
    fn read_logs(&self, source_idx: usize) -> LogRead {
        let personas: Vec<LogSourcePersona> = self
            .host
            .personas
            .iter()
            .map(|p| LogSourcePersona {
                name: p.name.clone(),
                dir: std::path::PathBuf::from(&p.dir),
                memory_db_path: Some(p.memory.db_path.clone()),
            })
            .collect();
        let sources = log_sources::log_sources(
            LogSourcesInput::new(personas)
                .with_now(self.now_ms as f64)
                .with_session(log_buffer::session_snapshot())
                .with_platform(lifecycle_platform(self.platform)),
        );
        let lines = sources
            .get(source_idx)
            .map(|source| source.read(log_sources::DEFAULT_SOURCE_LIMIT))
            .unwrap_or_default();
        LogRead {
            sources,
            lines,
            loading: false,
        }
    }

    /// The selected phantom's host snapshot as of the last sync (`App.tsx`'s
    /// `persona`: the router's name resolved against the host, falling back
    /// to the first phantom).
    fn selected_snapshot(&self) -> Option<&PersonaSnapshot> {
        self.persona.map(|i| &self.host.personas[i])
    }
}

impl DriverScene for AppScene {
    fn sync(&mut self, shell: &Shell, now_ms: u64) {
        self.now_ms = now_ms;
        // `inboxDir(props.session.conversation)` in `Chat.tsx`: the session is
        // opened for the active persona (`App.tsx` keys the open effect on
        // `personaName`), so the drop inbox moves with a persona switch
        // instead of staying on the folder the app launched under.
        self.inbox = inbox_for_persona(shell.router.persona_name());
        if let Some(mirror) = &self.chat_mirror {
            let mirror = mirror.borrow();
            self.chat = mirror.chat.clone();
            self.busy = mirror.busy.clone();
        }
        let nonce = shell.effects.detail_nonce();
        if nonce != self.host_nonce {
            self.host_nonce = nonce;
            if let Some(load) = &self.host_loader {
                if let Ok(host) = load() {
                    self.host = host;
                }
            }
        }
        self.states = shell.states.clone();
        self.mcp_servers = shell.mcp_servers.clone().unwrap_or_default();
        // A question screen parked since the last keypress must show ITS OWN
        // fresh state (`key={seq}` in App.tsx remounts the screen), not the
        // box the previous question left: `sync_overlays` only runs on a
        // dispatch, so without this the first frame of a new ask shows the
        // previous answer's text (including a masked credential) until a key.
        super::app_dispatch::sync_overlays(&shell.router, &mut self.states.overlay);
        self.spinner = shell.spinner_frame();
        // The re-embed job's elapsed clock (`startedAt: Date.now()` at
        // `setReembed`) starts when the panel opens and stops when it closes
        // (`setReembed(undefined)`), never reset by a progress fact.
        if shell.router.reembed().is_some() {
            if self.reembed_since_ms.is_none() {
                self.reembed_since_ms = Some(now_ms);
            }
        } else {
            self.reembed_since_ms = None;
        }

        // `NewPersona.tsx`'s mount effect: the archive count is read when the
        // screen opens (`listArchives(personasDir)`), a zero when the archive
        // dir cannot be read, and read again the next time the screen mounts.
        if shell.router.screen() == super::app::Screen::NewPersona {
            if self.archive_count.is_none() {
                self.archive_count = Some(
                    crate::persona::archive::list_archives(std::path::Path::new(
                        &self.host.personas_dir,
                    ))
                    .map(|archives| archives.len())
                    .unwrap_or(0),
                );
            }
        } else {
            self.archive_count = None;
        }

        // The System screen reads the host on demand, as `App.tsx`'s
        // `currentSystemSnapshot` memo and `<SystemScreen>`'s read effect do:
        // the overview snapshot while the screen is open, and the selected
        // source's lines while its Logs tab is the one showing.
        if shell.router.screen() == super::app::Screen::System {
            let host = system_host_snapshot(&self.host, shell.effects.service_active());
            self.system = Some(system::system_snapshot(&host, self.now_ms as f64));
            if self.states.system.tab == SystemTab::Logs {
                let key = (self.states.system.source_idx, self.states.system.reloads);
                if self.logs_for != Some(key) || self.logs.is_none() {
                    self.logs_for = Some(key);
                    self.logs = Some(self.read_logs(key.0));
                }
            } else {
                self.logs = None;
                self.logs_for = None;
            }
        } else {
            self.system = None;
            self.logs = None;
            self.logs_for = None;
        }

        // The chat view's live fields: the typed text and the `^k` inspector
        // follow the shell's state, and the banner is derived from `host` and
        // the session's persona on every sync (`App.tsx:2061-2088` recomputes
        // it every render, so an autostart or ring change repaints it without
        // reopening the session).
        if let Some(chat) = self.chat.as_mut() {
            chat.input.clone_from(&self.states.chat.input.text);
            chat.cursor = self.states.chat.input.cursor;
            chat.show_keys = self.states.chat.show_keys;
            let persona = self.host.personas.iter().find(|p| p.name == chat.persona);
            let status = chat_status(persona, &self.host);
            chat.status = status.status;
            chat.status_color = status.color;
        }

        // `persona = host.personas.find(p => p.name === personaName) ?? host.personas[0]`
        self.view = dashboard_host(&self.host, shell.effects.service_active());
        let selected =
            app_dispatch::selected_persona(&self.view.personas, shell.router.persona_name());
        let persona =
            selected.and_then(|p| self.host.personas.iter().position(|h| h.name == p.name));
        self.persona = persona;

        let configure = self
            .selected_snapshot()
            .map(|p| configure_snapshot(p, &self.host, self.can_set_release));
        let keys = self.selected_snapshot().map(keys_snapshot);
        let keys_rows = keys.as_ref().map(key_rows).unwrap_or_default();
        self.configure = configure;
        self.keys = keys;
        self.keys_rows = keys_rows;

        // The effect answers `App.tsx` holds in its own state.
        self.configure_status = shell.effects.detail_status().cloned();
        self.doctor_status = shell.effects.doctor_status().cloned().unwrap_or_default();
        self.doctor_report = shell.effects.doctor_report().cloned();
        self.doctor_running = shell.effects.doctor_running();

        // The log scope: `types`, `personas`, `filtered.length`, its row budget
        // and how many sources the selector may cycle.
        let (types, personas, filtered_len, source_count, body_rows) = {
            let lines: &[LogLine] = self
                .logs
                .as_ref()
                .map(|read| read.lines.as_slice())
                .unwrap_or(&[]);
            let types = system::log_types(lines);
            let personas: Vec<String> = std::iter::once("all".to_string())
                .chain(self.host.personas.iter().map(|p| p.name.clone()))
                .collect();
            let filtered_len =
                system::filter_logs(lines, &self.states.system.filters(), now_ms as f64).len();
            let source_count = self.logs.as_ref().map(|r| r.sources.len()).unwrap_or(0);
            let body_rows =
                system::body_rows(filtered_len, system::log_view_rows(self.rows) as i64);
            (types, personas, filtered_len, source_count, body_rows)
        };
        self.system_types = types;
        self.system_personas = personas;
        self.scope = SystemScopeCache {
            body_rows,
            filtered_len: filtered_len as i64,
            source_count,
        };
    }

    fn resize(&mut self, rows: usize) {
        self.rows = rows;
    }

    fn persona_present(&self) -> bool {
        self.persona.is_some()
    }

    fn host(&self) -> &HostSnapshot {
        &self.host
    }

    fn dispatch_env(&self) -> DispatchEnv<'_> {
        DispatchEnv {
            personas: &self.view.personas,
            keys_rows: &self.keys_rows,
            mcp_servers: &self.mcp_servers,
            system: SystemScope {
                body_rows: self.scope.body_rows,
                filtered_len: self.scope.filtered_len,
                types: &self.system_types,
                personas: &self.system_personas,
                source_count: self.scope.source_count,
            },
            configure: self.configure.as_ref(),
            inbox: &self.inbox,
            rows: self.rows,
        }
    }

    fn render_env(&self) -> RenderEnv<'_> {
        let now_ms = self.now_ms;
        RenderEnv {
            version: crate::version::VERSION,
            host: &self.view,
            persona: self.persona.map(|i| &self.view.personas[i]),
            chat: self.chat.as_ref(),
            chat_runtime: ChatRuntime {
                scroll: self.states.chat.scroll,
                busy: self.busy.as_ref().map(|b| ChatBusy {
                    since_ms: b.since_ms,
                    activity: &b.activity,
                }),
                spinner: self.spinner,
                now_ms,
            },
            configure: self.configure.as_ref(),
            configure_status: self.configure_status.as_deref(),
            keys: self.keys.as_ref(),
            system: self.system.as_ref(),
            system_logs: self.logs.as_ref().and_then(|read| {
                read.sources
                    .get(self.states.system.source_idx)
                    .map(|source| SystemLogs {
                        source,
                        lines: &read.lines,
                        loading: read.loading,
                        now_ms: now_ms as f64,
                    })
            }),
            doctor_report: self.doctor_report.as_ref(),
            doctor_status: &self.doctor_status,
            doctor_running: self.doctor_running,
            platform: self.platform,
            mcp_servers: &self.mcp_servers,
            archive_count: self.archive_count,
            editor: self.states.editor.as_ref(),
            wizard: self.states.wizard.as_ref(),
            create_persona: self.states.create_persona.as_ref(),
            dashboard_cursor: self.states.dashboard.cursor,
            configure_cursor: self.states.configure.cursor,
            keys_state: &self.states.keys,
            system_state: &self.states.system,
            doctor_offset: self.states.doctor.offset,
            mcp_cursor: self.states.mcp_cursor,
            new_persona_cursor: self.states.new_persona_cursor,
            confirm_state: self.states.overlay.confirm.as_ref(),
            ask_state: self.states.overlay.ask.as_ref().map(|(_, state)| state),
            choose_cursor: self
                .states
                .overlay
                .choose
                .as_ref()
                .map(|(_, state)| state.cursor),
            search_state: self.states.overlay.search.as_ref().map(|(_, state)| state),
            brain_test_state: self.states.overlay.brain_test.as_ref(),
            brain_test_spinner: self.spinner,
            reembed_elapsed_ms: self
                .reembed_since_ms
                .map(|since| now_ms.saturating_sub(since) as f64)
                .unwrap_or(0.0),
        }
    }

    fn busy_since(&self) -> Option<u64> {
        self.busy.as_ref().map(|b| b.since_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::super::snapshot::{
        ChannelDetail, ConfigSource, ConfigSources, IdentityFile, IdentitySnapshot,
        MemoryEmbedding, MemorySnapshot, NightlySnapshot,
    };
    use super::super::snapshot::{NativeKey, ResolvedHarness};
    use super::*;
    use crate::persona_complete::{PersonaCompleteness, WizardStep};
    use crate::tui::app::{RouterOptions, Screen};
    use crate::tui::log_sources;

    fn persona(name: &str) -> PersonaSnapshot {
        PersonaSnapshot {
            name: name.to_string(),
            dir: format!("/tmp/personas/{name}"),
            is_default: false,
            autostart: false,
            autostart_mode: "login".to_string(),
            autostart_via_default: false,
            chain: Vec::new(),
            native_keys: Vec::new(),
            resolved_harness: None,
            brain_configured: false,
            channels: vec!["cli only".to_string()],
            voice_provider: None,
            voice_key_env: None,
            voice_name: None,
            voice_hears: false,
            identity: IdentitySnapshot {
                files: vec![
                    IdentityFile {
                        name: "SOUL.md".to_string(),
                        path: format!("/tmp/personas/{name}/SOUL.md"),
                        present: true,
                    },
                    IdentityFile {
                        name: "IDENTITY.md".to_string(),
                        path: format!("/tmp/personas/{name}/IDENTITY.md"),
                        present: true,
                    },
                ],
                description: None,
            },
            channel_details: Vec::<ChannelDetail>::new(),
            nightly: None::<NightlySnapshot>,
            secret_names: Some(vec!["GEMINI_API_KEY".to_string()]),
            mcp_servers: Some(2),
            memory: MemorySnapshot {
                db_path: format!("/tmp/personas/{name}/memory.sqlite"),
                db_bytes: Some(4096),
                journal_rows: None,
                oldest_journal_day: None,
                drawer_counts: None,
                kb_notes: None,
                kb_links: None,
                embedding: None::<MemoryEmbedding>,
                indexed_in_space: None,
                indexed_total: None,
            },
            completeness: PersonaCompleteness {
                persona: name.to_string(),
                complete: true,
                requirements: Vec::new(),
                resume_at: WizardStep::Done,
            },
            config_sources: None::<ConfigSources>,
        }
    }

    fn host(personas: Vec<PersonaSnapshot>) -> HostSnapshot {
        HostSnapshot {
            version: "1.1.562".to_string(),
            service_active: Some(true),
            update_channel: "preview".to_string(),
            default_persona: personas.first().map(|p| p.name.clone()).unwrap_or_default(),
            personas_dir: "/tmp/personas".to_string(),
            personas,
        }
    }

    // --- canSetRelease ---------------------------------------------------

    #[test]
    fn the_release_ring_is_settable_unless_a_persona_is_selected_for_the_run() {
        assert!(can_set_release(None));
        assert!(can_set_release(Some("")));
        assert!(can_set_release(Some("   ")));
        assert!(!can_set_release(Some("alice")));
        assert!(!can_set_release(Some(" alice ")));
    }

    // --- chat banner -----------------------------------------------------

    #[test]
    fn the_chat_banner_names_the_ring_and_the_default_phantoms_autostart_mode() {
        let mut a = persona("alice");
        a.is_default = true;
        a.autostart = true;
        a.autostart_mode = "boot".to_string();
        let h = host(vec![a]);
        let status = chat_status(h.personas.first(), &h);
        assert_eq!(status.status, "channel: preview · autostart: boot");
        assert_eq!(status.color, None);
    }

    #[test]
    fn an_off_default_phantom_is_loud() {
        let mut a = persona("alice");
        a.is_default = true;
        a.autostart = false;
        let h = host(vec![a]);
        let status = chat_status(h.personas.first(), &h);
        assert_eq!(status.status, "channel: preview · autostart: off");
        assert_eq!(status.color, Some(COLOR_BAD));
    }

    #[test]
    fn a_non_default_phantom_reads_on_or_off_and_is_never_loud() {
        let mut b = persona("bob");
        b.autostart = true;
        let h = host(vec![persona("alice"), b]);
        let status = chat_status(h.personas.get(1), &h);
        assert_eq!(status.status, "channel: preview · autostart: on");
        assert_eq!(status.color, None);

        let mut c = persona("carol");
        c.autostart = false;
        let h = host(vec![persona("alice"), c]);
        let status = chat_status(h.personas.get(1), &h);
        assert_eq!(status.status, "channel: preview · autostart: off");
        assert_eq!(status.color, None, "only the default phantom goes red");
    }

    #[test]
    fn with_no_open_session_the_banner_carries_the_ring_alone() {
        let h = host(vec![persona("alice")]);
        let status = chat_status(None, &h);
        assert_eq!(status.status, "channel: preview");
        assert_eq!(status.color, None);
    }

    // --- dashboard -------------------------------------------------------

    #[test]
    fn the_dashboard_row_takes_the_resolved_harness_or_the_chain_head() {
        let mut a = persona("alice");
        a.chain = vec!["claude".to_string(), "pi".to_string()];
        a.resolved_harness = Some(ResolvedHarness {
            id: "pi".to_string(),
            path: "/usr/bin/pi".to_string(),
        });
        a.mcp_servers = None;
        let row = dashboard_persona(&a);
        assert_eq!(row.brain.as_deref(), Some("pi"));
        assert_eq!(row.channels, vec!["cli only".to_string()]);
        assert_eq!(row.memory_db_bytes, Some(4096));
        assert!(row.complete);

        let mut b = persona("bob");
        b.chain = vec!["claude".to_string()];
        let row = dashboard_persona(&b);
        assert_eq!(row.brain.as_deref(), Some("claude"), "chain[0] fallback");

        let c = persona("carol");
        let row = dashboard_persona(&c);
        assert_eq!(row.brain, None, "empty chain renders as a dash");
    }

    #[test]
    fn the_dashboard_host_maps_every_persona_and_keeps_the_host_fields() {
        let a = persona("alice");
        let b = persona("bob");
        let h = host(vec![a, b]);
        let view = dashboard_host(&h, None);
        assert_eq!(view.version, "1.1.562");
        assert_eq!(view.service_active, Some(true));
        assert_eq!(view.update_channel, "preview");
        assert_eq!(view.default_persona, "alice");
        assert_eq!(view.personas_dir, "/tmp/personas");
        assert_eq!(view.personas.len(), 2);
        assert_eq!(view.personas[0].name, "alice");
        assert_eq!(view.personas[1].name, "bob");
    }

    // --- configure -------------------------------------------------------

    #[test]
    fn the_configure_snapshot_carries_the_host_props_and_the_persona_fields() {
        let mut a = persona("alice");
        a.is_default = true;
        a.autostart = true;
        a.autostart_mode = "boot".to_string();
        a.brain_configured = true;
        a.resolved_harness = Some(ResolvedHarness {
            id: "claude".to_string(),
            path: "/usr/bin/claude".to_string(),
        });
        let h = host(vec![a, persona("bob")]);

        let snap = configure_snapshot(&h.personas[0], &h, true);
        assert_eq!(snap.name, "alice");
        assert!(snap.is_default);
        assert!(snap.autostart);
        assert_eq!(snap.autostart_mode.as_deref(), Some("boot"));
        assert!(snap.complete);
        assert_eq!(snap.release_channel, "preview");
        assert!(
            snap.can_set_default,
            "two phantoms: the default is settable"
        );
        assert!(snap.can_set_release);
        assert!(!snap.identity_missing);
        assert!(snap.brain_configured);
        assert_eq!(snap.resolved_harness.as_deref(), Some("claude"));
        assert_eq!(snap.mcp_servers, Some(2));
    }

    #[test]
    fn a_single_phantom_host_cannot_change_its_default() {
        let h = host(vec![persona("alice")]);
        let snap = configure_snapshot(&h.personas[0], &h, true);
        assert!(
            !snap.can_set_default,
            "the only phantom on a host is already the default"
        );
    }

    #[test]
    fn the_release_gate_is_carried_through_unchanged() {
        let h = host(vec![persona("alice")]);
        assert!(!configure_snapshot(&h.personas[0], &h, false).can_set_release);
    }

    #[test]
    fn a_missing_soul_or_identity_file_marks_identity_required() {
        let mut a = persona("alice");
        a.identity.files[1].present = false; // IDENTITY.md
        let h = host(vec![a]);
        assert!(configure_snapshot(&h.personas[0], &h, true).identity_missing);
    }

    #[test]
    fn a_missing_optional_agents_file_does_not_mark_identity_required() {
        let mut a = persona("alice");
        a.identity.files.push(IdentityFile {
            name: "AGENTS.md".to_string(),
            path: "/tmp/personas/alice/AGENTS.md".to_string(),
            present: false,
        });
        let h = host(vec![a]);
        assert!(!configure_snapshot(&h.personas[0], &h, true).identity_missing);
    }

    #[test]
    fn an_empty_autostart_mode_reads_as_absent_so_the_screen_defaults_to_login() {
        let mut a = persona("alice");
        a.autostart_mode = String::new();
        let h = host(vec![a]);
        let snap = configure_snapshot(&h.personas[0], &h, true);
        assert_eq!(snap.autostart_mode, None);
    }

    #[test]
    fn config_sources_and_the_embedding_never_leak_into_the_configure_snapshot() {
        // The settings screen reads the live `/status` rows, not config
        // sources: an inherited field must not change the snapshot's shape.
        let mut a = persona("alice");
        a.config_sources = Some(ConfigSources {
            brain: ConfigSource::Default,
            channels: ConfigSource::Default,
            embeddings: ConfigSource::Default,
            voice: ConfigSource::Default,
        });
        let h = host(vec![a]);
        let snap = configure_snapshot(&h.personas[0], &h, true);
        assert!(!snap.brain_configured);
        assert_eq!(snap.resolved_harness, None);
    }

    // --- keys ------------------------------------------------------------

    #[test]
    fn the_keys_snapshot_maps_the_channel_voice_and_embedding_fields() {
        let mut a = persona("alice");
        a.channels = vec!["telegram".to_string()];
        a.native_keys = vec![NativeKey {
            id: "native".to_string(),
            name: "PHANTOMBOT_PI_API_KEY".to_string(),
        }];
        a.voice_provider = Some("openai-compatible".to_string());
        a.voice_key_env = Some("PHANTOMBOT_VOICE_KEY".to_string());
        a.memory.embedding = Some(MemoryEmbedding {
            provider: "gemini".to_string(),
            model: "gemini-embedding-001".to_string(),
            dimensions: 768,
            fingerprint: "fp".to_string(),
        });

        let snap = keys_snapshot(&a);
        assert_eq!(snap.name, "alice");
        assert_eq!(snap.channels, vec!["telegram".to_string()]);
        assert_eq!(
            snap.native_keys,
            vec![KeysNativeKey {
                id: "native".to_string(),
                name: "PHANTOMBOT_PI_API_KEY".to_string(),
            }]
        );
        assert_eq!(snap.embedding_provider.as_deref(), Some("gemini"));
        assert_eq!(snap.voice_provider.as_deref(), Some("openai-compatible"));
        assert_eq!(snap.voice_key_env.as_deref(), Some("PHANTOMBOT_VOICE_KEY"));
        assert_eq!(snap.secret_names, vec!["GEMINI_API_KEY".to_string()]);
    }

    #[test]
    fn missing_secret_names_read_as_no_stored_secrets() {
        let mut a = persona("alice");
        a.secret_names = None;
        let snap = keys_snapshot(&a);
        assert!(snap.secret_names.is_empty());
    }

    // --- system ----------------------------------------------------------

    #[test]
    fn the_system_host_snapshot_carries_the_service_state_and_each_memory_db() {
        let mut a = persona("alice");
        a.is_default = true;
        a.autostart = true;
        let h = host(vec![a, persona("bob")]);
        let snap = system_host_snapshot(&h, None);
        assert_eq!(snap.service_active, Some(true));
        assert_eq!(snap.personas.len(), 2);
        assert_eq!(snap.personas[0].name, "alice");
        assert!(snap.personas[0].is_default);
        assert!(snap.personas[0].autostart);
        assert_eq!(
            snap.personas[0].memory_db_path,
            "/tmp/personas/alice/memory.sqlite"
        );
        assert_eq!(
            snap.personas[1].memory_db_path,
            "/tmp/personas/bob/memory.sqlite"
        );
    }

    #[test]
    fn an_unknown_service_state_stays_unknown() {
        let mut h = host(vec![persona("alice")]);
        h.service_active = None;
        assert_eq!(system_host_snapshot(&h, None).service_active, None);
    }

    // --- the production scene --------------------------------------------

    /// A scene mounted on `host`, with the two process-wide values pinned so
    /// the tests never read the environment or the build target.
    fn scene(host: HostSnapshot) -> AppScene {
        let mut s = AppScene::new(host, "/tmp/inbox/alice", 40);
        s.can_set_release = true;
        s.platform = Platform::Linux;
        s
    }

    fn shell_on(persona: &str) -> Shell {
        Shell::new(RouterOptions {
            start_persona: Some(persona.to_string()),
            default_persona: persona.to_string(),
            ..Default::default()
        })
    }

    fn log_line(at: i64, kind: Option<&str>, persona: Option<&str>, msg: &str) -> LogLine {
        LogLine {
            at,
            level: "info".to_string(),
            msg: msg.to_string(),
            r#type: kind.map(str::to_string),
            persona: persona.map(str::to_string),
            raw: String::new(),
        }
    }

    #[test]
    fn a_refresh_reloads_the_host_snapshot_once_per_bump() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&reads);
        let later = host(vec![persona("alice"), persona("bob")]);
        let mut s = scene(host(vec![persona("alice")])).with_host_loader(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(later.clone())
        });
        let mut sh = shell_on("alice");

        s.sync(&sh, 1_000);
        assert_eq!(reads.load(Ordering::SeqCst), 0, "no read before a write");
        assert_eq!(s.render_env().host.personas.len(), 1);

        // A row's flow ends: `FlowDone` bumps the refresh nonce.
        sh.effects.refresh();
        s.sync(&sh, 2_000);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert_eq!(
            s.render_env().host.personas.len(),
            2,
            "the phantom the write created is in the reloaded snapshot"
        );

        // The same nonce never reads again.
        s.sync(&sh, 3_000);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failed_reload_keeps_the_snapshot_the_scene_had() {
        let mut s = scene(host(vec![persona("alice")]))
            .with_host_loader(|| Err("config unreadable".to_string()));
        let mut sh = shell_on("alice");
        s.sync(&sh, 1_000);
        sh.effects.refresh();
        s.sync(&sh, 2_000);
        assert_eq!(
            s.render_env().host.personas.len(),
            1,
            "the reload error never blanks the host"
        );
        assert_eq!(s.render_env().host.personas[0].name, "alice");
    }

    #[test]
    fn the_scene_derives_the_selected_personas_settings_and_keys_snapshots() {
        let mut s = scene(host(vec![persona("alice"), persona("bob")]));
        s.sync(&shell_on("bob"), 1_000);

        let env = s.render_env();
        assert_eq!(env.persona.expect("selected persona").name, "bob");
        let configure = env.configure.expect("configure snapshot");
        assert_eq!(configure.name, "bob");
        assert!(
            configure.can_set_default,
            "two phantoms: Default is settable"
        );
        assert!(configure.can_set_release);
        assert_eq!(configure.release_channel, "preview");
        let keys = env.keys.expect("keys snapshot");
        assert_eq!(keys.name, "bob");
        assert_eq!(keys.secret_names, vec!["GEMINI_API_KEY".to_string()]);

        // The same snapshot is what the Keys screen resolves its rows against.
        let dispatch = s.dispatch_env();
        assert_eq!(dispatch.personas.len(), 2);
        assert_eq!(dispatch.keys_rows.len(), 1);
        assert_eq!(dispatch.keys_rows[0].name, "GEMINI_API_KEY");
        assert!(dispatch.keys_rows[0].set);
        assert_eq!(
            inbox_folder(dispatch.inbox),
            "cli_tui_bob",
            "the drop inbox is the active persona's conversation folder"
        );
        assert_eq!(dispatch.rows, 40);
    }

    /// The last path component of an inbox path (the folder suffix stays
    /// stable across `XDG_DATA_HOME` races in the parallel test binary).
    fn inbox_folder(path: &str) -> String {
        std::path::Path::new(path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    #[test]
    fn the_drop_inbox_is_recomputed_for_the_active_persona_after_a_switch() {
        let mut s = scene(host(vec![persona("alice"), persona("bob")]));
        let mut sh = shell_on("alice");
        s.sync(&sh, 1_000);
        assert_eq!(
            inbox_folder(s.dispatch_env().inbox),
            "cli_tui_alice",
            "the launch persona's inbox at first sync"
        );

        // Dashboard selects bob: the next sync recomputes the drop inbox for
        // the persona the chat session now opens against, not the folder the
        // app launched under.
        sh.router.set_persona("bob");
        s.sync(&sh, 2_000);
        assert_eq!(
            inbox_folder(s.dispatch_env().inbox),
            "cli_tui_bob",
            "the inbox follows the active persona across the switch"
        );
        assert_eq!(
            inbox_folder(&inbox_for_persona("bob")),
            "cli_tui_bob",
            "inboxDir(tuiConversationKey(persona)), as Chat.tsx reads it"
        );
    }

    #[test]
    fn the_release_row_follows_the_host_gate_and_an_unknown_name_falls_back() {
        let mut s = scene(host(vec![persona("alice"), persona("bob")]));
        s.can_set_release = false;
        // A router name the host no longer lists falls back to the first
        // phantom, as `host.personas.find(...) ?? host.personas[0]` does.
        s.sync(&shell_on("ghost"), 1_000);

        let env = s.render_env();
        assert_eq!(env.persona.expect("fallback persona").name, "alice");
        assert!(!env.configure.expect("configure").can_set_release);
        assert!(s.persona_present());
    }

    #[test]
    fn a_host_with_no_phantoms_has_no_persona_to_render() {
        let mut s = scene(host(Vec::new()));
        s.sync(&shell_on("alice"), 1_000);
        let env = s.render_env();
        assert!(env.persona.is_none());
        assert!(env.configure.is_none());
        assert!(env.keys.is_none());
        assert!(!s.persona_present());
    }

    #[test]
    fn a_frame_carries_the_shells_screen_state_and_overlays() {
        let mut s = scene(host(vec![persona("alice")]));
        let mut shell = shell_on("alice");
        shell.states.dashboard.cursor = 2;
        shell.states.configure.cursor = 1;
        shell.states.doctor.offset = 4;
        shell.states.mcp_cursor = -1;
        shell.states.new_persona_cursor = 2;
        shell.states.system.offset = 7;
        shell.states.chat.show_keys = true;
        s.sync(&shell, 1_000);

        let env = s.render_env();
        assert_eq!(env.dashboard_cursor, 2);
        assert_eq!(env.configure_cursor, 1);
        assert_eq!(env.doctor_offset, 4);
        assert_eq!(env.mcp_cursor, -1);
        assert_eq!(env.new_persona_cursor, 2);
        assert_eq!(env.system_state.offset, 7);
        assert!(env.confirm_state.is_none() && env.ask_state.is_none());
        assert_eq!(
            env.choose_cursor, None,
            "no choose parked: start at the initial value"
        );
    }

    #[test]
    fn the_chat_frame_reads_the_scroll_the_turn_activity_and_the_spinner() {
        let mut s = scene(host(vec![persona("alice")]));
        s.chat = Some(ChatView::new("alice", "channel: preview"));
        s.busy = Some(TurnActivity {
            since_ms: 4_000,
            activity: "thinking".to_string(),
        });
        let mut shell = shell_on("alice");
        shell.states.chat.scroll = 12;
        s.sync(&shell, 7_250);

        let env = s.render_env();
        assert_eq!(env.chat.expect("chat view").persona, "alice");
        assert_eq!(env.chat_runtime.scroll, 12);
        let busy = env.chat_runtime.busy.expect("running turn");
        assert_eq!(busy.since_ms, 4_000);
        assert_eq!(busy.activity, "thinking");
        assert_eq!(env.chat_runtime.now_ms, 7_250);
        assert_eq!(env.chat_runtime.spinner, env.brain_test_spinner);
        assert_eq!(s.busy_since(), Some(4_000));

        s.busy = None;
        s.sync(&shell, 7_250);
        assert_eq!(s.busy_since(), None);
        assert!(s.render_env().chat_runtime.busy.is_none());
    }

    #[test]
    fn typed_text_and_the_key_inspector_reach_the_painted_chat_view() {
        let mut s = scene(host(vec![persona("alice")]));
        s.chat = Some(ChatView::new("alice", "channel: preview"));
        let mut shell = shell_on("alice");
        shell.states.chat.input.text = "hello box".to_string();
        // ← twice from the end: the caret is mid-text, not at the end of the box.
        shell.states.chat.input.cursor = 7;
        shell.states.chat.show_keys = true;
        s.sync(&shell, 1_000);

        let env = s.render_env();
        let chat = env.chat.expect("chat view");
        assert_eq!(chat.input, "hello box");
        assert_eq!(chat.cursor, 7);
        assert!(chat.show_keys);
    }

    #[test]
    fn the_chat_banner_follows_the_host_and_its_persona_on_every_sync() {
        let mut s = scene(host(vec![persona("alice"), persona("bob")]));
        s.host.personas[0].is_default = true;
        s.host.personas[0].autostart = false;
        s.chat = Some(ChatView::new("alice", "channel: preview"));
        let shell = shell_on("alice");
        s.sync(&shell, 1_000);

        let chat = s.render_env().chat.expect("chat view");
        assert_eq!(chat.status, "channel: preview · autostart: off");
        assert_eq!(chat.status_color, Some(COLOR_BAD));

        // Flipping autostart and the release ring moves the header without
        // reopening the session.
        s.host.personas[0].autostart = true;
        s.host.personas[0].autostart_mode = "login".to_string();
        s.host.update_channel = "stable".to_string();
        s.sync(&shell, 2_000);

        let chat = s.render_env().chat.expect("chat view");
        assert_eq!(chat.status, "channel: stable · autostart: login");
        assert_eq!(chat.status_color, None);
    }

    #[test]
    fn a_resized_window_moves_the_dispatch_row_budget() {
        let mut s = scene(host(vec![persona("alice")]));
        let lines: Vec<LogLine> = (0..60)
            .map(|i| log_line(9_000 + i, Some("tick"), Some("alice"), "tick fired"))
            .collect();
        s.logs = Some(LogRead {
            sources: log_sources::log_sources(log_sources::LogSourcesInput::new(Vec::new())),
            lines,
            loading: false,
        });
        s.logs_for = Some((0, 0));
        let mut shell = shell_on("alice");
        shell.router.go(Screen::System);
        shell.states.system.tab = SystemTab::Logs;
        s.sync(&shell, 1_000);
        assert_eq!(s.dispatch_env().rows, 40);

        s.resize(24);
        s.sync(&shell, 2_000);
        let env = s.dispatch_env();
        assert_eq!(env.rows, 24);
        assert_eq!(
            env.system.body_rows,
            system::body_rows(60, system::log_view_rows(24) as i64),
            "the log pane's budget follows the new height"
        );
    }

    #[test]
    fn the_logs_scope_counts_what_the_current_filters_keep() {
        let mut s = scene(host(vec![persona("alice"), persona("bob")]));
        s.logs = Some(LogRead {
            sources: log_sources::log_sources(log_sources::LogSourcesInput::new(Vec::new())),
            lines: vec![
                log_line(9_000, Some("tick"), Some("alice"), "tick fired"),
                log_line(10_000, Some("audit"), Some("alice"), "file written"),
                log_line(11_000, Some("tick"), Some("bob"), "tick fired"),
                log_line(12_000, None, None, "plain line"),
            ],
            loading: false,
        });
        s.logs_for = Some((0, 0));
        let mut shell = shell_on("alice");
        shell.router.go(Screen::System);
        shell.states.system.tab = SystemTab::Logs;
        shell.states.system.r#type = "tick".to_string();
        s.sync(&shell, 20_000);

        let env = s.dispatch_env();
        assert_eq!(env.system.types, vec!["all", "tick", "audit"]);
        assert_eq!(env.system.personas, vec!["all", "alice", "bob"]);
        assert_eq!(env.system.filtered_len, 2, "the two tick lines");
        assert_eq!(env.system.source_count, 5);
        assert_eq!(
            env.system.body_rows,
            system::log_view_rows(40) as i64,
            "a 2-line stream fits the pane: no marker rows, the whole view"
        );

        // The Logs tab's read is the source the state selects, with its clock.
        let logs = s.render_env().system_logs.expect("log read");
        assert_eq!(logs.lines.len(), 4);
        assert!(!logs.loading);
        assert_eq!(logs.now_ms, 20_000.0);

        // No read yet: no types beyond `all`, nothing filtered, no source.
        shell.router.go(Screen::Chat);
        s.sync(&shell, 20_000);
        let env = s.dispatch_env();
        assert_eq!(env.system.types, vec!["all"]);
        assert_eq!(env.system.filtered_len, 0);
        assert_eq!(env.system.source_count, 0);
        assert!(s.render_env().system_logs.is_none());
    }

    #[test]
    fn the_reembed_row_measures_the_elapsed_from_the_jobs_start() {
        use super::super::reembed::ReembedState;
        let mut s = scene(host(vec![persona("alice")]));
        let mut shell = shell_on("alice");
        s.sync(&shell, 9_000);
        assert_eq!(s.reembed_since_ms, None);

        // The clock starts when the panel opens (`startedAt: Date.now()`).
        shell.router.start_reembed(
            "v1:old",
            ReembedState {
                done: 0,
                total: 10,
                path: String::new(),
                errors: 0,
                finished: false,
                error: None,
            },
        );
        s.sync(&shell, 10_000);
        assert_eq!(s.reembed_since_ms, Some(10_000));

        // A progress fact moves the counts, never the clock.
        s.sync(&shell, 10_700);
        assert_eq!(s.reembed_since_ms, Some(10_000));

        s.sync(&shell, 12_500);
        assert_eq!(s.render_env().reembed_elapsed_ms, 2_500.0);

        // Closing the panel stops the clock (`setReembed(undefined)`).
        shell.router.clear_reembed();
        s.sync(&shell, 12_500);
        assert_eq!(s.reembed_since_ms, None);
        assert_eq!(s.render_env().reembed_elapsed_ms, 0.0);
    }

    #[test]
    fn the_probed_service_state_overrides_the_snapshots_unknown() {
        let mut h = host(vec![persona("alice")]);
        h.service_active = None;
        assert_eq!(dashboard_host(&h, Some(true)).service_active, Some(true));
        assert_eq!(
            system_host_snapshot(&h, Some(true)).service_active,
            Some(true)
        );
        // No probe answer yet: the snapshot's own value stands.
        assert_eq!(dashboard_host(&h, None).service_active, None);
        assert_eq!(system_host_snapshot(&h, None).service_active, None);
        // A probe that answered beats a snapshot value: `{...host, serviceActive}`.
        h.service_active = Some(false);
        assert_eq!(dashboard_host(&h, Some(true)).service_active, Some(true));
        assert_eq!(system_host_snapshot(&h, None).service_active, Some(false));
    }

    #[test]
    fn the_scene_carries_the_probed_service_state_into_the_dashboard_view() {
        let mut h = host(vec![persona("alice")]);
        h.service_active = None;
        let mut s = scene(h);
        let mut shell = shell_on("alice");
        s.sync(&shell, 1_000);
        assert_eq!(s.render_env().host.service_active, None);

        shell.effects.service_probed(Some(true));
        s.sync(&shell, 2_000);
        assert_eq!(s.render_env().host.service_active, Some(true));
    }

    #[test]
    fn the_doctor_frame_reads_the_effects_running_flag_and_status_rows() {
        let mut s = scene(host(vec![persona("alice")]));
        let mut shell = shell_on("alice");
        let run = shell.effects.start_doctor(Some("alice"), "alice", None);
        shell.effects.set_doctor_status(
            run.token,
            Some(vec![("service".to_string(), "running".to_string())]),
        );
        s.sync(&shell, 1_000);

        let env = s.render_env();
        assert!(env.doctor_running);
        assert_eq!(
            env.doctor_status,
            vec![("service".to_string(), "running".to_string())]
        );

        shell.effects.doctor_done(run.token);
        s.sync(&shell, 2_000);
        let env = s.render_env();
        assert!(!env.doctor_running);
        assert_eq!(
            env.doctor_status,
            vec![("service".to_string(), "running".to_string())],
            "the rows stay on screen after the run finishes, as doctorStatus does"
        );
    }

    #[test]
    fn a_fresh_install_sync_builds_the_wizard_and_paints_it() {
        // `start_persona: None` (no phantom yet): the router opens on the
        // wizard; the loop builds the screen from the router state.
        let mut s = scene(host(Vec::new()));
        let mut shell = Shell::new(RouterOptions::default());
        shell.ensure_screens(&s.dispatch_env());
        s.sync(&shell, 1_000);
        let env = s.render_env();
        let wizard = env.wizard.expect("the wizard screen is mounted");
        let frame = crate::tui::app_render::render_frame(&shell.router, false, &env, 100, 40);
        assert_eq!(
            frame.canvas.screen(),
            wizard.render(env.version, 100, 40).screen()
        );
        assert!(!frame.canvas.screen().contains("no phantom selected"));
    }

    #[test]
    fn a_resumed_persona_hands_the_wizard_its_name_and_a_fresh_one_starts_empty() {
        // Resumed: the wizard's name box carries the persona being finished
        // (`props.startPersona`).
        let s = scene(host(vec![persona("alice")]));
        let mut shell = Shell::new(RouterOptions {
            start_persona: Some("alice".to_string()),
            default_persona: "alice".to_string(),
            wizard_start_at: Some(WizardStep::Identity),
            ..Default::default()
        });
        shell.ensure_screens(&s.dispatch_env());
        let wizard = shell.states.wizard.as_ref().expect("the wizard is mounted");
        assert_eq!(wizard.name_request().initial.as_deref(), Some("alice"));

        // Fresh install: nothing is pre-filled (`props.startPersona ?? ""`),
        // so typing `zed` gives `zed` and not `phantomzed` — the host's
        // default phantom is set, as it is in the running app.
        let s = scene(host(Vec::new()));
        let mut shell = Shell::new(RouterOptions {
            default_persona: "phantom".to_string(),
            ..Default::default()
        });
        shell.ensure_screens(&s.dispatch_env());
        let wizard = shell.states.wizard.as_ref().expect("the wizard is mounted");
        assert_eq!(wizard.name_request().initial.as_deref(), Some(""));
    }

    #[test]
    fn a_second_landing_on_the_wizard_mounts_it_again() {
        let s = scene(host(vec![persona("alice")]));
        let mut shell = Shell::new(RouterOptions {
            start_persona: Some("alice".to_string()),
            default_persona: "alice".to_string(),
            ..Default::default()
        });
        shell.ensure_screens(&s.dispatch_env());
        assert!(shell.states.wizard.is_none(), "not on the wizard screen");
        shell.router.go(Screen::Wizard);
        shell.states.enter_view(shell.router.view(true));
        shell.ensure_screens(&s.dispatch_env());
        assert!(
            shell.states.wizard.is_some(),
            "the wizard mounts on landing"
        );
    }

    #[test]
    fn the_create_persona_screen_mounts_with_the_existing_names() {
        let mut s = scene(host(vec![persona("alice")]));
        let mut shell = Shell::new(RouterOptions {
            start_persona: Some("alice".to_string()),
            default_persona: "alice".to_string(),
            ..Default::default()
        });
        shell.router.go(Screen::CreatePersona);
        shell.states.enter_view(shell.router.view(true));
        shell.ensure_screens(&s.dispatch_env());
        s.sync(&shell, 1_000);
        let env = s.render_env();
        assert!(env.create_persona.is_some(), "Create Persona is mounted");
        let frame = crate::tui::app_render::render_frame(&shell.router, true, &env, 100, 40);
        assert!(!frame.canvas.screen().contains("no phantom selected"));
    }

    #[test]
    fn the_system_screen_reads_its_snapshot_and_the_logs_tab_reads_its_source() {
        let mut s = scene(host(vec![persona("alice")]));
        let mut shell = shell_on("alice");
        shell.router.go(Screen::System);
        s.sync(&shell, 5_000);
        let env = s.render_env();
        let snapshot = env.system.expect("the overview snapshot is built");
        assert!(!snapshot.services.is_empty());
        assert!(env.system_logs.is_none(), "the overview tab reads nothing");

        shell.states.system.tab = SystemTab::Logs;
        s.sync(&shell, 6_000);
        let env = s.render_env();
        let logs = env.system_logs.expect("the Logs tab read its source");
        assert_eq!(
            logs.source.id,
            crate::tui::log_sources::LogSourceId::Session
        );
    }

    #[test]
    fn leaving_the_system_screen_drops_its_snapshot_and_logs() {
        let mut s = scene(host(vec![persona("alice")]));
        let mut shell = shell_on("alice");
        shell.router.go(Screen::System);
        shell.states.system.tab = SystemTab::Logs;
        s.sync(&shell, 5_000);
        assert!(s.system.is_some());
        assert!(s.logs.is_some());
        shell.router.go(Screen::Chat);
        s.sync(&shell, 6_000);
        assert!(s.system.is_none());
        assert!(s.logs.is_none());
    }

    /// `NewPersona.tsx` reads `listArchives(personasDir)` in a mount effect:
    /// the menu row's `(N available)` count is read when the screen opens and
    /// re-read on the next mount.
    #[test]
    fn the_new_persona_menu_reads_the_archive_count_when_the_screen_opens() {
        use crate::persona::archive::archive_persona;

        let base = tempfile::tempdir().unwrap();
        let personas_dir = base.path().join("personas");
        std::fs::create_dir_all(personas_dir.join("old")).unwrap();
        archive_persona(&personas_dir, "old").unwrap();

        let mut h = host(vec![persona("alice")]);
        h.personas_dir = personas_dir.to_string_lossy().into_owned();
        let mut s = scene(h);
        let mut shell = shell_on("alice");

        s.sync(&shell, 1_000);
        assert_eq!(
            s.render_env().archive_count,
            None,
            "read only on the screen"
        );

        shell.router.go(Screen::NewPersona);
        s.sync(&shell, 2_000);
        let env = s.render_env();
        assert_eq!(env.archive_count, Some(1));
        let screen = crate::tui::app_render::render_frame(&shell.router, true, &env, 100, 40)
            .canvas
            .screen();
        assert!(screen.contains("(1 available)"), "{screen}");

        // Leaving the screen unmounts it; a fresh archive is counted on the
        // next mount.
        shell.router.go(Screen::Chat);
        s.sync(&shell, 3_000);
        assert_eq!(s.render_env().archive_count, None);
        std::fs::create_dir_all(personas_dir.join("older")).unwrap();
        archive_persona(&personas_dir, "older").unwrap();
        shell.router.go(Screen::NewPersona);
        s.sync(&shell, 4_000);
        assert_eq!(s.render_env().archive_count, Some(2));
    }

    #[test]
    fn an_unreadable_archive_dir_reads_as_zero() {
        let base = tempfile::tempdir().unwrap();
        let personas_dir = base.path().join("personas");
        std::fs::create_dir_all(&personas_dir).unwrap();
        // The archive path is a regular file: the read fails and the count
        // is a zero, as `NewPersona.tsx`'s catch does.
        std::fs::write(base.path().join("personas-archive"), "not a dir").unwrap();
        let mut h = host(vec![persona("alice")]);
        h.personas_dir = personas_dir.to_string_lossy().into_owned();
        let mut s = scene(h);
        let mut shell = shell_on("alice");
        shell.router.go(Screen::NewPersona);
        s.sync(&shell, 1_000);
        assert_eq!(s.render_env().archive_count, Some(0));
    }

    /// A question parked since the last keypress must paint its own fresh
    /// state on the very next frame (`key={seq}` in App.tsx): the box of the
    /// question just answered must never bleed into the new one — a masked
    /// credential would otherwise show up in the following plain box.
    #[test]
    fn a_new_question_never_paints_the_previous_answers_text() {
        use crate::tui::app_dispatch::{dispatch, HostCommand};
        use crate::tui::app_render::render_frame;
        use crate::tui::ask::AskRequest;
        use crate::tui::keypress::decode_input;

        let typed = |raw: &str| decode_input(raw, false).expect("a keypress");
        let mut s = scene(host(vec![persona("alice")]));
        let mut shell = shell_on("alice");

        // A masked credential question is typed into and submitted.
        shell.router.park_ask(AskRequest {
            title: "OpenAI API key".to_string(),
            masked: true,
            ..Default::default()
        });
        for ch in "SECRETKEY123".chars() {
            dispatch(
                &mut shell.router,
                &mut shell.states,
                &s.dispatch_env(),
                &typed(&ch.to_string()),
            );
        }
        let answer = dispatch(
            &mut shell.router,
            &mut shell.states,
            &s.dispatch_env(),
            &typed("\r"),
        );
        assert_eq!(
            answer,
            HostCommand::Ask(Some("SECRETKEY123".to_string())),
            "the masked answer was submitted"
        );

        // The next question arrives (an unmasked one) and the loop syncs and
        // paints with no keystroke in between.
        shell.router.park_ask(AskRequest {
            title: "User ID".to_string(),
            masked: false,
            ..Default::default()
        });
        s.sync(&shell, 1_000);
        let env = s.render_env();
        let screen = render_frame(&shell.router, true, &env, 100, 40)
            .canvas
            .screen();
        assert!(screen.contains("User ID"), "the new question is on screen");
        assert!(
            !screen.contains("SECRETKEY123"),
            "the previous answer's text must not show in the new question's box\n{screen}"
        );
    }
}
