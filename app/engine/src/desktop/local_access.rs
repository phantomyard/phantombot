//! The per-contact "Local PC access" gate
//! (`app/host/desktop/localTools/localAccess.ts`, issue #276).
//!
//! Stored here and never derived from anything a remote sends. A contact is ON
//! once the principal added it as a Phantom (or Provider) in the desktop app,
//! until they turn it off in its Edit pane. A kind-0 `bot: true` grants
//! nothing: this file does not know that flag exists.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Map, Number, Value};

/// The furthest ahead a call may set its expiry. Bounds the replay memory.
pub const MAX_CALL_LIFETIME_MS: f64 = 10.0 * 60_000.0;
pub const LOCAL_TOOL_NAMES: [&str; 7] = ["bash", "read", "write", "edit", "ls", "find", "grep"];

fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_hex_pubkey(value: &str) -> bool {
    is_lower_hex(value, 64)
}

/// `local-access.json`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalAccessState {
    /// Identifies this PC to phantoms. Random per install, never sent to
    /// relays in the clear.
    pub device_id: String,
    /// Whose switches these are. A different login starts with everything OFF.
    pub owner_pubkey: Option<String>,
    /// Contacts with the switch ON, mapped to when it was turned on.
    pub enabled: BTreeMap<String, Number>,
    /// Handled calls per sender and their expiry, so a relay replay cannot run
    /// a call twice.
    pub seen_calls: BTreeMap<String, Number>,
}

impl LocalAccessState {
    pub fn new(device_id: String) -> Self {
        Self {
            device_id,
            owner_pubkey: None,
            enabled: BTreeMap::new(),
            seen_calls: BTreeMap::new(),
        }
    }

    /// Anything at all to a valid state; what is malformed grants nothing.
    pub fn parse(raw: &Value, new_device_id: impl FnOnce() -> String) -> Self {
        let numbers = |key: &str| {
            raw[key]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(name, at)| Some((name.clone(), at.as_number()?.clone())))
        };
        Self {
            device_id: raw["deviceId"]
                .as_str()
                .filter(|id| is_lower_hex(id, 32))
                .map_or_else(new_device_id, str::to_owned),
            owner_pubkey: raw["ownerPubkey"]
                .as_str()
                .filter(|owner| is_hex_pubkey(owner))
                .map(str::to_owned),
            enabled: numbers("enabled")
                .filter(|(pubkey, _)| is_hex_pubkey(pubkey))
                .collect(),
            seen_calls: numbers("seenCalls").collect(),
        }
    }

    /// Fails closed when the signed-in identity changes. Returns true when any
    /// switch was cleared.
    pub fn set_owner(&mut self, owner_pubkey: &str) -> bool {
        if self.owner_pubkey.as_deref() == Some(owner_pubkey) {
            return false;
        }
        let had_switches = !self.enabled.is_empty();
        self.owner_pubkey = Some(owner_pubkey.to_owned());
        self.enabled.clear();
        self.seen_calls.clear();
        had_switches
    }

    pub fn is_enabled(&self, pubkey: &str) -> bool {
        self.enabled.contains_key(pubkey)
    }

    /// The whole gate. Everything but [`CallDecision::Run`] gets no answer at
    /// all: the sender learns nothing about this PC.
    pub fn decide(
        &self,
        sender: &str,
        call: &ToolCall,
        group: Option<&CallGroupInfo>,
        now: f64,
    ) -> CallDecision {
        if self.owner_pubkey.is_none() {
            return CallDecision::NoOwner;
        }
        if !self.is_enabled(sender) {
            return CallDecision::SwitchOff;
        }
        if call.device_id != self.device_id {
            return CallDecision::WrongDevice;
        }
        let expires_at = millis(&call.expires_at);
        if expires_at <= now || expires_at > now + MAX_CALL_LIFETIME_MS {
            return CallDecision::Expired;
        }
        if self.seen_calls.contains_key(&seen_key(sender, call)) {
            return CallDecision::Replay;
        }
        // A Session with a contact whose switch is ON counts as that contact.
        // Other members change nothing: the switch belongs to the verified
        // sender.
        let session = |group: &CallGroupInfo| {
            group.is_session && group.members.iter().any(|member| member == sender)
        };
        if call.in_group && !group.is_some_and(session) {
            return CallDecision::GroupDenied;
        }
        CallDecision::Run
    }

    pub fn remember(&mut self, sender: &str, call: &ToolCall, now: f64) {
        self.seen_calls.retain(|_, expiry| millis(expiry) > now);
        self.seen_calls
            .insert(seen_key(sender, call), call.expires_at.clone());
    }
}

