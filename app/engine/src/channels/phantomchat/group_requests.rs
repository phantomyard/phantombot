//! Phantom group requests, phantom side (src/channels/phantomchat/
//! groupRequests.ts; wire contract: phantomchat docs/GROUP-REQUESTS.md).
//!
//! Membership and group info are admin-only on every device, so a phantom ASKS
//! its principal's app, which checks the rules and makes the change as the
//! group's admin. The app answers every live request; silence means it is
//! offline.
//!
//!   phantom → app:  request {requestId, groupId, action, target?, name?, asked?}
//!   app → phantom:  result {requestId, status, message, target?, members?, name?}

use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Map, Value};
use tokio::time::Instant;

use super::control_link::{has_tag, new_id, ControlLink, Identity};
use crate::audio::utf16_prefix;

pub const GROUP_REQUEST_TAG: [&str; 2] = ["phantomchat-group-request", "1"];
pub const GROUP_REQUEST_TYPE: &str = "phantomchat-group-request";
/// Session titles a phantom proposes: the app caps at 128; we ask for less.
pub const TITLE_MAX: usize = 80;
/// How long to wait for the principal's app to answer.
pub const DEFAULT_ANSWER_MS: f64 = 20_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupAction {
    AddMember,
    RemoveMember,
    Rename,
}

impl GroupAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AddMember => "add_member",
            Self::RemoveMember => "remove_member",
            Self::Rename => "rename",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRequest {
    pub request_id: String,
    pub group_id: String,
    pub action: GroupAction,
    pub target: Option<String>,
    pub name: Option<String>,
    /// rename: the principal asked for it in this conversation, which overrides
    /// their own title lock.
    pub asked: bool,
}

impl GroupRequest {
    fn content(&self) -> String {
        let mut body = json!({
            "type": GROUP_REQUEST_TYPE,
            "t": "request",
            "requestId": self.request_id,
            "groupId": self.group_id,
            "action": self.action.as_str(),
        });
        if let Some(target) = &self.target {
            body["target"] = json!(target);
        }
        if let Some(name) = &self.name {
            body["name"] = json!(name);
        }
        if self.asked {
            body["asked"] = json!(true);
        }
        body.to_string()
    }
}

/// Serialized in the TypeScript result's member order (`group … --json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupRequestResult {
    pub status: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Hex pubkey of the principal whose app answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
}

impl GroupRequestResult {
    fn plain(status: &'static str, message: &str) -> Self {
        Self {
            status,
            message: message.into(),
            target: None,
            members: None,
            name: None,
            answered_by: None,
        }
    }
}

/// One line, no control or bidi characters, capped.
pub fn clean_title(name: &str) -> String {
    let spaced: String = name
        .chars()
        .map(|c| match c {
            '\u{0}'..='\u{1f}'
            | '\u{7f}'..='\u{9f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => ' ',
            c => c,
        })
        .collect();
    let line = spaced
        .split(crate::js::is_space)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    crate::js::trim(&utf16_prefix(&line, TITLE_MAX)).to_string()
}

/// `target.trim().replace(/^@/, "")`.
pub fn member_ref(target: &str) -> &str {
    let t = crate::js::trim(target);
    t.strip_prefix('@').unwrap_or(t)
}

