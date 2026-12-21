//! `src/orchestrator/promptCache.ts`: bounded append-only prompt-cache epochs.
//!
//! In-process disposable state only. Canonical history stays in the memory
//! store and is re-read every turn, so a restart, edit, reset or process race
//! can only cause a benign rebase.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::PromptCacheSettings;
use crate::log;
use crate::memory::store::random_uuid;
use crate::turn::harness::{EpochTurn, HistoryRole, HistoryTurn};
use crate::turn::payload::render_conversation_payload;

const DEFAULT_HISTORY_LIMIT: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptCacheEpochEvent {
    New,
    Append,
    Rebase,
    Bypass,
    Invalidate,
}

impl PromptCacheEpochEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            PromptCacheEpochEvent::New => "new",
            PromptCacheEpochEvent::Append => "append",
            PromptCacheEpochEvent::Rebase => "rebase",
            PromptCacheEpochEvent::Bypass => "bypass",
            PromptCacheEpochEvent::Invalidate => "invalidate",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptCacheReason {
    NoState,
    Budget,
    SystemChanged,
    HistoryChanged,
    ConcurrentTurn,
    OversizedBase,
    NoHistory,
    CacheError,
    TrustChanged,
    PersonaChanged,
    ThreatHold,
    SecurityChanged,
}

impl PromptCacheReason {
    pub fn as_str(self) -> &'static str {
        match self {
            PromptCacheReason::NoState => "no_state",
            PromptCacheReason::Budget => "budget",
            PromptCacheReason::SystemChanged => "system_changed",
            PromptCacheReason::HistoryChanged => "history_changed",
            PromptCacheReason::ConcurrentTurn => "concurrent_turn",
            PromptCacheReason::OversizedBase => "oversized_base",
            PromptCacheReason::NoHistory => "no_history",
            PromptCacheReason::CacheError => "cache_error",
            PromptCacheReason::TrustChanged => "trust_changed",
            PromptCacheReason::PersonaChanged => "persona_changed",
            PromptCacheReason::ThreatHold => "threat_hold",
            PromptCacheReason::SecurityChanged => "security_changed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptCacheErrorPhase {
    Prepare,
    Complete,
    Fail,
    Discard,
}

impl PromptCacheErrorPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            PromptCacheErrorPhase::Prepare => "prepare",
            PromptCacheErrorPhase::Complete => "complete",
            PromptCacheErrorPhase::Fail => "fail",
            PromptCacheErrorPhase::Discard => "discard",
        }
    }
}

#[derive(Debug, Clone)]
struct EpochState {
    key: String,
    /// Opaque identity of THIS epoch. Regenerated whenever an epoch is started
    /// or rebased and stable for every append within one epoch, so it — and
    /// nothing else — is the correct basis for a hosted-provider prompt cache
    /// key. See [`hosted_prompt_cache_key`].
    epoch_id: String,
    persona: String,
    conversation: String,
    system_fingerprint: String,
    trusted: bool,
    security_fingerprint: String,
    base_history: Vec<HistoryTurn>,
    canonical_history: Vec<HistoryTurn>,
    epoch_turns: Vec<EpochTurn>,
    active: bool,
}

/// The plan handed to the caller for one request. `key` + `epoch_id` identify
/// the manager state the plan belongs to.
#[derive(Debug, Clone)]
pub struct PromptCacheEpochPlan {
    key: String,
    pub epoch_id: String,
    pub base_history: Vec<HistoryTurn>,
    pub epoch_turns: Vec<EpochTurn>,
    pub turn_context: Option<String>,
    pub user_message: String,
    pub rebased: bool,
    pub retain_epoch: bool,
    pub event: PromptCacheEpochEvent,
    pub reason: Option<PromptCacheReason>,
    /// Rendered UTF-8 bytes sent for this request, using the epoch estimator.
    pub prompt_bytes: usize,
    /// Initial projected bytes when a budget rebase was required.
    pub projected_epoch_bytes: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct PreparePromptCacheInput<'a> {
    pub settings: PromptCacheSettings,
    pub persona: &'a str,
    pub conversation: &'a str,
    pub system_prompt: &'a str,
    pub history: &'a [HistoryTurn],
    /// Explicit security provenance; never infer this from prompt text.
    pub trusted: bool,
    /// Effective security/tool-surface identity for this turn.
    pub security_fingerprint: Option<&'a str>,
    pub history_limit: Option<usize>,
    pub turn_context: Option<&'a str>,
    pub user_message: &'a str,
}

