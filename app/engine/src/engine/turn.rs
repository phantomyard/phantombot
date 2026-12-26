//! Turns, structured answers and decisions of one persona (`persona.turn`,
//! `persona.askJson`, `persona.decide`).

use std::{
    cell::Cell,
    io::{self, Write},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
};

use serde_json::{json, Map, Value};

use super::{about, invalid, lock, Engine, Persona, Result};
use crate::{
    ask::turn_error_message,
    channels::daemon_turn::{apply_turn_hooks, build_turn_hooks, extract_durable_facts},
    config::{
        harness_availability::{missing_warning, resolve_harness_bins_for_config},
        Config,
    },
    engine_errors::{EngineError, EngineErrorCode},
    engine_scope::inherit_scope,
    js, log,
    memory::{
        api::{TurnOrigin, TurnStore},
        store,
    },
    notify::{run_notify, RunNotifyInput},
    sandbox::host::PersonaHost,
    turn::{
        chain::build_harness_chain,
        decision_model::{
            decision_model_decide, DecisionModelAnswer, DecisionModelDecision,
            DecisionModelQuestion, DecisionRequest,
        },
        harness::{AbortSignal, Harness, HarnessChunk, KillCause, ToolsMode},
        orchestrator::{run_turn_streaming, ReplyAudience, ScreenAction, ScreenVerdict, TurnInput},
        screen::{make_screener, ScreenFnBox, ScreenerDeps},
        structured::{
            parse_json_reply, structured_output_instruction, structured_retry_message, ParseOutcome,
        },
    },
};

/// `APP_CONVERSATION_PREFIX`: an app's conversations never collide with a chat
/// channel's.
pub(super) const CONVERSATION_PREFIX: &str = "app:";
const MAX_CONVERSATION_KEY: usize = 200;
const DEFAULT_DECIDE_TIMEOUT_MS: u64 = 5000;
/// Harnesses whose tool-less mode is READ-ONLY: codex keeps a shell for reads,
/// enough to read `identity.json` and the vault and quote them back.
const READ_ONLY_TOOLLESS: &[&str] = &["codex"];

/// `tools`: what the model may run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Tools {
    #[default]
    None,
    Full,
    Allow(Vec<String>),
}

/// `TurnOptions`.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOptions {
    pub message: String,
    /// `source: "principal"`, the owner from the app's own code. Everything
    /// else (`"untrusted"`) goes through the threat screen first.
    pub principal: bool,
    /// History is kept under it; without one the turn is stateless.
    pub conversation: Option<String>,
    pub history: Option<bool>,
    pub tools: Option<Tools>,
    pub instructions: Option<String>,
    pub working_dir: Option<PathBuf>,
}

impl TurnOptions {
    /// Read the app's JSON; keys the engine does not document are ignored.
    pub fn parse(raw: &Map<String, Value>) -> Result<TurnOptions> {
        let text = |key: &str| match raw.get(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(invalid(format!("{key} must be a string"))),
        };
        let message = text("message")?.filter(|m| !js::trim(m).is_empty());
        let message = message.ok_or_else(|| invalid("message must be a non-empty string"))?;
        let principal = match raw.get("source").and_then(Value::as_str) {
            Some("principal") => true,
            Some("untrusted") => false,
            _ => {
                return Err(invalid(
                    "source is required: 'untrusted' (screened) or 'principal' (the owner, from your own code)",
                ))
            }
        };
        let conversation = text("conversation")?;
        if let Some(key) = &conversation {
            let length = key.encode_utf16().count();
            if !(1..=MAX_CONVERSATION_KEY).contains(&length)
                || key.contains(|c| js::is_space(c) || c == '\0')
            {
                return Err(invalid(format!(
                    "conversation must be 1-{MAX_CONVERSATION_KEY} characters without whitespace"
                )));
            }
        }
        let tools = match raw.get("tools") {
            None => None,
            Some(Value::String(s)) if s == "none" => Some(Tools::None),
            Some(Value::String(s)) if s == "full" => Some(Tools::Full),
            Some(other) => {
                let allow = other.get("allow").cloned().unwrap_or_default();
                let allow = serde_json::from_value(allow)
                    .map_err(|_| invalid("tools must be 'none', 'full' or { allow: string[] }"))?;
                Some(Tools::Allow(allow))
            }
        };
        let working_dir = text("workingDir")?.map(PathBuf::from);
        if working_dir.as_ref().is_some_and(|dir| !dir.is_absolute()) {
            return Err(invalid("workingDir must be an absolute path"));
        }
        let history = match raw.get("history") {
            None => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => return Err(invalid("history must be a boolean")),
        };
        Ok(TurnOptions {
            message,
            principal,
            conversation,
            history,
            tools,
            instructions: text("instructions")?,
            working_dir,
        })
    }

