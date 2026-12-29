//! The desktop app's requests to its engine (`app/host/dispatch.ts`): one method
//! and its JSON parameters in, one JSON answer out, plus events while a turn runs.
//!
//! Trust: a turn defaults to `source: "principal"`. The only caller is the
//! principal's own PhantomChat, behind the shell's origin check. `"untrusted"`
//! is for a feature that relays someone else's text; the engine screens it.
//!
//! The engine blocks, so every call that reaches it runs on a blocking thread.
//! What a call holds (its turn id, its place under a cap) it holds until the
//! work itself has ended, also when the caller stopped waiting.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{json, Map, Value};
use tokio::sync::Notify;

use super::{
    load, lock,
    phantomchat::{ChannelListener, ChannelOptions},
    settings::Probes,
    Engine, TurnOptions,
};
use crate::{
    desktop::{CallError, CallResult},
    engine_decision_models::{check_decision_model, LiveDecisionModelBackends},
    engine_embeddings::{check_embeddings, embeddings_providers, LiveEmbeddingsBackends},
    engine_errors::EngineError,
    engine_harnesses::detect_harnesses,
    engine_phantomops::{fetch_platform_models_live, phantomops_base_url, LivePlatformFetch},
    engine_providers::{check_provider, list_providers, LiveProviderBackends},
    engine_voice::{check_voice, voice_providers},
    js, log,
    turn::harness::AbortSignal,
    voice::DeadlineVoiceHttp,
};

/// Model calls (turn, askJson, decide) at once. The bridge answers any deploy
/// of the page, so a retry loop there must not become unbounded spend on the
/// user's provider keys.
pub const MAX_RUNNING_TURNS: usize = 4;
/// Local tool runs at once: each is a real process on the principal's PC.
pub const MAX_RUNNING_TOOLS: usize = 8;
pub const DEFAULT_TOOL_TIMEOUT_MS: f64 = 120_000.0;
pub const MAX_TOOL_TIMEOUT_MS: f64 = 600_000.0;
pub const LOCAL_TOOL_NAMES: [&str; 7] = ["bash", "read", "write", "edit", "ls", "find", "grep"];

const MAX_TEXT: usize = 1_000_000;
const MAX_KEY: usize = 64 * 1024;
/// Cancels remembered for runs that have not arrived yet.
const MAX_EARLY_CANCELS: usize = 64;

/// Something the host says without being asked.
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    /// One event of a running `persona.turn`.
    Turn { turn_id: String, data: Value },
    /// A hosted PhantomChat channel changed state.
    Channel { persona: String, data: Value },
}

pub type Emit = Arc<dyn Fn(HostEvent) + Send + Sync>;

/// What one local tool gave back.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolRun {
    pub is_error: bool,
    pub output: String,
    pub exit: Option<i64>,
    pub truncated: bool,
}

/// Runs one of [`LOCAL_TOOL_NAMES`] on this PC until it ends or the signal
/// aborts it. Called on a blocking thread.
pub type ToolRunner =
    Arc<dyn Fn(&str, &Map<String, Value>, &AbortSignal) -> Result<ToolRun, String> + Send + Sync>;

type Params = Map<String, Value>;

#[derive(Default)]
struct Running {
    closed: bool,
    turns: HashMap<String, AbortSignal>,
    model_calls: usize,
    tools: HashMap<String, AbortSignal>,
    /// `tools.cancel` for a run not started yet. The calls run on several
    /// threads, so a cancel can overtake its own `tools.run`.
    early_cancels: VecDeque<String>,
}

pub struct Dispatcher {
    engine: Engine,
    info: Value,
    emit: Emit,
    run_tool: Option<ToolRunner>,
    running: Mutex<Running>,
    tool_ended: Notify,
}

/// A place under a cap, given back on drop.
struct Slot {
    owner: Arc<Dispatcher>,
    kind: SlotKind,
}