struct PromptCacheTelemetry {
    event: PromptCacheEpochEvent,
    epoch_id: Option<String>,
    reason: Option<PromptCacheReason>,
    base_history_turn_count: usize,
    epoch_turn_count: usize,
    prompt_bytes: usize,
    retain_epoch: bool,
    projected_epoch_bytes: Option<usize>,
}

/// In-process prompt-cache state. It contains only disposable serialization
/// artifacts.
#[derive(Debug, Default)]
pub struct PromptCacheEpochManager {
    states: HashMap<String, EpochState>,
    /// The current persona for each conversation served by this process.
    active_personas: HashMap<String, String>,
}

impl PromptCacheEpochManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe persona lifecycle independently of cache eligibility. A persona
    /// with caching disabled, or a no-history turn, must still close the prior
    /// persona's disposable epoch before that persona can return.
    pub fn observe_persona(&mut self, persona: &str, conversation: &str) -> bool {
        let previous = self.active_personas.get(conversation).cloned();
        let persona_changed = previous.is_some_and(|p| p != persona);
        if persona_changed {
            self.delete_conversation_states(conversation);
        }
        self.active_personas
            .insert(conversation.to_string(), persona.to_string());
        persona_changed
    }

    pub fn prepare(
        &mut self,
        input: &PreparePromptCacheInput<'_>,
        observed_persona_changed: Option<bool>,
    ) -> Result<Option<PromptCacheEpochPlan>, &'static str> {
        let persona_changed = match observed_persona_changed {
            Some(v) => v,
            None => self.observe_persona(input.persona, input.conversation),
        };
        if !input.settings.enabled {
            return Ok(None);
        }

        let key = cache_key(input.persona, input.conversation);
        let history_limit = input.history_limit.unwrap_or(DEFAULT_HISTORY_LIMIT);
        let fingerprint = system_fingerprint(input.system_prompt);
        let trusted = input.trusted;
        let security_fingerprint = input
            .security_fingerprint
            .map(str::to_string)
            .unwrap_or_else(|| {
                if trusted {
                    "trusted".to_string()
                } else {
                    "untrusted".to_string()
                }
            });
        let mut rebased = false;
        let mut reason: Option<PromptCacheReason> = None;

        // Epoch state is disposable optimization data. Never trust malformed
        // or inconsistent state when it is found: discard it and let the
        // caller degrade this request to the feature-off prompt path.
        if let Some(state) = self.states.get(&key) {
            if !is_valid_epoch_state(state, &key, input.persona, input.conversation) {
                self.states.remove(&key);
                return Err("prompt-cache state is invalid");
            }
        }

        if persona_changed {
            reason = Some(PromptCacheReason::PersonaChanged);
        } else if let Some(state) = self.states.get(&key) {
            if state.active {
                reason = Some(PromptCacheReason::ConcurrentTurn);
            } else if state.trusted != trusted {
                reason = Some(PromptCacheReason::TrustChanged);
            } else if state.security_fingerprint != security_fingerprint {
                reason = Some(PromptCacheReason::SecurityChanged);
            } else if state.system_fingerprint != fingerprint {
                reason = Some(PromptCacheReason::SystemChanged);
            } else if !same_history(
                input.history,
                &history_tail(&state.canonical_history, history_limit),
            ) {
                reason = Some(PromptCacheReason::HistoryChanged);
            }
        } else {
            reason = Some(PromptCacheReason::NoState);
        }

        if reason.is_some() {
            let state = self.new_state(NewStateInput {
                key: key.clone(),
                persona: input.persona,
                conversation: input.conversation,
                system_fingerprint: &fingerprint,
                trusted,
                security_fingerprint: &security_fingerprint,
                history: input.history,
            });
            self.states.insert(key.clone(), state);
            rebased = reason != Some(PromptCacheReason::NoState);
        }

        let mut prompt_bytes = estimate_prompt_bytes(
            input.system_prompt,
            &self.states[&key].base_history,
            &self.states[&key].epoch_turns,
            input.turn_context,
            input.user_message,
        );
        let projected_epoch_bytes = if prompt_bytes > input.settings.max_epoch_bytes
            && !self.states[&key].epoch_turns.is_empty()
            && reason.is_none()
        {
            Some(prompt_bytes)
        } else {
            None
        };

        // A full canonical prompt can itself be larger than the configured
        // optimization budget. Preserve normal chat correctness in that case:
        // send this turn from canonical history and do not retain an oversized
        // epoch.
        let mut retain_epoch = true;
        if prompt_bytes > input.settings.max_epoch_bytes {
            if !self.states[&key].epoch_turns.is_empty() {
                let state = self.new_state(NewStateInput {
                    key: key.clone(),
                    persona: input.persona,
                    conversation: input.conversation,
                    system_fingerprint: &fingerprint,
                    trusted,
                    security_fingerprint: &security_fingerprint,
                    history: input.history,
                });
                self.states.insert(key.clone(), state);
                rebased = true;
                reason = Some(PromptCacheReason::Budget);
            }
            let state = &self.states[&key];
            prompt_bytes = estimate_prompt_bytes(
                input.system_prompt,
                &state.base_history,
                &[],
                input.turn_context,
                input.user_message,
            );
            if prompt_bytes > input.settings.max_epoch_bytes {
                let state = self.states.get_mut(&key).expect("state initialized");
                state.active = true;
                retain_epoch = false;
                let plan = PromptCacheEpochPlan {
                    key,
                    epoch_id: state.epoch_id.clone(),
                    base_history: state.base_history.clone(),
                    epoch_turns: Vec::new(),
                    turn_context: input.turn_context.map(str::to_string),
                    user_message: input.user_message.to_string(),
                    rebased,
                    retain_epoch,
                    event: PromptCacheEpochEvent::Bypass,
                    reason: Some(PromptCacheReason::OversizedBase),
                    prompt_bytes,
                    projected_epoch_bytes,
                };
                self.log_telemetry(
                    input,
                    &PromptCacheTelemetry {
                        event: plan.event,
                        epoch_id: Some(plan.epoch_id.clone()),
                        reason: plan.reason,
                        base_history_turn_count: plan.base_history.len(),
                        epoch_turn_count: plan.epoch_turns.len(),
                        prompt_bytes: plan.prompt_bytes,
                        retain_epoch: plan.retain_epoch,
                        projected_epoch_bytes: plan.projected_epoch_bytes,
                    },
                );
                return Ok(Some(plan));
            }
        }

        let state = self.states.get_mut(&key).expect("state initialized");
        state.active = true;
        let event = if rebased {
            PromptCacheEpochEvent::Rebase
        } else if !state.epoch_turns.is_empty() {
            PromptCacheEpochEvent::Append
        } else {
            PromptCacheEpochEvent::New
        };
        let plan = PromptCacheEpochPlan {
            key,
            epoch_id: state.epoch_id.clone(),
            base_history: state.base_history.clone(),
            epoch_turns: state.epoch_turns.clone(),
            turn_context: input.turn_context.map(str::to_string),
            user_message: input.user_message.to_string(),
            rebased,
            retain_epoch,
            event,
            reason: if event == PromptCacheEpochEvent::Append {
                None
            } else {
                reason
            },
            prompt_bytes,
            projected_epoch_bytes,
        };
        self.log_telemetry(
            input,
            &PromptCacheTelemetry {
                event: plan.event,
                epoch_id: Some(plan.epoch_id.clone()),
                reason: plan.reason,
                base_history_turn_count: plan.base_history.len(),
                epoch_turn_count: plan.epoch_turns.len(),
                prompt_bytes: plan.prompt_bytes,
                retain_epoch: plan.retain_epoch,
                projected_epoch_bytes: plan.projected_epoch_bytes,
            },
        );
        Ok(Some(plan))
    }

    /// Record a feature-enabled request that explicitly cannot use history.
    pub fn bypass(&self, input: &PreparePromptCacheInput<'_>, reason: PromptCacheReason) {
        if !input.settings.enabled {
            return;
        }
        let prompt_bytes = estimate_prompt_bytes(
            input.system_prompt,
            &[],
            &[],
            input.turn_context,
            input.user_message,
        );
        self.log_telemetry(
            input,
            &PromptCacheTelemetry {
                event: PromptCacheEpochEvent::Bypass,
                epoch_id: None,
                reason: Some(reason),
                base_history_turn_count: 0,
                epoch_turn_count: 0,
                prompt_bytes,
                retain_epoch: false,
                projected_epoch_bytes: None,
            },
        );
    }

    pub fn complete(&mut self, plan: &PromptCacheEpochPlan, assistant_message: &str) {
        let Some(state) = self.states.get_mut(&plan.key) else {
            return;
        };
        if state.epoch_id != plan.epoch_id {
            return;
        }
        state.active = false;
        if !is_valid_epoch_state(state, &plan.key, &state.persona, &state.conversation) {
            self.states.remove(&plan.key);
            return;
        }
        if !plan.retain_epoch {
            self.states.remove(&plan.key);
            return;
        }
        state.epoch_turns.push(EpochTurn {
            turn_context: plan.turn_context.clone().unwrap_or_default(),
            user_message: plan.user_message.clone(),
            assistant_message: assistant_message.to_string(),
        });
        state.canonical_history.push(HistoryTurn {
            role: HistoryRole::User,
            text: plan.user_message.clone(),
        });
        state.canonical_history.push(HistoryTurn {
            role: HistoryRole::Assistant,
            text: assistant_message.to_string(),
        });
    }

    pub fn fail(&mut self, plan: &PromptCacheEpochPlan) {
        let Some(state) = self.states.get_mut(&plan.key) else {
            return;
        };
        if state.epoch_id != plan.epoch_id {
            return;
        }
        state.active = false;
        if !is_valid_epoch_state(state, &plan.key, &state.persona, &state.conversation) {
            self.states.remove(&plan.key);
        }
        // A failed request has no durable turn to append. Retain the prior
        // epoch so an ordinary retry can reuse the same safe prefix.
    }

    /// Discard disposable state after any cache bookkeeping failure.
    pub fn discard(&mut self, persona: &str, conversation: &str) {
        self.states.remove(&cache_key(persona, conversation));
    }

    /// Invalidate a security boundary without touching canonical memory.
    ///
    /// Best-effort bookkeeping: a hold, trust transition, or effective
    /// security-surface change must never turn into a failed turn because
    /// disposable cache state could not be removed.
    pub fn invalidate(
        &mut self,
        settings: PromptCacheSettings,
        persona: &str,
        conversation: &str,
        reason: PromptCacheReason,
    ) {
        if !settings.enabled {
            return;
        }
        self.states.remove(&cache_key(persona, conversation));
        log::info(
            "prompt_cache.epoch",
            &[
                ("event", Value::String("invalidate".into())),
                ("persona", Value::String(persona.into())),
                ("conversation", Value::String(conversation.into())),
                ("retain_epoch", Value::Bool(false)),
                ("invalidation_reason", Value::String(reason.as_str().into())),
            ],
        );
    }

    pub fn clear(&mut self) {
        self.states.clear();
        self.active_personas.clear();
    }

    fn log_telemetry(&self, input: &PreparePromptCacheInput<'_>, telemetry: &PromptCacheTelemetry) {
        let mut fields: Vec<(&str, Value)> = Vec::new();
        fields.push(("event", Value::String(telemetry.event.as_str().into())));
        if let Some(epoch_id) = &telemetry.epoch_id {
            fields.push(("epoch_id", Value::String(epoch_id.clone())));
        }
        fields.push(("persona", Value::String(input.persona.into())));
        fields.push(("conversation", Value::String(input.conversation.into())));
        fields.push((
            "base_history_turns",
            Value::from(telemetry.base_history_turn_count as u64),
        ));
        fields.push((
            "epoch_turns",
            Value::from(telemetry.epoch_turn_count as u64),
        ));
        fields.push(("prompt_bytes", Value::from(telemetry.prompt_bytes as u64)));
        fields.push((
            "max_epoch_bytes",
            Value::from(input.settings.max_epoch_bytes as u64),
        ));
        fields.push(("retain_epoch", Value::Bool(telemetry.retain_epoch)));
        if let Some(reason) = telemetry.reason {
            let key = match telemetry.event {
                PromptCacheEpochEvent::Rebase => "rebase_reason",
                PromptCacheEpochEvent::Bypass => "bypass_reason",
                _ => "reason",
            };
            fields.push((key, Value::String(reason.as_str().into())));
        }
        if let Some(projected) = telemetry.projected_epoch_bytes {
            fields.push(("projected_epoch_bytes", Value::from(projected as u64)));
        }
        log::info("prompt_cache.epoch", &fields);
    }

    fn new_state(&self, input: NewStateInput<'_>) -> EpochState {
        let history = clone_history(input.history);
        EpochState {
            key: input.key,
            epoch_id: new_epoch_id(),
            persona: input.persona.to_string(),
            conversation: input.conversation.to_string(),
            system_fingerprint: input.system_fingerprint.to_string(),
            trusted: input.trusted,
            security_fingerprint: input.security_fingerprint.to_string(),
            base_history: history.clone(),
            canonical_history: history,
            epoch_turns: Vec::new(),
            active: false,
        }
    }

    fn delete_conversation_states(&mut self, conversation: &str) {
        self.states
            .retain(|_, state| state.conversation != conversation);
    }
}