/// A validated request. `Err` for anything the app would refuse anyway.
pub fn build_request(
    group_id: &str,
    action: GroupAction,
    target: Option<&str>,
    name: Option<&str>,
    asked: bool,
) -> Result<GroupRequest, String> {
    let id = crate::js::trim(group_id).to_lowercase();
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    if !(16..=256).contains(&id.len()) || !id.bytes().all(hex) {
        return Err(format!("not a PhantomChat group id: {group_id}"));
    }
    let mut request = GroupRequest {
        request_id: new_id(),
        group_id: id,
        action,
        target: None,
        name: None,
        asked,
    };
    if action == GroupAction::Rename {
        let name = clean_title(name.unwrap_or(""));
        if name.is_empty() {
            return Err("rename needs a title".into());
        }
        request.name = Some(name);
        return Ok(request);
    }
    if asked {
        return Err("asked applies to rename only".into());
    }
    let target = member_ref(target.unwrap_or(""));
    if target.is_empty() {
        return Err(format!(
            "{} needs a member: a name, npub or hex pubkey",
            action.as_str()
        ));
    }
    request.target = Some(utf16_prefix(target, 256));
    Ok(request)
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Parse an app → phantom answer for `request_id`; `None` for anything else.
pub fn parse_result(content: &str, request_id: &str) -> Option<GroupRequestResult> {
    let p: Map<String, Value> = serde_json::from_str(content).ok()?;
    let text = |key: &str| p.get(key).and_then(Value::as_str);
    if text("type") != Some(GROUP_REQUEST_TYPE)
        || text("t") != Some("result")
        || text("requestId") != Some(request_id)
    {
        return None;
    }
    let status = text("status")?;
    Some(GroupRequestResult {
        status: ["ok", "refused", "error"]
            .into_iter()
            .find(|known| *known == status)?,
        message: utf16_prefix(text("message").unwrap_or(""), 500),
        target: text("target").filter(|t| is_hex64(t)).map(str::to_string),
        members: p.get("members").and_then(Value::as_array).map(|members| {
            members
                .iter()
                .filter_map(Value::as_str)
                .filter(|m| is_hex64(m))
                .map(str::to_string)
                .collect()
        }),
        name: text("name").map(|n| utf16_prefix(n, 200)),
        answered_by: None,
    })
}

/// Which answer decides the request, if any does yet. Each principal's app
/// checks whether its account admins the group, so an `ok` wins over a refusal
/// and a refusal counts only once every principal answered.
fn decided(answers: &[GroupRequestResult], principals: usize) -> Option<&GroupRequestResult> {
    let with = |status: &str| answers.iter().find(|a| a.status == status);
    with("ok").or_else(|| {
        (answers.len() >= principals)
            .then(|| with("error").or(answers.first()))
            .flatten()
    })
}

/// Send one request to every principal's app and wait for the deciding answer.
pub async fn send_group_request(
    identity: Identity,
    request: &GroupRequest,
    wait: Duration,
) -> Result<GroupRequestResult, String> {
    let since_s = (crate::js::now_ms() as u64 / 1000).saturating_sub(60);
    let mut link = ControlLink::open(identity, GROUP_REQUEST_TAG, since_s)?;
    let result = ask(&mut link, request, wait).await;
    link.close().await;
    Ok(result)
}

async fn ask(link: &mut ControlLink, request: &GroupRequest, wait: Duration) -> GroupRequestResult {
    let principals = link.principals().to_vec();
    let mut sent = false;
    for principal in &principals {
        sent |= link.send(principal, request.content()).await;
    }
    if !sent {
        return GroupRequestResult::plain("error", "no relay accepted the request");
    }
    let deadline = Instant::now() + wait;
    let mut answers: Vec<GroupRequestResult> = Vec::new();
    while let Some(rumor) = link.next(deadline).await {
        if !has_tag(&rumor.tags, GROUP_REQUEST_TAG) {
            continue;
        }
        let Some(mut result) = parse_result(&rumor.content, &request.request_id) else {
            continue;
        };
        result.answered_by = Some(rumor.pubkey);
        match answers
            .iter_mut()
            .find(|a| a.answered_by == result.answered_by)
        {
            Some(earlier) => *earlier = result,
            None => answers.push(result),
        }
        if let Some(answer) = decided(&answers, principals.len()) {
            return answer.clone();
        }
    }
    answers.into_iter().next().unwrap_or_else(|| {
        GroupRequestResult::plain(
            "timeout",
            "no answer from the principal's app (it is not running, or is an older version)",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(
        action: GroupAction,
        target: Option<&str>,
        name: Option<&str>,
    ) -> Option<GroupRequest> {
        build_request(&"AB".repeat(48), action, target, name, false).ok()
    }

    #[test]
    fn requests_validate_the_group_member_and_title() {
        let add = build(GroupAction::AddMember, Some(" @Kai "), None).unwrap();
        assert_eq!(add.target.as_deref(), Some("Kai"));
        assert_eq!(add.group_id, "ab".repeat(48));
        assert!(!add.content().contains("asked"));
        assert!(build(GroupAction::RemoveMember, None, None).is_none());
        assert!(build(GroupAction::Rename, None, Some(" \n ")).is_none());
        assert_eq!(
            build(GroupAction::Rename, None, Some("a\nb"))
                .unwrap()
                .name
                .as_deref(),
            Some("a b")
        );
        assert_eq!(
            build_request("not-a-group", GroupAction::Rename, None, Some("x"), false),
            Err("not a PhantomChat group id: not-a-group".into())
        );
    }

    #[test]
    fn asked_rides_only_on_a_rename() {
        let id = "ab".repeat(48);
        let asked = build_request(&id, GroupAction::Rename, None, Some("x"), true).unwrap();
        assert!(asked.content().contains(r#""asked":true"#));
        assert!(build_request(&id, GroupAction::AddMember, Some("Kai"), None, true).is_err());
    }

    #[test]
    fn titles_are_one_capped_line_without_control_or_bidi_characters() {
        assert_eq!(
            clean_title("  Deye\u{202e} battery\u{0} review  "),
            "Deye battery review"
        );
        assert_eq!(clean_title(&"x".repeat(300)).len(), TITLE_MAX);
    }

    #[test]
    fn results_bind_to_the_request_id_and_validate_fields() {
        let kai = "c".repeat(64);
        let body = |mut b: Value| {
            b["type"] = json!(GROUP_REQUEST_TYPE);
            b["t"] = json!("result");
            b["requestId"] = json!("r1");
            b.to_string()
        };
        let ok = body(json!({"status":"ok","message":"added","target":kai,"members":[kai,"junk"]}));
        let parsed = parse_result(&ok, "r1").unwrap();
        assert_eq!(parsed.members, Some(vec![kai.clone()]));
        assert_eq!(parsed.target, Some(kai));
        assert!(parse_result(&ok, "other").is_none());
        assert!(parse_result(&body(json!({"status":"maybe"})), "r1").is_none());
        assert!(parse_result("nope", "r1").is_none());
    }

    #[test]
    fn an_ok_wins_and_a_refusal_waits_for_every_principal() {
        let answer = |status| GroupRequestResult::plain(status, "");
        assert_eq!(decided(&[answer("refused")], 2), None);
        let both = [answer("refused"), answer("error")];
        assert_eq!(decided(&both, 2).unwrap().status, "error");
        let ok = [answer("refused"), answer("ok")];
        assert_eq!(decided(&ok, 3).unwrap().status, "ok");
    }
}