    fn conversation_key(&self) -> String {
        let key = self.conversation.as_deref().unwrap_or("default");
        format!("{CONVERSATION_PREFIX}{key}")
    }
}

/// `EngineEvent`: all an application sees of a running turn.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    Text(String),
    Tool {
        title: String,
        kind: String,
        locations: Vec<String>,
    },
    Status(String),
    Done(String),
    Held(String),
    Error {
        code: EngineErrorCode,
        message: String,
    },
}

impl EngineEvent {
    pub fn to_value(&self) -> Value {
        match self {
            EngineEvent::Text(text) => json!({"type": "text", "text": text}),
            EngineEvent::Tool {
                title,
                kind,
                locations,
            } => json!({"type": "tool", "title": title, "kind": kind, "locations": locations}),
            EngineEvent::Status(note) => json!({"type": "status", "note": note}),
            EngineEvent::Done(text) => json!({"type": "done", "text": text, "held": false}),
            EngineEvent::Held(message) => json!({"type": "held", "message": message}),
            EngineEvent::Error { code, message } => {
                json!({"type": "error", "code": code.as_str(), "message": message})
            }
        }
    }

    /// `toEngineEvent`. `None` for a liveness heartbeat. `aborted` tells a
    /// cancellation from a failure: a killed harness reports both the same way.
    fn of(chunk: &HarnessChunk, aborted: bool) -> Option<EngineEvent> {
        Some(match chunk {
            HarnessChunk::Text(text) => EngineEvent::Text(text.clone()),
            HarnessChunk::Heartbeat => return None,
            HarnessChunk::Progress {
                tool: Some(tool), ..
            } => EngineEvent::Tool {
                title: tool.title.clone(),
                kind: tool.kind.clone(),
                locations: tool.locations.iter().map(|l| l.path.clone()).collect(),
            },
            HarnessChunk::Progress { note, tool: None } | HarnessChunk::Replay(note) => {
                EngineEvent::Status(note.clone())
            }
            HarnessChunk::Done {
                final_text, meta, ..
            } => match meta.get("screenedHold") {
                Some(Value::Bool(true)) => EngineEvent::Held(final_text.clone()),
                _ => EngineEvent::Done(final_text.clone()),
            },
            HarnessChunk::Error(e) => EngineEvent::Error {
                code: if aborted || e.kill_cause == Some(KillCause::Aborted) {
                    EngineErrorCode::Cancelled
                } else {
                    EngineErrorCode::HarnessFailed
                },
                message: e.error.clone(),
            },
        })
    }
}

/// `TurnResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnResult {
    pub text: String,
    /// The threat screen held the message; `text` is the notice.
    pub held: bool,
    pub conversation: String,
}

impl TurnResult {
    pub fn to_value(&self) -> Value {
        json!({"text": self.text, "held": self.held, "conversation": self.conversation})
    }
}

/// `StructuredResult`.
#[derive(Debug, Clone, PartialEq)]
pub struct StructuredResult {
    pub turn: TurnResult,
    pub value: Value,
    /// 1 when the first answer was usable.
    pub attempts: u64,
}

impl StructuredResult {
    pub fn to_value(&self) -> Value {
        let mut out = self.turn.to_value();
        out["value"] = self.value.clone();
        out["attempts"] = json!(self.attempts);
        out
    }
}

struct Entry {
    id: u64,
    persona: String,
    signal: AbortSignal,
    /// False for what a finished turn left running (fact extraction).
    turn: bool,
}

#[derive(Default)]
struct Entries {
    closed: bool,
    next: u64,
    list: Vec<Entry>,
}