struct NewStateInput<'a> {
    key: String,
    persona: &'a str,
    conversation: &'a str,
    system_fingerprint: &'a str,
    trusted: bool,
    security_fingerprint: &'a str,
    history: &'a [HistoryTurn],
}

/// The process-wide epoch manager (`promptCacheEpochs`).
pub fn epochs() -> &'static Mutex<PromptCacheEpochManager> {
    static EPOCHS: OnceLock<Mutex<PromptCacheEpochManager>> = OnceLock::new();
    EPOCHS.get_or_init(|| Mutex::new(PromptCacheEpochManager::new()))
}

/// Emit only safe metadata for a cache failure. Prompt content and raw error
/// messages are deliberately excluded.
pub fn report_prompt_cache_error(persona: &str, conversation: &str, phase: PromptCacheErrorPhase) {
    log::warn(
        "prompt_cache.epoch",
        &[
            ("event", Value::String("bypass".into())),
            ("persona", Value::String(persona.into())),
            ("conversation", Value::String(conversation.into())),
            ("retain_epoch", Value::Bool(false)),
            ("bypass_reason", Value::String("cache_error".into())),
            ("phase", Value::String(phase.as_str().into())),
        ],
    );
}

/// Rendered UTF-8 byte count used only for the backend-neutral epoch bound.
pub fn estimate_prompt_bytes(
    system_prompt: &str,
    history: &[HistoryTurn],
    epoch_turns: &[EpochTurn],
    turn_context: Option<&str>,
    user_message: &str,
) -> usize {
    let payload = render_conversation_payload(history, epoch_turns, turn_context, user_message);
    // This measures only PhantomBot's rendered system/payload bytes. It is not
    // an exact model-token count: harness/chat-template/tool tokens may exist
    // outside this measurement.
    system_prompt.len()
        + payload.len()
        + if !system_prompt.is_empty() && !payload.is_empty() {
            2
        } else {
            0
        }
}

