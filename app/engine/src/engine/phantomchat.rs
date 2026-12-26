//! The PhantomChat channel the engine hosts per persona
//! (`src/engine/phantomchat.ts`): its allowlist, and starting, stopping and
//! restarting the listener with a status the app can follow.
//!
//! A persona with no allowlist (or only trust-on-first-use) does not start: an
//! app-hosted persona always has a principal. The allowlist is read at start, so
//! a change to it restarts a running channel.
//!
//! The listener itself is given by the host ([`Engine::host_channels`]). It runs
//! on a thread of its own, inside the persona's scope.

use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    thread::{self, JoinHandle},
};

use serde_json::{json, Value};

use super::{invalid, lock, write_failed, Engine, Persona, Result};
use crate::{
    channels::{
        phantomchat::persona_store::{self, SaveChannel},
        relays_source::fetch_canonical_relays,
    },
    config::Config,
    engine_errors::{EngineError, EngineErrorCode},
    engine_scope::{run_in_engine_scope, EngineScope},
    js,
    persona::decode_npub_to_hex,
    phantomchat_cli::{allow_npub, persona_listing, AllowError},
    turn::harness::{AbortSignal, Harness},
};

/// What a listener runs on.
pub struct ChannelSpec {
    pub persona: String,
    pub agent_dir: PathBuf,
    pub config: Config,
    /// What answers its messages.
    pub harnesses: Vec<Arc<dyn Harness>>,
    pub npub: String,
    pub relays: Vec<String>,
    /// The name in the published profile.
    pub display_name: String,
}

/// Runs one channel until the signal aborts it, and calls `ready` once it
/// listens. An error before that refuses the start; a later one is the status
/// "failed".
pub type ChannelListener = Arc<
    dyn Fn(ChannelSpec, &AbortSignal, &dyn Fn()) -> std::result::Result<(), String> + Send + Sync,
>;

/// Hears each status of each persona's channel.
pub type OnChannelStatus = Arc<dyn Fn(&str, Value) + Send + Sync>;

pub(super) struct ChannelHost {
    listen: ChannelListener,
    on_status: OnChannelStatus,
}

/// `PhantomchatStartOptions`.
#[derive(Debug, Clone, Default)]
pub struct ChannelOptions {
    /// Instead of the persona's cached list.
    pub relays: Option<Vec<String>>,
    /// Default: the persona's name, capitalised.
    pub display_name: Option<String>,
}

/// `PhantomchatRestart`: what a changed setting did to the channel. The change
/// itself is on disk either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelRestart {
    /// Nothing changed, or the channel is not running.
    None,
    Restarted,
    Failed(String),
}

impl ChannelRestart {
    /// Adds `restart` and `error` to an answer.
    fn report(&self, mut answer: Value) -> Value {
        answer["restart"] = json!(match self {
            ChannelRestart::None => "none",
            ChannelRestart::Restarted => "restarted",
            ChannelRestart::Failed(_) => "failed",
        });
        if let ChannelRestart::Failed(error) = self {
            answer["error"] = json!(error);
        }
        answer
    }
}

#[derive(Clone, Default)]
enum Status {
    #[default]
    Stopped,
    /// Ended by itself or by a stop, after it had an identity.
    Ended {
        npub: String,
    },
    Starting,
    Running {
        npub: String,
        relays: usize,
    },
    Failed {
        npub: Option<String>,
        error: String,
    },
}

impl Status {
    fn to_value(&self) -> Value {
        match self {
            Status::Stopped => json!({"state": "stopped"}),
            Status::Ended { npub } => json!({"npub": npub, "state": "stopped"}),
            Status::Starting => json!({"state": "starting"}),
            Status::Running { npub, relays } => {
                json!({"npub": npub, "state": "running", "relays": relays})
            }
            Status::Failed { npub: None, error } => json!({"state": "failed", "error": error}),
            Status::Failed {
                npub: Some(npub),
                error,
            } => json!({"npub": npub, "state": "failed", "error": error}),
        }
    }
}

/// One persona's channel.
#[derive(Default)]
pub(super) struct Channel {
    /// Held through a start, a stop or a restart, so they never overlap.
    control: Mutex<Control>,
    status: Mutex<Status>,
}

#[derive(Default)]
struct Control {
    listener: Option<(AbortSignal, JoinHandle<()>)>,
    options: ChannelOptions,
}

impl Channel {
    fn set(&self, host: Option<&ChannelHost>, persona: &str, status: Status) {
        let value = status.to_value();
        *lock(&self.status) = status;
        if let Some(host) = host {
            (host.on_status)(persona, value);
        }
    }

    fn running(&self) -> bool {
        matches!(*lock(&self.status), Status::Running { .. })
    }

    fn stop(&self, control: &mut Control, host: Option<&ChannelHost>, persona: &str) {
        if let Some((signal, listener)) = control.listener.take() {
            signal.abort();
            let _ = listener.join();
        }
        let status = lock(&self.status).clone();
        if !matches!(status, Status::Stopped | Status::Ended { .. }) {
            self.set(host, persona, Status::Stopped);
        }
    }
}

