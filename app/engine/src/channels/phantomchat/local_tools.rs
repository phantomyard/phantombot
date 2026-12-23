//! PhantomChat Local PC tools, phantom side (src/channels/phantomchat/
//! localTools.ts, issue #747).
//!
//! The principal's desktop app can lend this persona tools that run on that PC
//! once its "Local tools" switch is ON for the contact. Wire protocol: NIP-17
//! rumors carrying BOTH tags `["phantomchat-local-tools","1"]` and
//! `["control","true"]`, to the other party only.
//!
//!   phantom → app:  hello · call · cancel
//!   app → phantom:  capability · revoked · result (chunked: join `data` by seq)
//!
//! Silence means "no device". Trust is the npub pairing: only allow-listed
//! principals are addressed, and only their answers are read.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use futures_util::future::{select, Either};
use serde::{de, Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::control_link::{has_tag, is_id, new_id, ControlLink, Identity, CONTROL_TAG};
use super::crypto::Rumor;
use crate::audio::utf16_prefix;

pub const LOCAL_TOOLS_TAG: [&str; 2] = ["phantomchat-local-tools", "1"];
pub const LOCAL_TOOLS_TYPE: &str = "phantomchat-local-tools";
/// The tools the app can lend.
pub const LOCAL_TOOLS: [&str; 7] = ["bash", "read", "write", "edit", "ls", "find", "grep"];
/// Protocol ceiling: a call runs, and expires, at most 10 minutes ahead.
pub const MAX_CALL_MS: f64 = 600_000.0;
pub const DEFAULT_CALL_TIMEOUT_MS: f64 = 120_000.0;
/// How far behind our clock a device's capability/revoked may be stamped.
pub const FRESHNESS_WINDOW_S: u64 = 5 * 60;
/// Wait past the call's own timeout before the device counts as gone.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCapability {
    /// Hex pubkey of the principal whose app sent it.
    pub owner_hex: String,
    pub device_id: String,
    pub device_name: String,
    pub platform: String,
    pub tools: Vec<String>,
}

impl DeviceCapability {
    /// `deviceName || deviceId`.
    pub fn label(&self) -> &str {
        if self.device_name.is_empty() {
            &self.device_id
        } else {
            &self.device_name
        }
    }
}

/// Serialized in the TypeScript result's member order (`device call --json`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolResult {
    pub status: &'static str,
    pub output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