enum SlotKind {
    Turn(String),
    Model,
    Tool(String),
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut running = lock(&self.owner.running);
        match &self.kind {
            SlotKind::Turn(id) => {
                running.turns.remove(id);
                running.model_calls -= 1;
            }
            SlotKind::Model => running.model_calls -= 1,
            SlotKind::Tool(id) => {
                running.tools.remove(id);
                self.owner.tool_ended.notify_waiters();
            }
        }
    }
}

impl From<EngineError> for CallError {
    fn from(e: EngineError) -> Self {
        CallError::new(e.code.as_str(), e.message)
    }
}

fn invalid(message: impl Into<String>) -> CallError {
    CallError::new("invalid_argument", message)
}

impl Dispatcher {
    /// `info` answers the `info` method. Without `run_tool` the host refuses
    /// `tools.run`.
    pub fn new(
        engine: Engine,
        info: Value,
        emit: Emit,
        run_tool: Option<ToolRunner>,
    ) -> Arc<Dispatcher> {
        Arc::new(Dispatcher {
            engine,
            info,
            emit,
            run_tool,
            running: Mutex::default(),
            tool_ended: Notify::new(),
        })
    }

    /// Lets the engine run PhantomChat channels, and tells the page about them.
    pub fn host_channels(&self, listen: ChannelListener) {
        let emit = self.emit.clone();
        let on_status = Arc::new(move |persona: &str, data| {
            let persona = persona.to_owned();
            emit(HostEvent::Channel { persona, data })
        });
        self.engine.host_channels(listen, on_status);
    }