impl Engine {
    /// How this host runs PhantomChat channels. Without it a start is refused.
    /// The first call counts.
    pub fn host_channels(&self, listen: ChannelListener, on_status: OnChannelStatus) {
        let _ = self
            .channel_host
            .set(Arc::new(ChannelHost { listen, on_status }));
    }

    fn channel(&self, persona: &str) -> Arc<Channel> {
        let mut channels = lock(&self.channels);
        channels.entry(persona.to_owned()).or_default().clone()
    }

    /// For a persona about to be deleted: no new messages, and nothing kept.
    pub(super) fn drop_channel(&self, persona: &str) {
        let channel = lock(&self.channels).remove(persona);
        if let Some(channel) = channel {
            let mut control = lock(&channel.control);
            channel.stop(
                &mut control,
                self.channel_host.get().map(Arc::as_ref),
                persona,
            );
        }
    }
}

impl Persona<'_> {
    /// `phantomchat.info()`: npub, whether the channel is set up, and who it
    /// answers. Never mints a key.
    pub fn channel_info(&self) -> Result<Value> {
        self.run(|| {
            let row = persona_listing(&self.name, &self.home()?.1);
            Ok(json!({
                "npub": row.npub,
                "configured": row.phantomchat,
                "allowedNpubs": row.allowed_npubs,
            }))
        })
    }

    /// `phantomchat.allow(npub, { relays })`: answer `npub` as the principal.
    /// Creates the identity and the channel file on first use, with `relays`
    /// only for a new file.
    pub fn allow_npub(&self, npub: &str, relays: Option<Vec<String>>) -> Result<Value> {
        check_relays(relays.as_deref())?;
        let (own, added) = self.engine.change(&self.name, || {
            let dir = self.home()?.1;
            let mut fetch = || relays.clone().or_else(fetch_canonical_relays);
            allow_npub(&dir, npub, &mut fetch).map_err(|e| match e {
                AllowError::BadNpub(message) => invalid(message),
                AllowError::Failed(message) => write_failed(message),
            })
        })?;
        let restart = self.restart_if(added);
        Ok(restart.report(json!({"npub": own, "added": added})))
    }

    /// `phantomchat.disallow(npub)`. The last npub cannot go: an empty list is
    /// an open bot to every other reader of the file.
    pub fn disallow_npub(&self, npub: &str) -> Result<Value> {
        let removed = self.engine.change(&self.name, || {
            let dir = self.home()?.1;
            let wanted = Some(js::trim(npub)).filter(|npub| npub.starts_with("npub1"));
            let hex = wanted
                .and_then(decode_npub_to_hex)
                .ok_or_else(|| invalid(format!("not a valid npub: {npub}")))?;
            remove_npub(&dir, &hex)
        })?;
        let restart = self.restart_if(removed);
        Ok(restart.report(json!({"removed": removed})))
    }

    /// `phantomchat.start(options)`: the status once it listens. A running
    /// channel is left as it is.
    pub fn start_channel(&self, options: ChannelOptions) -> Result<Value> {
        self.engine.assert_open()?;
        let channel = self.engine.channel(&self.name);
        let mut control = lock(&channel.control);
        if !channel.running() {
            check_relays(options.relays.as_deref())?;
            control.options = options;
            self.launch(&channel, &mut control)?;
        }
        let status = lock(&channel.status).to_value();
        Ok(status)
    }

    /// `phantomchat.stop()`: returns once it has ended.
    pub fn stop_channel(&self) {
        let channel = self.engine.channel(&self.name);
        let mut control = lock(&channel.control);
        channel.stop(&mut control, self.channel_host(), &self.name);
    }

    /// `phantomchat.status()`.
    pub fn channel_status(&self) -> Value {
        let status = lock(&self.engine.channel(&self.name).status).to_value();
        status
    }

    fn channel_host(&self) -> Option<&ChannelHost> {
        self.engine.channel_host.get().map(Arc::as_ref)
    }

    fn restart_if(&self, changed: bool) -> ChannelRestart {
        match changed {
            true => self.restart_channel(),
            false => ChannelRestart::None,
        }
    }

    /// Restart a running channel, so it reads the persona's settings again.
    /// Never fails: the caller's change has landed, so a failed restart is a
    /// result and the status "failed".
    pub(super) fn restart_channel(&self) -> ChannelRestart {
        let channel = self.engine.channel(&self.name);
        let mut control = lock(&channel.control);
        if !channel.running() {
            return ChannelRestart::None;
        }
        channel.stop(&mut control, self.channel_host(), &self.name);
        match self.launch(&channel, &mut control) {
            Ok(()) => ChannelRestart::Restarted,
            Err(e) => ChannelRestart::Failed(e.message),
        }
    }

    fn launch(&self, channel: &Arc<Channel>, control: &mut Control) -> Result<()> {
        // One that failed by itself: its thread is on its way out.
        if let Some((_, listener)) = control.listener.take() {
            let _ = listener.join();
        }
        channel.set(self.channel_host(), &self.name, Status::Starting);
        let started = self.spawn_listener(channel, &control.options);
        match started {
            Ok(listener) => control.listener = Some(listener),
            Err(e) => {
                let error = e.message.clone();
                let status = Status::Failed { npub: None, error };
                channel.set(self.channel_host(), &self.name, status);
                return Err(e);
            }
        }
        Ok(())
    }

    fn channel_spec(&self, options: &ChannelOptions) -> Result<ChannelSpec> {
        let (config, harnesses) = self.runtime()?;
        let agent_dir = config.personas_dir.join(&self.name);
        let has = |what: &str| {
            not_configured(format!(
                "persona '{}' has {what} PhantomChat allowlist; call phantomchat.allow(npub) first",
                self.name
            ))
        };
        let file = persona_store::load(&agent_dir).ok_or_else(|| has("no"))?;
        if file.allowed_hex.is_empty() {
            return Err(has("an empty"));
        }
        let name = options.display_name.as_deref().map(js::trim);
        let display_name = match name.filter(|name| !name.is_empty()) {
            Some(name) => name.to_owned(),
            None => self.name[..1].to_uppercase() + &self.name[1..],
        };
        Ok(ChannelSpec {
            persona: self.name.clone(),
            agent_dir,
            config,
            harnesses,
            npub: file.identity.npub,
            relays: options.relays.clone().unwrap_or(file.relays),
            display_name,
        })
    }

    /// Returns once the listener listens, or with why it does not.
    fn spawn_listener(
        &self,
        channel: &Arc<Channel>,
        options: &ChannelOptions,
    ) -> Result<(AbortSignal, JoinHandle<()>)> {
        let host = self.engine.channel_host.get().cloned();
        let host = host.ok_or_else(|| not_configured("this host cannot run PhantomChat"))?;
        let signal = AbortSignal::new();
        // Close and delete wait for this, so also for the listener.
        let active = self.engine.begin(&self.name, &signal, true)?;
        let spec = self.run(|| self.channel_spec(options))?;
        let scope = EngineScope {
            persona: Some(self.name.clone()),
            ..self.engine.scope.clone()
        };
        let (npub, relays) = (spec.npub.clone(), spec.relays.len());
        let (started, starting) = mpsc::channel();
        let (channel, abort) = (channel.clone(), signal.clone());
        let work = move || {
            let _active = active;
            let persona = spec.persona.clone();
            let set = |status| channel.set(Some(&host), &persona, status);
            let running = Mutex::new(false);
            let ready = || {
                if !std::mem::replace(&mut *lock(&running), true) {
                    let npub = npub.clone();
                    set(Status::Running { npub, relays });
                    let _ = started.send(Ok(()));
                }
            };
            let listen = || run_in_engine_scope(scope, || (host.listen)(spec, &abort, &ready));
            let ended = catch_unwind(AssertUnwindSafe(listen))
                .unwrap_or_else(|_| Err("the channel stopped unexpectedly".into()));
            let was_running = *lock(&running);
            match ended {
                _ if !was_running => {
                    let error = ended.err();
                    let error = error.unwrap_or_else(|| "the channel stopped at once".into());
                    let _ = started.send(Err(error));
                }
                Err(error) if !abort.is_aborted() => {
                    let npub = Some(npub.clone());
                    set(Status::Failed { npub, error });
                }
                _ => set(Status::Ended { npub: npub.clone() }),
            }
        };
        let thread = thread::Builder::new().name(format!("phantomchat-{}", self.name));
        let listener = thread
            .spawn(work)
            .map_err(|e| not_configured(e.to_string()))?;
        match starting.recv() {
            Ok(Ok(())) => Ok((signal, listener)),
            Ok(Err(error)) => Err(not_configured(error)),
            Err(_) => Err(not_configured("the channel stopped unexpectedly")),
        }
    }
}