impl ToolResult {
    fn plain(status: &'static str, output: impl Into<String>) -> Self {
        Self {
            status,
            output: output.into(),
            exit: None,
            truncated: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppMessage {
    Capability {
        device_id: String,
        device_name: String,
        platform: String,
        tools: Vec<String>,
    },
    Revoked {
        device_id: String,
    },
    Result {
        call_id: String,
        seq: u32,
        total: u32,
        /// WTF-8: the app cuts a result by UTF-16 unit, so an emoji on the cut
        /// arrives as half a surrogate pair in each chunk ([`join_chunks`]).
        data: Vec<u8>,
    },
}

/// Keyed on the TAGS, not the content, so a malformed body is still recognised.
pub fn is_local_tools_rumor(tags: &[Vec<String>]) -> bool {
    has_tag(tags, LOCAL_TOOLS_TAG) && has_tag(tags, CONTROL_TAG)
}

fn is_device_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A JSON string as WTF-8 bytes: serde_json refuses a lone surrogate escape in
/// a `String` but decodes one into bytes.
struct Chunk(Vec<u8>);

impl<'de> Deserialize<'de> for Chunk {
    fn deserialize<D: de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl de::Visitor<'_> for V {
            type Value = Chunk;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Chunk, E> {
                Ok(Chunk(v.to_vec()))
            }
        }
        d.deserialize_bytes(V)
    }
}

/// `Number.isInteger(v) && lo <= v && v < hi`.
fn int_in(v: Option<&Value>, lo: f64, hi: f64) -> Option<u32> {
    let n = v?.as_f64()?;
    (n.fract() == 0.0 && n >= lo && n < hi).then_some(n as u32)
}

/// Parse one app → phantom message; `None` for anything malformed or unknown.
pub fn parse_app_message(content: &str) -> Option<AppMessage> {
    #[derive(Deserialize)]
    struct ResultBody {
        #[serde(rename = "type")]
        kind: String,
        t: String,
        data: Chunk,
        #[serde(flatten)]
        rest: Map<String, Value>,
    }
    if let Ok(body) = serde_json::from_str::<ResultBody>(content) {
        if body.kind == LOCAL_TOOLS_TYPE && body.t == "result" {
            let call_id = body.rest.get("callId")?.as_str().filter(|id| is_id(id))?;
            let total = int_in(body.rest.get("total"), 1.0, 10_001.0)?;
            return Some(AppMessage::Result {
                call_id: call_id.to_string(),
                seq: int_in(body.rest.get("seq"), 0.0, f64::from(total))?,
                total,
                data: body.data.0,
            });
        }
    }
    let p: Map<String, Value> = serde_json::from_str(content).ok()?;
    let text = |key: &str| p.get(key).and_then(Value::as_str);
    if text("type") != Some(LOCAL_TOOLS_TYPE) {
        return None;
    }
    let device_id = text("deviceId")
        .filter(|id| is_device_id(id))?
        .to_ascii_lowercase();
    match text("t")? {
        "capability" => Some(AppMessage::Capability {
            device_id,
            device_name: utf16_prefix(text("deviceName").unwrap_or(""), 128),
            platform: utf16_prefix(text("platform").unwrap_or(""), 32),
            tools: p
                .get("tools")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .filter(|tool| LOCAL_TOOLS.contains(tool))
                .map(str::to_string)
                .collect(),
        }),
        "revoked" => Some(AppMessage::Revoked { device_id }),
        _ => None,
    }
}

/// Join WTF-8 chunks, putting a surrogate pair split across two of them back
/// together. A half with no partner becomes U+FFFD.
fn join_chunks<'a>(chunks: impl Iterator<Item = &'a Vec<u8>>) -> String {
    let bytes: Vec<u8> = chunks.flatten().copied().collect();
    // In WTF-8 only a surrogate half starts with ED A0..BF.
    let half = |at: usize| match bytes.get(at..at + 3) {
        Some(&[0xED, b, c]) if b >= 0xA0 => {
            Some(0xD000 | (u16::from(b & 0x3F) << 6) | u16::from(c & 0x3F))
        }
        _ => None,
    };
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let Some(first) = half(at) else {
            out.push(bytes[at]);
            at += 1;
            continue;
        };
        let pair = half(at + 3).and_then(|second| {
            char::decode_utf16([first, second])
                .next()
                .and_then(Result::ok)
        });
        at += if pair.is_some() { 6 } else { 3 };
        let c = pair.unwrap_or('\u{FFFD}');
        out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse the joined `data` of a result; a malformed body is an error result.
pub fn parse_tool_result(data: &str) -> ToolResult {
    let malformed = || ToolResult::plain("error", "malformed result from the device");
    let Ok(Value::Object(v)) = crate::js_json::json_parse(data) else {
        return malformed();
    };
    let status = v.get("status").and_then(Value::as_str);
    let Some(status) = ["ok", "error", "cancelled", "timeout"]
        .into_iter()
        .find(|known| Some(*known) == status)
    else {
        return malformed();
    };
    ToolResult {
        status,
        output: v
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        // `1.0` prints as `1` in JavaScript.
        exit: v.get("exit").filter(|e| e.is_number()).map(|e| {
            e.as_f64()
                .filter(|n| n.fract() == 0.0 && n.abs() < 9e15)
                .map_or_else(|| e.clone(), |n| json!(n as i64))
        }),
        truncated: v.get("truncated").and_then(Value::as_bool),
    }
}

/// `buildCall`: a validated `call` body and its id. `Err` for anything the app
/// would refuse anyway, so the caller gets a clear error instead of silence.
pub fn build_call(
    device_id: &str,
    tool: &str,
    args: &Value,
    timeout_ms: Option<f64>,
    group_id: Option<&str>,
    now_ms: f64,
) -> Result<(String, Value), String> {
    if !LOCAL_TOOLS.contains(&tool) {
        return Err(format!(
            "unknown tool '{tool}' (one of: {})",
            LOCAL_TOOLS.join(", ")
        ));
    }
    if !is_device_id(device_id) {
        return Err(format!("not a device id: {device_id}"));
    }
    if !args.is_object() {
        return Err("args must be a JSON object, e.g. {\"command\":\"ls\"}".into());
    }
    let timeout_ms = timeout_ms.unwrap_or(DEFAULT_CALL_TIMEOUT_MS);
    if timeout_ms.fract() != 0.0 || !(1.0..=MAX_CALL_MS).contains(&timeout_ms) {
        return Err(format!(
            "timeout must be 1 ms .. {} minutes",
            MAX_CALL_MS / 60_000.0
        ));
    }
    let call_id = new_id();
    let mut call = json!({
        "type": LOCAL_TOOLS_TYPE,
        "t": "call",
        "callId": call_id,
        "deviceId": device_id.to_ascii_lowercase(),
        "tool": tool,
        "args": args,
        // The call can't outlive its own timeout, so that is the expiry.
        "expiresAt": (now_ms + timeout_ms) as u64,
        "timeoutMs": timeout_ms as u64,
    });
    if let Some(group) = group_id.filter(|g| !g.is_empty()) {
        call["groupId"] = json!(group);
    }
    Ok((call_id, call))
}

/// Find a device by id or (case-insensitive) name. A name shared by two
/// devices matches neither.
pub fn find_device<'a>(
    devices: &'a [DeviceCapability],
    reference: &str,
) -> Option<&'a DeviceCapability> {
    let r = crate::js::trim(reference).to_lowercase();
    if let Some(device) = devices.iter().find(|d| d.device_id == r) {
        return Some(device);
    }
    let mut named = devices.iter().filter(|d| d.device_name.to_lowercase() == r);
    named.next().filter(|_| named.next().is_none())
}