/// The sender picks callId, so one contact's id must not burn the same id for
/// another.
fn seen_key(sender: &str, call: &ToolCall) -> String {
    format!("{sender}:{}", call.call_id)
}

fn millis(at: &Number) -> f64 {
    at.as_f64().unwrap_or(f64::NAN)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub call_id: String,
    pub device_id: String,
    pub tool: String,
    pub args: Map<String, Value>,
    /// Unix milliseconds.
    pub expires_at: Number,
    /// The call is made from inside a group-class chat.
    pub in_group: bool,
    pub timeout_ms: Option<Number>,
}

impl ToolCall {
    pub fn parse(raw: &Value) -> Option<Self> {
        let call_id = raw["callId"].as_str().filter(|id| {
            (1..=64).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })?;
        // Absent is fine; present with the wrong type is not.
        let in_group = match raw.get("groupId") {
            None => false,
            Some(group) => {
                group.as_str()?;
                true
            }
        };
        let timeout_ms = match raw.get("timeoutMs") {
            None => None,
            Some(timeout) => Some(timeout.as_number()?.clone()),
        };
        Some(Self {
            call_id: call_id.to_owned(),
            device_id: raw["deviceId"].as_str()?.to_owned(),
            tool: raw["tool"]
                .as_str()
                .filter(|tool| LOCAL_TOOL_NAMES.contains(tool))?
                .to_owned(),
            args: raw["args"].as_object()?.clone(),
            expires_at: raw["expiresAt"].as_number()?.clone(),
            in_group,
            timeout_ms,
        })
    }
}