fn not_configured(message: impl Into<String>) -> EngineError {
    EngineError::new(EngineErrorCode::NotConfigured, message)
}

fn check_relays(relays: Option<&[String]>) -> Result<()> {
    let valid = |url: &String| {
        let url = js::trim(url);
        (url.starts_with("wss://") || url.starts_with("ws://"))
            && !url.contains(|c: char| c == ',' || c.is_whitespace())
    };
    match relays {
        Some(relays) if relays.is_empty() || !relays.iter().all(valid) => Err(invalid(
            "relays must be a non-empty list of wss:// or ws:// URLs",
        )),
        _ => Ok(()),
    }
}

fn remove_npub(agent_dir: &Path, hex: &str) -> Result<bool> {
    let Some(file) = persona_store::load(agent_dir) else {
        return Ok(false);
    };
    let mut keep = file.allowed_npubs.clone();
    keep.retain(|npub| decode_npub_to_hex(npub).as_deref() != Some(hex));
    if keep.len() == file.allowed_npubs.len() {
        return Ok(false);
    }
    if keep.is_empty() {
        return Err(invalid(
            "cannot remove the last allowed npub; delete the persona instead",
        ));
    }
    let data = SaveChannel {
        nsec: file.identity.nsec,
        relays: file.relays,
        allowed_npubs: keep,
        tofu: Some(false),
        greeted: None,
    };
    persona_store::save(agent_dir, &data).map_err(write_failed)?;
    Ok(true)
}