struct Pending {
    call_id: String,
    owner_hex: String,
    total: u32,
    parts: BTreeMap<u32, Vec<u8>>,
}

/// One session's view of the principals' devices: pure state, fed rumors.
#[derive(Default)]
struct DeviceBook {
    devices: Vec<DeviceCapability>,
    since_s: u64,
    /// Newest capability/revoked per (owner, device), so a late older one
    /// can't undo a newer one.
    device_at: BTreeMap<(String, String), (u64, bool)>,
    pending: Option<Pending>,
}

impl DeviceBook {
    /// Apply one principal's rumor; the finished result when it completes the
    /// pending call.
    fn take(&mut self, rumor: &Rumor) -> Option<ToolResult> {
        if !is_local_tools_rumor(&rumor.tags) {
            return None;
        }
        let owner = &rumor.pubkey;
        match parse_app_message(&rumor.content)? {
            AppMessage::Capability {
                device_id,
                device_name,
                platform,
                tools,
            } => {
                if !self.newer(owner, &device_id, rumor.created_at, false) {
                    return None;
                }
                let device = DeviceCapability {
                    owner_hex: owner.clone(),
                    device_id,
                    device_name,
                    platform,
                    tools,
                };
                match self
                    .devices
                    .iter_mut()
                    .find(|d| d.device_id == device.device_id)
                {
                    Some(known) => *known = device,
                    None => self.devices.push(device),
                }
                None
            }
            AppMessage::Revoked { device_id } => {
                if self.newer(owner, &device_id, rumor.created_at, true) {
                    self.devices
                        .retain(|d| d.device_id != device_id || d.owner_hex != *owner);
                }
                None
            }
            AppMessage::Result {
                call_id,
                seq,
                total,
                data,
            } => {
                // Only the device we called may answer it: a result for our
                // call id from another principal's app is ignored.
                let pending = self
                    .pending
                    .as_mut()
                    .filter(|p| p.call_id == call_id && p.owner_hex == *owner)?;
                if pending.parts.is_empty() {
                    pending.total = total;
                } else if total != pending.total {
                    return None;
                }
                pending.parts.insert(seq, data);
                if pending.parts.len() < pending.total as usize {
                    return None;
                }
                let data = join_chunks(pending.parts.values());
                self.pending = None;
                Some(parse_tool_result(&data))
            }
        }
    }