/// What the page read from its group store for the call's `groupId`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallGroupInfo {
    pub is_session: bool,
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallDecision {
    Run,
    SwitchOff,
    WrongDevice,
    Expired,
    Replay,
    GroupDenied,
    NoOwner,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: f64 = 1_000_000.0;

    fn key(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn device() -> String {
        "d".repeat(32)
    }

    fn state(on: bool) -> LocalAccessState {
        let mut s = LocalAccessState::new(device());
        s.owner_pubkey = Some(key('a'));
        if on {
            s.enabled.insert(key('b'), 1.into());
        }
        s
    }

    fn raw(extra: Value) -> Value {
        let mut call = json!({
            "callId": "c1", "deviceId": device(), "tool": "bash",
            "args": {"command": "ls"}, "expiresAt": NOW + 1000.0,
        });
        for (name, value) in extra.as_object().unwrap() {
            call[name] = value.clone();
        }
        call
    }

    fn call(extra: Value) -> ToolCall {
        ToolCall::parse(&raw(extra)).unwrap()
    }

    fn decide(state: &LocalAccessState, sender: char, extra: Value) -> CallDecision {
        state.decide(&key(sender), &call(extra), None, NOW)
    }

    #[test]
    fn runs_only_for_a_contact_with_the_switch_on() {
        assert_eq!(decide(&state(true), 'b', json!({})), CallDecision::Run);
        assert_eq!(
            decide(&state(false), 'b', json!({})),
            CallDecision::SwitchOff
        );
        assert_eq!(
            decide(&state(true), 'c', json!({})),
            CallDecision::SwitchOff
        );
    }

    #[test]
    fn the_default_for_every_contact_is_off() {
        assert!(!LocalAccessState::new(device()).is_enabled(&key('b')));
        assert!(!LocalAccessState::parse(&json!({}), device).is_enabled(&key('b')));
    }

    #[test]
    fn ignores_a_call_for_another_device() {
        let other = json!({"deviceId": "e".repeat(32)});
        assert_eq!(decide(&state(true), 'b', other), CallDecision::WrongDevice);
    }

    #[test]
    fn drops_a_call_past_its_expiry_or_claiming_too_long_a_life() {
        let at = |at: f64| decide(&state(true), 'b', json!({"expiresAt": at}));
        assert_eq!(at(NOW), CallDecision::Expired);
        assert_eq!(at(NOW + MAX_CALL_LIFETIME_MS), CallDecision::Run);
        assert_eq!(at(NOW + MAX_CALL_LIFETIME_MS + 1.0), CallDecision::Expired);
    }

    #[test]
    fn replay_memory_is_kept_per_sender() {
        let mut s = state(true);
        s.enabled.insert(key('c'), 1.into());
        s.remember(&key('b'), &call(json!({})), NOW);
        assert_eq!(decide(&s, 'b', json!({})), CallDecision::Replay);
        assert_eq!(decide(&s, 'c', json!({})), CallDecision::Run);
    }

    #[test]
    fn a_group_call_runs_only_in_a_session_that_holds_the_sender() {
        let decide = |on: bool, group: Option<(bool, &[char])>| {
            let group = group.map(|(is_session, members)| CallGroupInfo {
                is_session,
                members: members.iter().map(|c| key(*c)).collect(),
            });
            let call = call(json!({"groupId": "g"}));
            state(on).decide(&key('b'), &call, group.as_ref(), NOW)
        };
        assert_eq!(decide(true, Some((true, &['a', 'b']))), CallDecision::Run);
        assert_eq!(
            decide(false, Some((true, &['a', 'b']))),
            CallDecision::SwitchOff
        );
        assert_eq!(
            decide(true, Some((true, &['a', 'b', 'c']))),
            CallDecision::Run
        );
        assert_eq!(
            decide(true, Some((false, &['a', 'b']))),
            CallDecision::GroupDenied
        );
        assert_eq!(
            decide(true, Some((true, &['a', 'c']))),
            CallDecision::GroupDenied
        );
        assert_eq!(decide(true, None), CallDecision::GroupDenied);
    }

    #[test]
    fn refuses_everything_before_anyone_is_signed_in() {
        let mut s = state(true);
        s.owner_pubkey = None;
        assert_eq!(decide(&s, 'b', json!({})), CallDecision::NoOwner);
    }

    #[test]
    fn turns_every_switch_off_when_a_different_identity_signs_in() {
        let mut s = state(true);
        assert!(!s.set_owner(&key('a')));
        assert!(s.is_enabled(&key('b')));
        assert!(s.set_owner(&key('c')));
        assert!(!s.is_enabled(&key('b')));
        assert!(!s.set_owner(&key('c')));
    }

    #[test]
    fn survives_a_malformed_file_without_granting_anything() {
        let file =
            json!({"deviceId": "x", "enabled": {"nope": 1, key('b'): "yes"}, "ownerPubkey": 5});
        for raw in [file, Value::Null, json!([1]), json!("x")] {
            assert_eq!(
                LocalAccessState::parse(&raw, device),
                LocalAccessState::new(device())
            );
        }
    }

    #[test]
    fn forgets_expired_call_ids() {
        let mut s = state(true);
        s.seen_calls.insert("old".into(), 1.into());
        s.remember(&key('b'), &call(json!({})), NOW);
        let seen: Vec<_> = s.seen_calls.keys().cloned().collect();
        assert_eq!(seen, [format!("{}:c1", key('b'))]);
    }

    #[test]
    fn accepts_a_well_formed_call_and_rejects_the_rest() {
        assert!(ToolCall::parse(&raw(json!({}))).is_some());
        assert!(ToolCall::parse(&raw(json!({"groupId": "g", "timeoutMs": 5}))).is_some());
        for bad in [
            json!({"tool": "rm"}),
            json!({"callId": "../x"}),
            json!({"callId": ""}),
            json!({"callId": "x".repeat(65)}),
            json!({"args": []}),
            json!({"expiresAt": "soon"}),
            json!({"groupId": null}),
            json!({"timeoutMs": "5"}),
        ] {
            assert!(ToolCall::parse(&raw(bad.clone())).is_none(), "{bad}");
        }
        assert!(ToolCall::parse(&Value::Null).is_none());
    }
}