    /// Start every channel that has an allowlist. A failure is logged, and does
    /// not keep the others from starting.
    pub async fn autostart_channels(self: &Arc<Self>) {
        let start = |host: &Arc<Dispatcher>| {
            for name in host.engine.personas()? {
                let persona = host.engine.persona(&name)?;
                let started = persona.channel_info().and_then(|info| {
                    let answers = info["allowedNpubs"].as_array();
                    if answers.is_some_and(|npubs| !npubs.is_empty()) {
                        persona.start_channel(ChannelOptions::default())?;
                    }
                    Ok(())
                });
                if let Err(e) = started {
                    let fields = [("persona", json!(name)), ("error", json!(e.message))];
                    host.engine.run(None, || {
                        log::warn("autostart failed", &fields);
                        Ok(())
                    })?;
                }
            }
            Ok(Value::Null)
        };
        // Only a closed engine ends it early.
        let _ = self.blocking(start).await;
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Answer one method. Unknown keys in `params` never reach the engine.
    pub async fn call(self: &Arc<Self>, method: &str, params: Value) -> CallResult {
        let p = match params {
            Value::Object(p) => p,
            Value::Null => Params::new(),
            _ => return Err(invalid("params must be an object")),
        };
        match method {
            "info" => Ok(self.info.clone()),
            // Older engines had no platform models, so the page asks.
            "platformModels.supported" => Ok(json!(true)),
            "persona.turn" => self.turn(&p).await,
            "persona.askJson" => {
                let name = persona_name(&p)?;
                let options = turn_options(p.get("options"))?;
                let slot = self.model_slot()?;
                self.blocking(move |host| {
                    let _slot = slot;
                    let signal = AbortSignal::new();
                    let answer = host.engine.persona(&name)?.ask_json(&options, &signal)?;
                    Ok(answer.to_value())
                })
                .await
            }
            "persona.decide" => {
                let name = persona_name(&p)?;
                let options = record(&p, "options")?
                    .cloned()
                    .ok_or_else(|| invalid("options must be an object"))?;
                let slot = self.model_slot()?;
                self.blocking(move |host| {
                    let _slot = slot;
                    Ok(host.engine.persona(&name)?.decide(&options)?)
                })
                .await
            }
            "turn.cancel" => {
                let id = run_id(&p, "turnId")?;
                let running = lock(&self.running);
                let turn = running.turns.get(id);
                turn.inspect(|turn| turn.abort());
                Ok(json!(turn.is_some()))
            }
            "tools.run" => self.run_local_tool(&p).await,
            "tools.cancel" => Ok(json!(self.cancel_tool(run_id(&p, "callId")?))),
            _ => {
                let method = method.to_owned();
                self.blocking(move |host| host.answer(&method, &p)).await
            }
        }
    }

    /// Cancel every turn and tool, wait for them to end, and release the root.
    /// Later calls fail.
    pub async fn close(self: &Arc<Self>) {
        {
            let mut running = lock(&self.running);
            running.closed = true;
            running.tools.values().for_each(AbortSignal::abort);
        }
        // This also ends an askJson, which has no id to cancel it by.
        let _ = self
            .blocking(|host| {
                host.engine.close();
                Ok(Value::Null)
            })
            .await;
        loop {
            let ended = self.tool_ended.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            if lock(&self.running).tools.is_empty() {
                return;
            }
            ended.await;
        }
    }

    async fn blocking(
        self: &Arc<Self>,
        work: impl FnOnce(&Arc<Dispatcher>) -> CallResult + Send + 'static,
    ) -> CallResult {
        let host = self.clone();
        tokio::task::spawn_blocking(move || work(&host))
            .await
            .unwrap_or_else(|_| Err(CallError::new("internal", "the call failed unexpectedly")))
    }

    fn model_slot(self: &Arc<Self>) -> Result<Slot, CallError> {
        self.claim_model(&mut lock(&self.running))?;
        Ok(self.slot(SlotKind::Model))
    }

    fn claim_model(&self, running: &mut Running) -> Result<(), CallError> {
        if running.model_calls >= MAX_RUNNING_TURNS {
            return Err(busy(MAX_RUNNING_TURNS, "model"));
        }
        running.model_calls += 1;
        Ok(())
    }

    fn slot(self: &Arc<Self>, kind: SlotKind) -> Slot {
        Slot {
            owner: self.clone(),
            kind,
        }
    }

    async fn turn(self: &Arc<Self>, p: &Params) -> CallResult {
        let id = run_id(p, "turnId")?.to_owned();
        let name = persona_name(p)?;
        let options = TurnOptions::parse(&turn_options(p.get("options"))?)?;
        let signal = AbortSignal::new();
        let slot = {
            let mut running = lock(&self.running);
            if running.turns.contains_key(&id) {
                return Err(invalid(format!("turn {id} is already running")));
            }
            self.claim_model(&mut running)?;
            running.turns.insert(id.clone(), signal.clone());
            self.slot(SlotKind::Turn(id.clone()))
        };
        self.blocking(move |host| {
            let _slot = slot;
            let result = host
                .engine
                .persona(&name)?
                .turn(&options, &signal, &|event| {
                    (host.emit)(HostEvent::Turn {
                        turn_id: id.clone(),
                        data: event.to_value(),
                    })
                })?;
            Ok(result.to_value())
        })
        .await
    }

    async fn run_local_tool(self: &Arc<Self>, p: &Params) -> CallResult {
        let Some(run) = self.run_tool.clone() else {
            return Err(CallError::new(
                "not_supported",
                "this host cannot run local tools",
            ));
        };
        let id = run_id(p, "callId")?.to_owned();
        let tool = p.get("tool").and_then(Value::as_str);
        let tool = tool
            .and_then(|tool| LOCAL_TOOL_NAMES.into_iter().find(|name| *name == tool))
            .ok_or_else(|| {
                invalid(format!(
                    "tool must be one of {}",
                    LOCAL_TOOL_NAMES.join(", ")
                ))
            })?;
        let args = record(p, "args")?.cloned().unwrap_or_default();
        let limit_ms = match p.get("timeoutMs") {
            None => DEFAULT_TOOL_TIMEOUT_MS,
            Some(ms) => ms
                .as_f64()
                .filter(|ms| *ms > 0.0)
                .ok_or_else(|| invalid("timeoutMs must be a positive number"))?,
        };
        let limit = Duration::from_secs_f64(limit_ms.min(MAX_TOOL_TIMEOUT_MS) / 1000.0);

        let signal = AbortSignal::new();
        let slot = {
            let mut running = lock(&self.running);
            if running.closed {
                return Err(super::closed().into());
            }
            if running.tools.contains_key(&id) {
                return Err(invalid(format!("tool call {id} is already running")));
            }
            if let Some(at) = running.early_cancels.iter().position(|early| *early == id) {
                running.early_cancels.remove(at);
                return Ok(json!({"status": "cancelled", "output": "Operation aborted"}));
            }
            if running.tools.len() >= MAX_RUNNING_TOOLS {
                return Err(busy(MAX_RUNNING_TOOLS, "tool"));
            }
            running.tools.insert(id.clone(), signal.clone());
            self.slot(SlotKind::Tool(id))
        };
        let tool_signal = signal.clone();
        let mut job = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            run(tool, &args, &tool_signal)
        });
        let (done, timed_out) = match tokio::time::timeout(limit, &mut job).await {
            Ok(done) => (done, false),
            Err(_) => {
                signal.abort();
                (job.await, true)
            }
        };
        let done = done.unwrap_or_else(|_| Err("The tool failed unexpectedly.".into()));
        let done = done.unwrap_or_else(|output| ToolRun {
            is_error: true,
            output,
            ..ToolRun::default()
        });
        let status = match done.is_error {
            _ if timed_out => "timeout",
            _ if signal.is_aborted() => "cancelled",
            true => "error",
            false => "ok",
        };
        let mut out = json!({"status": status, "output": done.output});
        if let Some(exit) = done.exit {
            out["exit"] = json!(exit);
        }
        if done.truncated {
            out["truncated"] = json!(true);
        }
        Ok(out)
    }

    /// `false` when no such run is going.
    fn cancel_tool(&self, id: &str) -> bool {
        let mut running = lock(&self.running);
        if let Some(signal) = running.tools.get(id) {
            signal.abort();
            return true;
        }
        if !running.early_cancels.iter().any(|early| early == id) {
            if running.early_cancels.len() == MAX_EARLY_CANCELS {
                running.early_cancels.pop_front();
            }
            running.early_cancels.push_back(id.to_owned());
        }
        false
    }

    /// The methods that need no more than the engine.
    fn answer(&self, method: &str, p: &Params) -> CallResult {
        let engine = &self.engine;
        let persona = || Ok::<_, CallError>(engine.persona(&persona_name(p)?)?);
        let options = || Ok::<_, CallError>(record(p, "options")?.cloned().unwrap_or_default());
        Ok(match method {
            "personas.list" => json!(engine.personas()?),
            "personas.exists" => json!(engine.persona_exists(&persona_name(p)?)?),
            "personas.create" => {
                engine.create_persona(&persona_name(p)?, &options()?)?;
                Value::Null
            }
            "personas.delete" => json!(engine.delete_persona(&persona_name(p)?)?),
            "providers.list" => engine.run(None, || Ok(list_providers()))?,
            "providers.check" => {
                let provider = text(p, "provider", 64)?;
                // An empty key is a real question for key-optional providers.
                let (key, url) = (api_key(p, MAX_KEY)?, opt_text(p, "baseUrl")?);
                let check = || check_provider(provider, key, url, &LiveProviderBackends);
                engine.run(None, check)?.to_value()
            }
            "harnesses.detect" => {
                let found = engine.run(None, || Ok(detect_harnesses(&load(None)?)))?;
                found.iter().map(|harness| harness.to_value()).collect()
            }
            "voiceModels.providers" => engine.run(None, || Ok(voice_providers()))?,
            "voiceModels.check" => {
                engine.run(None, || check_voice(p, &mut DeadlineVoiceHttp::new()))?
            }
            "decisionModels.check" => {
                let (provider, key) = (text(p, "provider", 64)?, api_key(p, MAX_KEY)?);
                let check = || check_decision_model(provider, key, &LiveDecisionModelBackends);
                engine.run(None, check)?.to_value()
            }
            "embeddings.providers" => {
                let known = engine.run(None, || Ok(embeddings_providers()))?;
                known.iter().map(|provider| provider.to_value()).collect()
            }
            "embeddings.check" => {
                let mut input = json!({"provider": text(p, "provider", 64)?});
                for key in ["apiKey", "baseUrl", "model"] {
                    if let Some(value) = opt_text(p, key)? {
                        input[key] = json!(value);
                    }
                }
                let check = || check_embeddings(&input, &LiveEmbeddingsBackends);
                engine.run(None, check)?.to_value()
            }
            "platformModels.check" => {
                let token = js::trim(api_key(p, 4096)?);
                engine.run(None, || {
                    if token.is_empty() {
                        return Ok(json!({"status": "unavailable", "detail": "no token"}));
                    }
                    let url = phantomops_base_url(None);
                    Ok(fetch_platform_models_live(&url, token).to_json())
                })?
            }
            "persona.platformModels" => persona()?
                .platform_models(&mut LivePlatformFetch)?
                .to_json(),
            "persona.configure" => {
                let config = record(p, "config")?;
                let config = config.ok_or_else(|| invalid("config must be an object"))?;
                persona()?.configure(config, &mut LivePlatformFetch)?;
                Value::Null
            }
            "persona.settings" => persona()?.settings()?,
            "persona.settingsCheck" => {
                let slot = record(p, "slot")?;
                let slot = slot.ok_or_else(|| invalid("slot must be an object"))?;
                persona()?.settings_check(slot, &mut Probes::live(&mut DeadlineVoiceHttp::new()))?
            }
            "persona.settingsSave" => {
                let config = record(p, "config")?;
                let config = config.ok_or_else(|| invalid("config must be an object"))?;
                let http = &mut DeadlineVoiceHttp::new();
                let mut probes = Probes::live(http);
                persona()?.settings_save(config, &mut probes, &mut LivePlatformFetch)?;
                Value::Null
            }
            "persona.brain" => persona()?.brain()?.to_value(),
            "persona.brainCheck" => persona()?.brain_check(&LiveProviderBackends)?.to_value(),
            "persona.secrets.set" => {
                let (name, value) = (text(p, "name", 128)?, text(p, "value", MAX_KEY)?);
                persona()?.set_secret(name, value)?;
                Value::Null
            }
            "persona.secrets.has" => json!(persona()?.has_secret(text(p, "name", 128)?)?),
            "persona.secrets.delete" => {
                persona()?.delete_secret(text(p, "name", 128)?)?;
                Value::Null
            }
            "persona.memory.search" => {
                persona()?.search_memory(text(p, "query", MAX_TEXT)?, &options()?)?
            }
            "persona.memory.capture" => {
                persona()?.capture_memory(text(p, "text", MAX_TEXT)?, &options()?)?;
                Value::Null
            }
            "persona.memory.refresh" => persona()?.refresh_memory()?,
            "persona.phantomchat.info" => persona()?.channel_info()?,
            "persona.phantomchat.allow" => {
                let relays = opt_strings(p, "relays")?;
                persona()?.allow_npub(npub(p)?, relays)?
            }
            "persona.phantomchat.disallow" => persona()?.disallow_npub(npub(p)?)?,
            "persona.phantomchat.start" => {
                let name = opt_text(p, "displayName")?;
                persona()?.start_channel(ChannelOptions {
                    relays: opt_strings(p, "relays")?,
                    display_name: name.map(|name| name.chars().take(70).collect()),
                })?
            }
            "persona.phantomchat.stop" => {
                persona()?.stop_channel();
                Value::Null
            }
            "persona.phantomchat.status" => persona()?.channel_status(),
            _ => return Err(invalid(format!("unknown method {method}"))),
        })
    }
}