    /// Capability/revoked rumors are stamped by the DEVICE's clock, so the
    /// window tolerates minutes of skew. Same-second tie: a revoke wins, so
    /// the switch going OFF is never lost.
    fn newer(&mut self, owner: &str, device_id: &str, at: u64, revoked: bool) -> bool {
        if at < self.since_s {
            return false;
        }
        let key = (owner.to_string(), device_id.to_string());
        if let Some((last, last_revoked)) = self.device_at.get(&key) {
            if at < *last || (at == *last && *last_revoked) {
                return false;
            }
        }
        self.device_at.insert(key, (at, revoked));
        true
    }
}

/// One short-lived session as the persona: address the principals' apps and
/// read their answers. Close it when done.
pub struct LocalToolsClient {
    link: ControlLink,
    book: DeviceBook,
}

/// One `call`, as [`LocalToolsClient::call`] sends it.
pub struct CallRequest<'a> {
    pub tool: &'a str,
    pub args: &'a Value,
    pub timeout_ms: Option<f64>,
    pub group_id: Option<&'a str>,
    /// Wait past the call's own timeout.
    pub grace: Duration,
}

const NOT_SENT: &str = "no relay accepted the message";

impl LocalToolsClient {
    pub fn open(identity: Identity) -> Result<Self, String> {
        let since_s = (crate::js::now_ms() as u64 / 1000).saturating_sub(FRESHNESS_WINDOW_S);
        Ok(Self {
            link: ControlLink::open(identity, LOCAL_TOOLS_TAG, since_s)?,
            book: DeviceBook {
                since_s,
                ..DeviceBook::default()
            },
        })
    }

    /// Say hello to every principal's app and collect capabilities for `wait`.
    /// Returns early once `until` (an id or name) has answered.
    pub async fn discover(
        &mut self,
        wait: Duration,
        until: Option<&str>,
    ) -> Result<&[DeviceCapability], String> {
        for principal in self.link.principals().to_vec() {
            let hello = json!({"type": LOCAL_TOOLS_TYPE, "t": "hello"}).to_string();
            if !self.link.send(&principal, hello).await {
                return Err(NOT_SENT.into());
            }
        }
        let deadline = Instant::now() + wait;
        while until.is_none_or(|r| find_device(&self.book.devices, r).is_none()) {
            let Some(rumor) = self.link.next(deadline).await else {
                break;
            };
            self.book.take(&rumor);
        }
        Ok(&self.book.devices)
    }