/// The work [`Engine::close`] and [`Engine::delete_persona`] cancel.
#[derive(Default)]
pub(super) struct Active {
    entries: Mutex<Entries>,
    ended: Condvar,
}

/// One entry of [`Active`]; dropping it says the work has ended.
pub(super) struct Running {
    active: Arc<Active>,
    id: u64,
}

impl Drop for Running {
    fn drop(&mut self) {
        lock(&self.active.entries).list.retain(|e| e.id != self.id);
        self.active.ended.notify_all();
    }
}

impl Active {
    pub(super) fn closed(&self) -> bool {
        lock(&self.entries).closed
    }

    /// No turn starts from here on. `false` when it was closed already.
    pub(super) fn close(&self) -> bool {
        !std::mem::replace(&mut lock(&self.entries).closed, true)
    }

    /// Cancel the matching work and wait until it has unwound.
    fn stop(&self, matches: impl Fn(&Entry) -> bool, wait_for: impl Fn(&Entry) -> bool) {
        let mut entries = lock(&self.entries);
        for entry in entries.list.iter().filter(|e| matches(e)) {
            entry.signal.abort();
        }
        while entries.list.iter().any(&wait_for) {
            entries = self
                .ended
                .wait(entries)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    #[cfg(test)]
    pub(super) fn count(&self, persona: &str) -> usize {
        let entries = lock(&self.entries);
        entries.list.iter().filter(|e| e.persona == persona).count()
    }

    /// Cancel everything and wait for the turns, not for what they left behind.
    pub(super) fn stop_all(&self) {
        self.stop(|_| true, |e| e.turn);
    }

    /// Cancel and await everything `persona` still runs.
    pub(super) fn stop_persona(&self, persona: &str) {
        self.stop(|e| e.persona == persona, |e| e.persona == persona);
    }
}

impl Engine {
    /// Register work before it touches the disk, so a close or a delete that
    /// starts now either waits for it or refuses it.
    pub(super) fn begin(&self, persona: &str, signal: &AbortSignal, turn: bool) -> Result<Running> {
        let mut entries = lock(&self.active.entries);
        if entries.closed {
            return Err(super::closed());
        }
        if lock(&self.deleting).contains(persona) {
            return Err(EngineError::new(
                EngineErrorCode::PersonaNotFound,
                format!("persona '{persona}' is being deleted"),
            ));
        }
        entries.next += 1;
        let id = entries.next;
        entries.list.push(Entry {
            id,
            persona: persona.to_owned(),
            signal: signal.clone(),
            turn,
        });
        Ok(Running {
            active: self.active.clone(),
            id,
        })
    }
}

impl Persona<'_> {
    /// `turn(options)`: run one turn, handing each event to `on_event` as it
    /// happens. `signal` is `TurnStream.cancel()`: abort it from any thread.
    ///
    /// Every failure is also the last event, except a crash of the turn itself.
    /// `on_event` runs on this thread: it must not close the engine or delete
    /// this persona, both of which wait for the turn.
    pub fn turn(
        &self,
        options: &TurnOptions,
        signal: &AbortSignal,
        on_event: &dyn Fn(EngineEvent),
    ) -> Result<TurnResult> {
        let refused = |e: EngineError| {
            on_event(EngineEvent::Error {
                code: e.code,
                message: e.message.clone(),
            });
            e
        };
        let _running = self
            .engine
            .begin(&self.name, signal, true)
            .map_err(refused)?;
        let entered = Cell::new(false);
        let result = self.run(|| {
            entered.set(true);
            let (config, harnesses) = self.runtime().map_err(refused)?;
            let toolless = self.check_chain(options, &harnesses).map_err(refused)?;
            self.run_chain(options, signal, on_event, config, harnesses, toolless)
        });
        // The engine closed after `begin` let this turn in.
        result.map_err(|e| if entered.get() { e } else { refused(e) })
    }

    /// Config and harness chain.
    pub(super) fn runtime(&self) -> Result<(Config, Vec<Arc<dyn Harness>>)> {
        let not_configured =
            |e: EngineError| EngineError::new(EngineErrorCode::NotConfigured, e.message);
        let (config, _) = self.home().map_err(|e| match e.code {
            EngineErrorCode::Internal => not_configured(e),
            _ => e,
        })?;
        #[cfg(test)]
        if let Some(harnesses) = lock(&self.engine.harnesses).clone() {
            return Ok((config, harnesses));
        }
        let path = std::env::var("PATH").unwrap_or_default();
        let resolved = resolve_harness_bins_for_config(&config, &path);
        if let Some(message) = missing_warning(&resolved.missing) {
            let _ = LogWriter.write_all(message.as_bytes());
        }
        let config = resolved.config;
        let harnesses = build_harness_chain(&config, &mut LogWriter, Some(&self.name));
        if harnesses.is_empty() {
            return Err(not_configured(invalid(format!(
                "persona '{}' has no usable harness; call configure({{ brain }})",
                self.name
            ))));
        }
        Ok((config, harnesses))
    }

    /// The harnesses that can truly run without tools. A tool-less turn runs on
    /// those only, and so does the threat screen of any turn: it is handed the
    /// untrusted text itself, so on a read-only harness an injection would steer
    /// a shell that can read the vault. Refused here, before anything runs,
    /// also with a decision-model judge: the harness is what that falls back on.
    fn check_chain(
        &self,
        options: &TurnOptions,
        harnesses: &[Arc<dyn Harness>],
    ) -> Result<Vec<Arc<dyn Harness>>> {
        let (read_only, toolless): (Vec<_>, Vec<_>) = harnesses
            .iter()
            .cloned()
            .partition(|h| READ_ONLY_TOOLLESS.contains(&h.id()));
        let skipped: Vec<&str> = read_only.iter().map(|h| h.id()).collect();
        let ids = skipped.join(", ");
        let tools_off = options.tools.clone().unwrap_or_default() == Tools::None;
        if tools_off && !skipped.is_empty() {
            log::warn(
                "engine: harness skipped for a tool-less turn (read-only is not tool-less)",
                &[("persona", json!(self.name)), ("skipped", json!(skipped))],
            );
        }
        if !toolless.is_empty() || (options.principal && !tools_off) {
            return Ok(toolless);
        }
        let message = if tools_off {
            format!(
                "tools: \"none\" needs a harness that can run without tools (native, pi-host or \
                 claude); '{ids}' only reaches read-only. Add one to the chain, or pass tools: \
                 \"full\" for input you trust."
            )
        } else {
            format!(
                "untrusted input needs a harness the threat screen can run tool-less (native, \
                 pi-host or claude); '{ids}' only reaches read-only. Add one to the chain."
            )
        };
        Err(EngineError::new(EngineErrorCode::NotConfigured, message))
    }

    fn run_chain(
        &self,
        options: &TurnOptions,
        signal: &AbortSignal,
        on_event: &dyn Fn(EngineEvent),
        config: Config,
        chain: Vec<Arc<dyn Harness>>,
        toolless: Vec<Arc<dyn Harness>>,
    ) -> Result<TurnResult> {
        let conversation = options.conversation_key();
        let agent_dir = config.personas_dir.join(&self.name);
        let working_dir = options.working_dir.as_ref().unwrap_or(&agent_dir);
        let history = options.history.unwrap_or(options.conversation.is_some());
        let tools = options.tools.clone().unwrap_or_default();
        let harnesses = match tools {
            Tools::None => &toolless,
            _ => &chain,
        };
        // The connection stays on this thread.
        #[allow(clippy::arc_with_non_send_sync)]
        let memory = Arc::new(store::open(&config.memory_db_path).map_err(|e| {
            let message = e.to_string();
            on_event(EngineEvent::Error {
                code: EngineErrorCode::NotConfigured,
                message: message.clone(),
            });
            EngineError::new(EngineErrorCode::NotConfigured, message)
        })?);
        let hooks = history
            .then(|| build_turn_hooks(&config, &self.name, &conversation, &agent_dir, &memory));
        let mut turn = TurnInput::new(
            &self.name,
            &conversation,
            &options.message,
            &agent_dir,
            working_dir,
            harnesses,
            memory.as_ref(),
            config.harness_idle_timeout_ms,
        );
        turn.journal = Some(memory.as_ref());
        turn.drawers = Some(memory.as_ref());
        turn.hard_timeout_ms = Some(config.harness_hard_timeout_ms);
        turn.soft_timeout_ms = config.harness_soft_timeout_ms;
        turn.nudge_cap = config.harness_nudge_cap;
        turn.tool_timeout_ms = config.harness_tool_timeout_ms;
        turn.thinking_timeout_ms = config.harness_thinking_timeout_ms;
        let prompt_cache = config.prompt_cache_or_default();
        turn.prompt_cache = prompt_cache.enabled.then_some(prompt_cache);
        turn.no_history = !history;
        turn.system_prompt_suffix = options.instructions.clone();
        turn.mcp_none = tools == Tools::None;
        turn.tools_mode = match tools {
            Tools::None => Some(ToolsMode::None),
            Tools::Full => None,
            Tools::Allow(names) => Some(ToolsMode::Allow(names)),
        };
        turn.trusted = options.principal;
        turn.origin = Some(TurnOrigin::Channel);
        turn.reply_audience = if options.principal {
            ReplyAudience::Private
        } else {
            ReplyAudience::Shared
        };
        if let Some(hooks) = &hooks {
            apply_turn_hooks(&mut turn, hooks);
        }
        turn.session_host = Some(Arc::new(PersonaHost::new(&agent_dir)));
        turn.signal = Some(signal.clone());

        let held = Cell::new(false);
        let screener = (!options.principal)
            .then(|| self.screener(&config, &conversation, toolless.clone(), memory.clone()));
        let screen = |content: &str, signal: Option<&AbortSignal>| -> Option<ScreenVerdict> {
            let verdict = screener.as_ref()?(content, signal);
            let hold = |v: &ScreenVerdict| v.action == ScreenAction::Hold;
            held.set(verdict.as_ref().is_some_and(hold));
            verdict
        };
        if !options.principal {
            turn.screen = Some(&screen);
        }

        let terminal = |chunk: &HarnessChunk| {
            matches!(chunk, HarnessChunk::Done { .. } | HarnessChunk::Error(_))
        };
        // Set by the first event that ends the turn.
        let outcome: Cell<Option<Result<TurnResult>>> = Cell::new(None);
        let deliver = |chunk: &HarnessChunk| {
            // The `held` event carries a hold's notice; it is not a reply.
            if held.get() && matches!(chunk, HarnessChunk::Text(_)) {
                return;
            }
            let Some(event) = EngineEvent::of(chunk, signal.is_aborted()) else {
                return;
            };
            let result = |text: &str, held| TurnResult {
                text: text.to_owned(),
                held,
                conversation: conversation.clone(),
            };
            let ended = match &event {
                EngineEvent::Done(text) => Some(Ok(result(text, false))),
                EngineEvent::Held(text) => Some(Ok(result(text, true))),
                EngineEvent::Error { code, message } => {
                    Some(Err(EngineError::new(*code, message.clone())))
                }
                _ => None,
            };
            outcome.set(outcome.take().or(ended));
            on_event(event);
        };
        let live = |chunk: &HarnessChunk| {
            if !terminal(chunk) {
                deliver(chunk);
            }
        };
        let chunks = run_turn_streaming(&turn, Some(&live)).map_err(|e| {
            EngineError::new(EngineErrorCode::HarnessFailed, turn_error_message(&e))
        })?;
        chunks.iter().filter(|c| terminal(c)).for_each(deliver);
        let result = outcome.into_inner().unwrap_or_else(|| {
            Err(if signal.is_aborted() {
                EngineError::new(EngineErrorCode::Cancelled, "turn cancelled")
            } else {
                let message = "the harness chain produced no reply";
                EngineError::new(EngineErrorCode::HarnessFailed, message)
            })
        })?;
        if history && !result.held && config.durable_facts.is_some_and(|facts| facts.enabled) {
            let harnesses = harnesses.clone();
            self.extract_facts(&config, &conversation, harnesses);
        }
        Ok(result)
    }

    /// Learn durable facts from the conversation on a thread of its own: it is a
    /// model call, and the reply does not wait for it.
    fn extract_facts(&self, config: &Config, conversation: &str, harnesses: Vec<Arc<dyn Harness>>) {
        let signal = AbortSignal::new();
        // Closing or being deleted: there is nothing left to learn for.
        let Ok(running) = self.engine.begin(&self.name, &signal, false) else {
            return;
        };
        let (config, conversation) = (config.clone(), conversation.to_owned());
        let name = self.name.clone();
        std::thread::spawn(inherit_scope(move || {
            let _running = running;
            let dir = config.personas_dir.join(&name);
            extract_durable_facts(&config, &name, &conversation, &dir, &harnesses, &signal);
        }));
    }

    /// The daemon's threat screen. A hold still reaches the owner on any channel
    /// this persona has, but its diagnostics go to the engine's log.
    fn screener<'c>(
        &self,
        config: &'c Config,
        conversation: &str,
        harnesses: Vec<Arc<dyn Harness>>,
        memory: Arc<store::SqliteMemoryStore>,
    ) -> ScreenFnBox<'c> {
        let (own, persona) = (config.clone(), self.name.clone());
        let notify = move |message: &str| {
            let input = RunNotifyInput {
                config: Some(&own),
                message: Some(message.to_owned()),
                persona: Some(persona.clone()),
                ..Default::default()
            };
            match run_notify(input, &mut LogWriter, &mut LogWriter) {
                // No owner channel: the normal shape of an app's persona, whose
                // app learns of the hold from the `held` event.
                2 => 0,
                code => code,
            }
        };
        let deps = ScreenerDeps {
            notify: Some(Box::new(notify)),
            ..Default::default()
        };
        let memory = Some(memory as Arc<dyn TurnStore>);
        make_screener(config, &self.name, conversation, harnesses, memory, deps)
    }

    /// `askJson(options)`: a turn whose answer must be JSON. An unusable answer
    /// is retried with the problem shown to the model: once by default, never by
    /// default with tools, which may have had side effects. The app checks the
    /// shape it asked for in `options.jsonSchema` itself.
    pub fn ask_json(
        &self,
        raw: &Map<String, Value>,
        signal: &AbortSignal,
    ) -> Result<StructuredResult> {
        let mut options = TurnOptions::parse(raw)?;
        let retries = match raw.get("retries") {
            None if options.tools.clone().unwrap_or_default() == Tools::None => 1,
            None => 0,
            Some(n) => {
                js_uint(n).ok_or_else(|| invalid("retries must be a non-negative integer"))?
            }
        };
        let schema = match raw.get("jsonSchema") {
            None => None,
            Some(schema @ Value::Object(_)) => Some(schema),
            Some(_) => return Err(invalid("jsonSchema must be an object")),
        };
        let format = structured_output_instruction(schema);
        options.instructions = Some(match options.instructions.filter(|i| !i.is_empty()) {
            Some(own) => format!("{own}\n\n{format}"),
            None => format,
        });
        let message = options.message.clone();
        let mut attempts = 1;
        loop {
            let turn = self.turn(&options, signal, &|_| {})?;
            if turn.held {
                return Err(about(
                    EngineErrorCode::Held,
                    "the threat screen held this message",
                    json!({"conversation": turn.conversation}),
                ));
            }
            let problem = match parse_json_reply(&turn.text) {
                ParseOutcome::Ok { value } => {
                    return Ok(StructuredResult {
                        turn,
                        value,
                        attempts,
                    })
                }
                ParseOutcome::Invalid { problem } => problem,
            };
            if attempts > retries {
                return Err(about(
                    EngineErrorCode::SchemaInvalid,
                    format!("no valid answer after {attempts} attempt(s)"),
                    json!({"problem": problem}),
                ));
            }
            options.message = structured_retry_message(&message, &turn.text, &problem);
            attempts += 1;
        }
    }

    /// `decide(options)`: put typed questions to the persona's decision model.
    /// No harness and no tools; it never guesses an answer.
    pub fn decide(&self, raw: &Map<String, Value>) -> Result<Value> {
        let text = |key: &str| raw.get(key).and_then(Value::as_str);
        let (Some(instructions), Some(state)) = (text("instructions"), text("state")) else {
            return Err(invalid("decide needs instructions and state strings"));
        };
        let questions = raw.get("questions").and_then(Value::as_object);
        let questions = questions
            .filter(|questions| !questions.is_empty())
            .ok_or_else(|| invalid("decide needs at least one question"))?;
        let questions = questions.iter().map(|(id, q)| match question(q) {
            Some(question) => Ok((id.clone(), question)),
            None => Err(invalid(format!(
                "question '{id}' needs type 'choice' or 'score', instructions and criteria"
            ))),
        });
        let questions = questions.collect::<Result<Vec<_>>>()?;
        let timeout_ms = match raw.get("timeoutMs") {
            None => DEFAULT_DECIDE_TIMEOUT_MS,
            Some(n) => js_uint(n).ok_or_else(|| invalid("timeoutMs must be a whole number"))?,
        };
        self.run(|| {
            let (config, _) = self.home()?;
            let missing = |why| EngineError::new(EngineErrorCode::NotConfigured, why);
            let model = config
                .jev
                .ok_or_else(|| missing("decision model is not configured for this persona"))?;
            let set = |value: &Option<String>| value.clone().filter(|v| !v.is_empty());
            let (Some(base_url), Some(api_key)) = (set(&model.base_url), set(&model.api_key))
            else {
                return Err(missing("decision model has no endpoint or no API key"));
            };
            let decision = decision_model_decide(&DecisionRequest {
                base_url: &base_url,
                api_key: &api_key,
                model: &model.model,
                instructions,
                state,
                questions,
                timeout_ms,
                signal: None,
                retry_network_error_once: false,
                fetch: None,
            });
            match decision {
                DecisionModelDecision::Ok {
                    answers,
                    latency_ms,
                } => {
                    let answers: Map<_, _> = answers
                        .iter()
                        .map(|(id, a)| (id.clone(), answer(a)))
                        .collect();
                    Ok(json!({"answers": answers, "latencyMs": latency_ms}))
                }
                DecisionModelDecision::Err { error, latency_ms } => Err(about(
                    EngineErrorCode::DecisionUnavailable,
                    error,
                    json!({"latencyMs": latency_ms}),
                )),
            }
        })
    }
}