/// Stable identity for the effective security surface of a cached turn.
pub fn prompt_cache_security_fingerprint(
    trusted: bool,
    screening: &str,
    mcp_mode: &str,
    tools: Option<&[String]>,
) -> String {
    // JSON.stringify({trusted, screening, mcpMode, tools}) key order. Hand-built
    // because serde_json's map sorts keys and that would change the hash.
    let tools_json = match tools {
        None => "null".to_string(),
        Some(list) => {
            let mut sorted: Vec<String> = list.to_vec();
            sorted.sort_by(|a, b| utf16_cmp(a, b));
            let items: Vec<String> = sorted
                .iter()
                .map(|s| Value::String(s.clone()).to_string())
                .collect();
            format!("[{}]", items.join(","))
        }
    };
    let canonical = format!(
        "{{\"trusted\":{},\"screening\":{},\"mcpMode\":{},\"tools\":{}}}",
        trusted,
        Value::String(screening.to_string()),
        Value::String(mcp_mode.to_string()),
        tools_json
    );
    hex(&Sha256::digest(canonical.as_bytes()))
}

/// JavaScript's default string sort is UTF-16 code-unit order.
fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// Process-local salt for hosted cache keys.
fn hosted_cache_key_salt() -> &'static [u8; 32] {
    static SALT: OnceLock<[u8; 32]> = OnceLock::new();
    SALT.get_or_init(rand::random)
}