    /// Run one tool on `device`. `timeout` when nothing came back in time (the
    /// device is gone), `cancelled` when `cancel` fires (the app is told).
    pub async fn call(
        &mut self,
        device: &DeviceCapability,
        request: CallRequest<'_>,
        cancel: &Notify,
    ) -> Result<ToolResult, String> {
        let CallRequest {
            tool,
            args,
            timeout_ms,
            group_id,
            grace,
        } = request;
        if !device.tools.iter().any(|t| t == tool) {
            return Err(format!(
                "device '{}' does not offer '{tool}'",
                device.label()
            ));
        }
        let now = crate::js::now_ms();
        let (call_id, call) = build_call(&device.device_id, tool, args, timeout_ms, group_id, now)?;
        self.book.pending = Some(Pending {
            call_id: call_id.clone(),
            owner_hex: device.owner_hex.clone(),
            total: 0,
            parts: BTreeMap::new(),
        });
        if !self.link.send(&device.owner_hex, call.to_string()).await {
            return Err(NOT_SENT.into());
        }
        let limit = Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_CALL_TIMEOUT_MS) as u64);
        let deadline = Instant::now() + limit + grace;
        let mut cancelled = std::pin::pin!(cancel.notified());
        loop {
            let step = {
                let next = std::pin::pin!(self.link.next(deadline));
                match select(next, cancelled.as_mut()).await {
                    Either::Left((rumor, _)) => Some(rumor),
                    Either::Right(_) => None,
                }
            };
            match step {
                Some(Some(rumor)) => {
                    if let Some(result) = self.book.take(&rumor) {
                        return Ok(result);
                    }
                }
                Some(None) => {
                    return Ok(ToolResult::plain(
                        "timeout",
                        format!(
                            "no answer from device '{}' — treat it as unavailable",
                            device.label()
                        ),
                    ))
                }
                None => {
                    let cancel =
                        json!({"type": LOCAL_TOOLS_TYPE, "t": "cancel", "callId": call_id});
                    // Best effort: the command ends either way.
                    self.link.send(&device.owner_hex, cancel.to_string()).await;
                    return Ok(ToolResult::plain("cancelled", "cancelled"));
                }
            }
        }
    }

    pub async fn close(&mut self) {
        self.link.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE: &str = "0123456789abcdef0123456789abcdef";

    fn body(mut b: Value) -> String {
        b["type"] = json!(LOCAL_TOOLS_TYPE);
        b.to_string()
    }

    fn tags() -> Vec<Vec<String>> {
        super::super::control_link::fake::tagged(LOCAL_TOOLS_TAG)
    }

    #[test]
    fn a_local_tools_rumor_needs_both_tags() {
        assert!(is_local_tools_rumor(&tags()));
        assert!(!is_local_tools_rumor(&tags()[..1]));
        assert!(!is_local_tools_rumor(&tags()[1..]));
        assert!(!is_local_tools_rumor(&[]));
    }

    #[test]
    fn app_messages_are_validated_field_by_field() {
        let cap =
            json!({"t":"capability","deviceId":DEVICE.to_uppercase(),"tools":["bash","rm-rf",7]});
        assert_eq!(
            parse_app_message(&body(cap)),
            Some(AppMessage::Capability {
                device_id: DEVICE.into(),
                device_name: String::new(),
                platform: String::new(),
                tools: vec!["bash".into()],
            })
        );
        for bad in [
            json!({"t":"capability","deviceId":"short","tools":[]}),
            json!({"t":"capability","deviceId":DEVICE}),
            json!({"t":"result","callId":"a","seq":2,"total":2,"data":""}),
            json!({"t":"result","callId":"a","seq":0.5,"total":2,"data":""}),
            json!({"t":"result","callId":"a","seq":0,"total":10_001,"data":""}),
            json!({"t":"result","callId":"bad id!","seq":0,"total":1,"data":""}),
            json!({"t":"result","callId":"a","seq":0,"total":1,"data":5}),
            json!({"t":"unknown","deviceId":DEVICE}),
        ] {
            assert_eq!(parse_app_message(&body(bad.clone())), None, "{bad}");
        }
        assert_eq!(parse_app_message("not json"), None);
        let other = json!({"type":"text","t":"revoked","deviceId":DEVICE});
        assert_eq!(parse_app_message(&other.to_string()), None);
    }

    #[test]
    fn malformed_results_are_errors_and_exit_prints_like_javascript() {
        assert_eq!(parse_tool_result("{}").status, "error");
        assert_eq!(
            parse_tool_result("nope").output,
            "malformed result from the device"
        );
        let r = parse_tool_result(r#"{"status":"ok","exit":1.0,"truncated":true}"#);
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"status":"ok","output":"","exit":1,"truncated":true}"#
        );
    }

    #[test]
    fn an_emoji_split_between_two_chunks_survives() {
        let whole = r#"{"status":"ok","output":"a😀é\ud83d"}"#;
        let units: Vec<u16> = whole.encode_utf16().collect();
        // Every cut, including the one inside the surrogate pair.
        for cut in 1..units.len() {
            let chunk = |part: &[u16]| {
                // `JSON.stringify` escapes a lone surrogate half.
                let text: String = char::decode_utf16(part.iter().copied())
                    .map(|c| match c {
                        Ok('"') => "\\\"".into(),
                        Ok('\\') => "\\\\".into(),
                        Ok(c) => c.to_string(),
                        Err(e) => format!("\\u{:04x}", e.unpaired_surrogate()),
                    })
                    .collect();
                let content = format!(
                    r#"{{"type":"{LOCAL_TOOLS_TYPE}","t":"result","callId":"c","seq":0,"total":1,"data":"{text}"}}"#
                );
                match parse_app_message(&content) {
                    Some(AppMessage::Result { data, .. }) => data,
                    other => panic!("cut {cut}: {other:?}"),
                }
            };
            let parts = [chunk(&units[..cut]), chunk(&units[cut..])];
            assert_eq!(join_chunks(parts.iter()), whole, "cut {cut}");
        }
        assert_eq!(
            join_chunks([vec![0xED, 0xA0, 0xBD]].iter()),
            "\u{FFFD}",
            "a half with no partner"
        );
    }

    #[test]
    fn build_call_enforces_the_protocol_limits() {
        let ls = json!({"command":"ls"});
        let (id, call) = build_call(DEVICE, "bash", &ls, None, None, 1_000_000.0).unwrap();
        assert_eq!(call["expiresAt"], 1_120_000);
        assert_eq!(call["callId"], json!(id));
        assert!(is_id(&id) && call.get("groupId").is_none());
        let err =
            |tool, args: &Value, ms| build_call(DEVICE, tool, args, ms, None, 0.0).unwrap_err();
        assert!(err("rm", &ls, None).starts_with("unknown tool 'rm' (one of: bash, read"));
        assert!(err("bash", &json!([]), None).contains("JSON object"));
        assert_eq!(
            err("bash", &ls, Some(600_001.0)),
            "timeout must be 1 ms .. 10 minutes"
        );
        assert!(build_call("nope", "bash", &ls, None, None, 0.0).is_err());
    }

    #[test]
    fn a_shared_device_name_matches_neither() {
        let device = |id: &str, name: &str| DeviceCapability {
            owner_hex: "o".into(),
            device_id: id.into(),
            device_name: name.into(),
            platform: String::new(),
            tools: vec![],
        };
        let devices = [device("a", "Desk"), device("b", "Lap"), device("c", "lap")];
        assert_eq!(find_device(&devices, " DESK ").unwrap().device_id, "a");
        assert!(find_device(&devices, "lap").is_none());
        assert_eq!(find_device(&devices, "c").unwrap().device_name, "lap");
    }

    #[test]
    fn device_freshness_ordering_and_revokes() {
        let mut book = DeviceBook {
            since_s: 1000,
            ..DeviceBook::default()
        };
        let mut feed = |owner: &str, at: u64, content: Value| {
            book.take(&Rumor {
                kind: 14,
                created_at: at,
                tags: tags(),
                content: body(content),
                pubkey: owner.into(),
                id: String::new(),
            });
            book.devices.len()
        };
        let cap = json!({"t":"capability","deviceId":DEVICE,"tools":["bash"]});
        let revoke = json!({"t":"revoked","deviceId":DEVICE});
        assert_eq!(feed("o", 999, cap.clone()), 0, "outside the window");
        assert_eq!(feed("o", 1200, revoke.clone()), 0);
        assert_eq!(feed("o", 1100, cap.clone()), 0, "older than the revoke");
        assert_eq!(feed("o", 1200, cap.clone()), 0, "a same-second revoke wins");
        assert_eq!(feed("o", 1300, cap), 1);
        assert_eq!(feed("other", 1400, revoke.clone()), 1, "not its device");
        assert_eq!(feed("o", 1300, revoke), 0, "same-second revoke applies");
    }
}