/// A non-negative whole number, however JSON wrote it (`2` or `2.0`).
fn js_uint(value: &Value) -> Option<u64> {
    let n = value.as_f64()?;
    (n >= 0.0 && n.fract() == 0.0 && n <= u32::MAX.into()).then_some(n as u64)
}

fn question(raw: &Value) -> Option<DecisionModelQuestion> {
    let instructions = raw.get("instructions")?.as_str()?.to_owned();
    let criteria = raw.get("criteria")?;
    match raw.get("type")?.as_str()? {
        "choice" => {
            let entries = criteria.as_object()?.iter();
            let criteria = entries.map(|(id, when)| Some((id.clone(), when.as_str()?.to_owned())));
            Some(DecisionModelQuestion::Choice {
                instructions,
                criteria: criteria.collect::<Option<_>>()?,
            })
        }
        "score" => Some(DecisionModelQuestion::Score {
            instructions,
            criteria: serde_json::from_value(criteria.clone()).ok()?,
        }),
        _ => None,
    }
}

fn answer(answer: &DecisionModelAnswer) -> Value {
    let odds = |list: &[(String, f64)]| -> Value {
        list.iter().map(|(id, p)| (id.clone(), json!(p))).collect()
    };
    match answer {
        DecisionModelAnswer::Choice {
            choice,
            probabilities,
            confidence,
        } => json!({
            "type": "choice",
            "choice": choice,
            "probabilities": odds(probabilities),
            "confidence": confidence,
        }),
        DecisionModelAnswer::Score {
            score,
            probabilities,
            confidence,
            ..
        } => json!({
            "type": "score",
            "score": score,
            "probabilities": odds(probabilities),
            "confidence": confidence,
        }),
    }
}

/// What the internals print for a person goes to the engine's log, never to the
/// application's own output.
struct LogWriter;

impl Write for LogWriter {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(chunk);
        let text = js::trim(&text);
        if !text.is_empty() {
            log::info("engine: diagnostic", &[("text", json!(text))]);
        }
        Ok(chunk.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