fn busy(cap: usize, what: &str) -> CallError {
    let message = format!("{cap} {what} calls already running; wait or cancel one");
    CallError::new("busy", message)
}

/// A non-empty string of at most `max` UTF-16 units.
fn text<'p>(p: &'p Params, key: &str, max: usize) -> Result<&'p str, CallError> {
    let value = p.get(key).and_then(Value::as_str);
    value
        .filter(|s| !s.is_empty() && js_len(s) <= max)
        .ok_or_else(|| invalid(format!("{key} must be a non-empty string")))
}

fn opt_text<'p>(p: &'p Params, key: &str) -> Result<Option<&'p str>, CallError> {
    match p.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(invalid(format!("{key} must be a string"))),
    }
}

fn opt_strings(p: &Params, key: &str) -> Result<Option<Vec<String>>, CallError> {
    let Some(value) = p.get(key) else {
        return Ok(None);
    };
    let short = |v: &Value| Some(v.as_str().filter(|s| js_len(s) <= 512)?.to_owned());
    let list = value.as_array().filter(|list| list.len() <= 32);
    list.and_then(|list| list.iter().map(short).collect())
        .map(Some)
        .ok_or_else(|| invalid(format!("{key} must be a list of strings")))
}

/// Checked for its shape only, so a secret key pasted here stops at the door.
fn npub(p: &Params) -> Result<&str, CallError> {
    let npub = text(p, "npub", 128)?;
    let data = npub.strip_prefix("npub1").unwrap_or_default();
    let known = |b: u8| b"023456789acdefghjklmnpqrstuvwxyz".contains(&b);
    if data.len() != 58 || !data.bytes().all(known) {
        return Err(invalid("npub must be an npub1… key"));
    }
    Ok(npub)
}