fn new_epoch_id() -> String {
    let mut hasher = Sha256::new();
    hasher.update(random_uuid().as_bytes());
    let extra: [u8; 16] = rand::random();
    hasher.update(extra);
    hex(&hasher.finalize())
}

/// The ONLY sanctioned source of a hosted-provider `prompt_cache_key`.
pub fn hosted_prompt_cache_key(epoch_id: &str, retain_epoch: bool) -> Option<String> {
    if !retain_epoch {
        return None;
    }
    if epoch_id.len() != 64
        || !epoch_id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(hosted_cache_key_salt());
    hasher.update(epoch_id.as_bytes());
    let digest = hex(&hasher.finalize());
    Some(format!("pb-{}", &digest[..32]))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn cache_key(persona: &str, conversation: &str) -> String {
    format!("{persona}\u{0}{conversation}")
}

fn system_fingerprint(system_prompt: &str) -> String {
    hex(&Sha256::digest(system_prompt.as_bytes()))
}

fn clone_history(history: &[HistoryTurn]) -> Vec<HistoryTurn> {
    history.to_vec()
}

fn same_history(left: &[HistoryTurn], right: &[HistoryTurn]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right.iter())
            .all(|(a, b)| a.role == b.role && a.text == b.text)
}

fn history_tail(history: &[HistoryTurn], limit: usize) -> Vec<HistoryTurn> {
    if limit == 0 {
        return Vec::new();
    }
    let start = history.len().saturating_sub(limit);
    history[start..].to_vec()
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_epoch_state(
    state: &EpochState,
    expected_key: &str,
    expected_persona: &str,
    expected_conversation: &str,
) -> bool {
    if state.key != expected_key
        || !is_hex64(&state.epoch_id)
        || state.persona != expected_persona
        || state.conversation != expected_conversation
        || !is_hex64(&state.system_fingerprint)
    {
        return false;
    }
    if state.canonical_history.len() != state.base_history.len() + state.epoch_turns.len() * 2 {
        return false;
    }
    if !same_history(
        &state.base_history,
        &state.canonical_history[..state.base_history.len()],
    ) {
        return false;
    }
    for (index, epoch_turn) in state.epoch_turns.iter().enumerate() {
        let canonical_index = state.base_history.len() + index * 2;
        let user = &state.canonical_history[canonical_index];
        let assistant = &state.canonical_history[canonical_index + 1];
        if user.role != HistoryRole::User
            || user.text != epoch_turn.user_message
            || assistant.role != HistoryRole::Assistant
            || assistant.text != epoch_turn.assistant_message
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS: PromptCacheSettings = PromptCacheSettings {
        enabled: true,
        max_epoch_bytes: 100_000,
    };

    fn h(role: HistoryRole, text: &str) -> HistoryTurn {
        HistoryTurn {
            role,
            text: text.into(),
        }
    }

    fn base_input<'a>(
        settings: PromptCacheSettings,
        history: &'a [HistoryTurn],
    ) -> PreparePromptCacheInput<'a> {
        PreparePromptCacheInput {
            settings,
            persona: "phantom",
            conversation: "telegram:504",
            system_prompt: "stable system",
            history,
            trusted: true,
            security_fingerprint: None,
            history_limit: None,
            turn_context: None,
            user_message: "hello",
        }
    }

    #[test]
    fn disabled_returns_none_but_still_observes_persona() {
        let mut m = PromptCacheEpochManager::new();
        let disabled = PromptCacheSettings {
            enabled: false,
            max_epoch_bytes: 80_000,
        };
        let input = base_input(disabled, &[]);
        assert!(m.prepare(&input, None).unwrap().is_none());
        assert_eq!(
            m.active_personas.get("telegram:504").map(String::as_str),
            Some("phantom")
        );
    }

    #[test]
    fn new_then_append_keeps_epoch_id_and_rotates_on_rebase() {
        let mut m = PromptCacheEpochManager::new();
        let mut history: Vec<HistoryTurn> = Vec::new();
        let first = m
            .prepare(&base_input(SETTINGS, &history), None)
            .unwrap()
            .unwrap();
        assert_eq!(first.event, PromptCacheEpochEvent::New);
        assert_eq!(first.reason, Some(PromptCacheReason::NoState));
        assert!(!first.rebased);
        let first_key = hosted_prompt_cache_key(&first.epoch_id, first.retain_epoch);
        assert!(first_key.as_deref().unwrap().starts_with("pb-"));
        assert_eq!(first_key.as_deref().unwrap().len(), 35);
        m.complete(&first, "answer one");
        history.push(h(HistoryRole::User, "hello"));
        history.push(h(HistoryRole::Assistant, "answer one"));

        let mut input = base_input(SETTINGS, &history);
        input.user_message = "two";
        let second = m.prepare(&input, None).unwrap().unwrap();
        assert_eq!(second.event, PromptCacheEpochEvent::Append);
        assert_eq!(second.reason, None);
        assert_eq!(
            hosted_prompt_cache_key(&second.epoch_id, second.retain_epoch),
            first_key
        );
        m.complete(&second, "answer two");

        // history_changed rebases and rotates the hosted key.
        let changed = [h(HistoryRole::User, "different")];
        let third = m
            .prepare(&base_input(SETTINGS, &changed), None)
            .unwrap()
            .unwrap();
        assert_eq!(third.event, PromptCacheEpochEvent::Rebase);
        assert_eq!(third.reason, Some(PromptCacheReason::HistoryChanged));
        assert!(third.rebased);
        assert_ne!(
            hosted_prompt_cache_key(&third.epoch_id, third.retain_epoch),
            first_key
        );
    }

    #[test]
    fn concurrent_turn_and_trust_change_rebase() {
        let mut m = PromptCacheEpochManager::new();
        let first = m
            .prepare(&base_input(SETTINGS, &[]), None)
            .unwrap()
            .unwrap();
        // Still active: a second prepare on the same conversation rebases.
        let second = m
            .prepare(&base_input(SETTINGS, &[]), None)
            .unwrap()
            .unwrap();
        assert_eq!(second.reason, Some(PromptCacheReason::ConcurrentTurn));
        m.fail(&second);
        // fail leaves the prior epoch's state in place; trust change rebases.
        m.complete(&first, "ok");
        let mut input = base_input(SETTINGS, &[]);
        input.trusted = false;
        let third = m.prepare(&input, None).unwrap().unwrap();
        assert_eq!(third.reason, Some(PromptCacheReason::TrustChanged));
        assert_eq!(third.event, PromptCacheEpochEvent::Rebase);
    }

    #[test]
    fn persona_change_rebases_and_security_fingerprint_change_rebases() {
        let mut m = PromptCacheEpochManager::new();
        let first = m
            .prepare(&base_input(SETTINGS, &[]), None)
            .unwrap()
            .unwrap();
        m.complete(&first, "ok");
        let mut input = base_input(SETTINGS, &[]);
        input.security_fingerprint = Some("other-surface");
        let second = m.prepare(&input, None).unwrap().unwrap();
        assert_eq!(second.reason, Some(PromptCacheReason::SecurityChanged));

        let changed = m.observe_persona("other", "telegram:504");
        assert!(changed);
        let third = m
            .prepare(&base_input(SETTINGS, &[]), Some(changed))
            .unwrap()
            .unwrap();
        assert_eq!(third.reason, Some(PromptCacheReason::PersonaChanged));
    }

    #[test]
    fn budget_rebase_and_oversized_base_bypass() {
        let mut m = PromptCacheEpochManager::new();
        let tight = PromptCacheSettings {
            enabled: true,
            max_epoch_bytes: 60,
        };
        let first = m.prepare(&base_input(tight, &[]), None).unwrap().unwrap();
        m.complete(&first, "a-reply-that-pushes-the-epoch-over-budget");
        // History limit 0 keeps the rebuilt base small enough to fit, so this
        // is a budget rebase rather than an oversized-base bypass.
        let mut second_input = base_input(tight, &[]);
        second_input.history_limit = Some(0);
        let second = m.prepare(&second_input, None).unwrap().unwrap();
        assert_eq!(second.reason, Some(PromptCacheReason::Budget));
        assert!(second.rebased);
        assert_eq!(second.event, PromptCacheEpochEvent::Rebase);
        assert!(second.epoch_turns.is_empty());
        assert!(second.projected_epoch_bytes.is_some());
        assert!(second.retain_epoch);

        // Oversized base: the canonical prompt itself exceeds the budget.
        let big_system = "x".repeat(200);
        let mut input = base_input(tight, &[]);
        input.system_prompt = &big_system;
        let bypassed = m.prepare(&input, None).unwrap().unwrap();
        assert_eq!(bypassed.event, PromptCacheEpochEvent::Bypass);
        assert_eq!(bypassed.reason, Some(PromptCacheReason::OversizedBase));
        assert!(bypassed.epoch_turns.is_empty());
        assert!(!bypassed.retain_epoch);
        assert!(hosted_prompt_cache_key(&bypassed.epoch_id, bypassed.retain_epoch).is_none());
    }

    #[test]
    fn invalidate_and_discard_remove_state() {
        let mut m = PromptCacheEpochManager::new();
        let first = m
            .prepare(&base_input(SETTINGS, &[]), None)
            .unwrap()
            .unwrap();
        m.invalidate(
            SETTINGS,
            "phantom",
            "telegram:504",
            PromptCacheReason::ThreatHold,
        );
        assert!(m.states.is_empty());
        // A fresh prepare after invalidation starts a new epoch.
        let second = m
            .prepare(&base_input(SETTINGS, &[]), None)
            .unwrap()
            .unwrap();
        assert_eq!(second.event, PromptCacheEpochEvent::New);
        assert_ne!(second.epoch_id, first.epoch_id);
        m.discard("phantom", "telegram:504");
        assert!(m.states.is_empty());
    }

    #[test]
    fn complete_on_a_replaced_state_is_a_noop_and_fail_keeps_epoch() {
        let mut m = PromptCacheEpochManager::new();
        let first = m
            .prepare(&base_input(SETTINGS, &[]), None)
            .unwrap()
            .unwrap();
        m.fail(&first);
        let state = m.states.values().next().unwrap();
        assert!(!state.active);
        assert!(state.epoch_turns.is_empty());

        let second = m
            .prepare(&base_input(SETTINGS, &[]), None)
            .unwrap()
            .unwrap();
        assert_eq!(second.event, PromptCacheEpochEvent::New);
        assert_eq!(second.epoch_id, first.epoch_id);
        m.complete(&second, "answer");
        // Completing the stale plan after a rebase must not touch the new state.
        let mut input = base_input(SETTINGS, &[]);
        input.user_message = "next";
        m.fail(&second);
        let third = m.prepare(&input, None).unwrap().unwrap();
        m.complete(&first, "stale");
        let state = m.states.values().next().unwrap();
        assert_eq!(state.epoch_id, third.epoch_id);
        assert!(state.epoch_turns.is_empty());
        let _ = third;
    }

    #[test]
    fn estimate_prompt_bytes_counts_system_payload_and_separator() {
        let bytes = estimate_prompt_bytes("sys", &[], &[], None, "hi");
        assert_eq!(bytes, 3 + 2 + 2);
        let bytes = estimate_prompt_bytes("", &[], &[], None, "hi");
        assert_eq!(bytes, 2);
        assert_eq!(estimate_prompt_bytes("sys", &[], &[], None, ""), 3);
        let epoch_turn = EpochTurn {
            turn_context: "ctx".into(),
            user_message: "u".into(),
            assistant_message: "a".into(),
        };
        let expected_payload = render_conversation_payload(&[], &[epoch_turn], None, "now");
        assert_eq!(
            estimate_prompt_bytes("sys", &[], &[], None, "now"),
            3 + 3 + 2
        );
        assert!(expected_payload.contains("ctx"));
    }

    #[test]
    fn security_fingerprint_matches_typescript_canonical_order() {
        // sha256 of {"trusted":true,"screening":"trusted","mcpMode":"default","tools":null}
        let fp = prompt_cache_security_fingerprint(true, "trusted", "default", None);
        assert_eq!(
            fp,
            "d4a673d00cd2d5992ba7f985c9779f827b926a5664f7421500940808f1fd4a06"
        );
        let tools = vec!["Bash".to_string(), "Read".to_string()];
        let fp = prompt_cache_security_fingerprint(false, "screened", "none", Some(&tools));
        assert_eq!(
            fp,
            "0c5c660b96e93f110a07f32623b7ad32d95c42f594c3aa4a6ccd8b10bb7206e2"
        );
        // "none" toolsMode fingerprints as an empty grant, not null.
        let empty: Vec<String> = Vec::new();
        let fp = prompt_cache_security_fingerprint(true, "trusted", "default", Some(&empty));
        assert_eq!(
            fp,
            "14e6861adbf5a169e0103fe8171d874a4e7fa866b0779a8e1e0ecacafc6e7126"
        );
    }

    #[test]
    fn hosted_key_rules() {
        let id = "a".repeat(64);
        assert_eq!(hosted_prompt_cache_key(&id, false), None);
        assert_eq!(hosted_prompt_cache_key("short", true), None);
        let key = hosted_prompt_cache_key(&id, true).unwrap();
        assert!(key.starts_with("pb-"));
        assert_eq!(key.len(), 35);
        assert_eq!(hosted_prompt_cache_key(&id, true), Some(key));
        assert_ne!(
            hosted_prompt_cache_key(&id, true),
            hosted_prompt_cache_key(&"b".repeat(64), true)
        );
    }

    #[test]
    fn invalid_state_is_rejected_and_discarded() {
        let mut m = PromptCacheEpochManager::new();
        let first = m
            .prepare(&base_input(SETTINGS, &[]), None)
            .unwrap()
            .unwrap();
        m.complete(&first, "ok");
        let key = cache_key("phantom", "telegram:504");
        m.states.get_mut(&key).unwrap().epoch_id = "not-hex".into();
        let err = m.prepare(&base_input(SETTINGS, &[]), None);
        assert!(err.is_err());
        assert!(m.states.is_empty());
    }

    #[test]
    fn history_limit_tail_matching() {
        let mut m = PromptCacheEpochManager::new();
        let mut input = base_input(SETTINGS, &[]);
        input.history_limit = Some(2);
        let first = m.prepare(&input, None).unwrap().unwrap();
        assert_eq!(first.event, PromptCacheEpochEvent::New);
        m.complete(&first, "a1");
        // canonical history now: [hello, a1]; tail with limit 2 matches.
        let history = [
            h(HistoryRole::User, "hello"),
            h(HistoryRole::Assistant, "a1"),
        ];
        let mut input = base_input(SETTINGS, &history);
        input.history_limit = Some(2);
        let second = m.prepare(&input, None).unwrap().unwrap();
        assert_eq!(second.event, PromptCacheEpochEvent::Append);
    }
}