fn api_key(p: &Params, max: usize) -> Result<&str, CallError> {
    match p.get("apiKey") {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(key)) if js_len(key) <= max => Ok(key),
        Some(_) => Err(invalid("apiKey must be a string")),
    }
}

fn record<'p>(p: &'p Params, key: &str) -> Result<Option<&'p Params>, CallError> {
    match p.get(key) {
        None => Ok(None),
        Some(Value::Object(value)) => Ok(Some(value)),
        Some(_) => Err(invalid(format!("{key} must be an object"))),
    }
}

/// The engine checks the name too; this keeps paths and odd bytes out early.
fn persona_name(p: &Params) -> Result<String, CallError> {
    let name = text(p, "persona", 64)?;
    let known = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    if !name.bytes().all(known) || name.starts_with(['-', '_']) {
        return Err(invalid("persona must be letters, digits, - or _"));
    }
    Ok(name.to_owned())
}

/// `turnId` or `callId`.
fn run_id<'p>(p: &'p Params, key: &str) -> Result<&'p str, CallError> {
    let id = text(p, key, 128)?;
    let known = |b: u8| b.is_ascii_alphanumeric() || b"_.:-".contains(&b);
    if !id.bytes().all(known) {
        let message = format!("{key} must be letters, digits, ., :, - or _");
        return Err(invalid(message));
    }
    Ok(id)
}

/// A turn's options with `source` filled in. The engine reads only the keys it
/// documents and checks each.
fn turn_options(raw: Option<&Value>) -> Result<Params, CallError> {
    let raw = raw.and_then(Value::as_object);
    let mut options = raw
        .cloned()
        .ok_or_else(|| invalid("options must be an object"))?;
    text(&options, "message", MAX_TEXT)?;
    let source = options.entry("source").or_insert(Value::Null);
    match source.as_str() {
        Some("principal" | "untrusted") => {}
        None if source.is_null() => *source = json!("principal"),
        _ => return Err(invalid("source must be \"principal\" or \"untrusted\"")),
    }
    Ok(options)
}

/// `s.length`.
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}
