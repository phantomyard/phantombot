//! Which Telegram updates this bot acts on (the poll loop of
//! `runTelegramServer`, `src/channels/core/engine.ts`): the allowlist, whose
//! command a group slash command is, and who a group message is for.
//!
//! Updates go through in poll order, on the poll loop, so every bot in a group
//! reaches the same decision about each message.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use serde_json::{json, Value};

use super::commands::slash_command_target;
use super::group_catchup::GroupChatState;
use super::reactions::{ChannelReaction, ReactionAction};
use super::routing::{decide_group_reply, match_persona_names};
use super::telegram_parse::{self, TelegramMessage};
use crate::turn::hold_relay::{group_hold_line, hold_count, HoldThreadRelay};
use crate::{js, log};

/// A message this bot answers.
#[derive(Debug)]
pub(super) struct Admitted {
    pub message: TelegramMessage,
    /// An allow-listed sender. Open bots answer anyone, with no authority.
    pub trusted: bool,
    /// Group messages this bot saw but did not answer.
    pub context: Option<String>,
}

#[derive(Debug)]
pub(super) enum Route {
    /// Slash commands are answered ahead of the turn queue, so `/stop` reaches
    /// a turn that hangs.
    Command(Admitted),
    Turn(Admitted),
}

#[derive(Default)]
struct Group {
    last_addressed: Vec<String>,
    seen: GroupChatState,
}

pub(super) struct Admission {
    persona: String,
    allowed: Vec<Value>,
    /// Every bot in the group is configured with the same names, so all of them
    /// route alike. This bot's `@username` is deliberately not one of them: the
    /// others cannot see it and would decide differently.
    names: Vec<String>,
    pub bot_username: Option<String>,
    groups: Mutex<HashMap<String, Group>>,
    hold: Mutex<HoldThreadRelay>,
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn is_group(message: &TelegramMessage) -> bool {
    matches!(message.chat_type, Some("group" | "supergroup"))
}

impl Admission {
    pub fn new(
        persona: &str,
        account: &Value,
        bot_username: Option<String>,
        agent_dir: &Path,
    ) -> Self {
        let list = |key: &str| account[key].as_array().cloned().unwrap_or_default();
        let mut names: Vec<String> = list("groupPersonaNames")
            .iter()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect();
        if !names.iter().any(|name| same_name(name, persona)) {
            names.push(persona.to_owned());
        }
        Self {
            persona: persona.to_owned(),
            allowed: list("allowedUserIds"),
            names,
            bot_username,
            groups: Mutex::default(),
            hold: Mutex::new(HoldThreadRelay::new(agent_dir.to_str(), None, None)),
        }
    }

    /// `None` for a stranger. `Some(true)` for an allow-listed sender.
    fn principal(&self, sender_id: &str) -> Option<bool> {
        if self.allowed.is_empty() {
            return Some(false);
        }
        let sender = sender_id.parse::<i64>().ok()?;
        self.allowed
            .iter()
            .any(|id| id.as_i64() == Some(sender))
            .then_some(true)
    }

    fn info(&self, what: &str, chat: &str, sender: &str) {
        log::info(
            &format!("telegram: {what}"),
            &[
                ("chatId", json!(chat)),
                ("fromUserId", json!(sender)),
                ("persona", json!(self.persona)),
            ],
        );
    }

    pub fn message(&self, message: TelegramMessage) -> Option<Route> {
        let (chat, sender) = (message.conversation_id.clone(), message.sender_id.clone());
        let Some(trusted) = self.principal(&sender) else {
            self.info("rejecting unauthorized user", &chat, &sender);
            return None;
        };
        self.info("incoming", &chat, &sender);
        // Hold notices follow the owner into a group. Their DM has them already.
        if is_group(&message) && trusted {
            lock(&self.hold).touch(&chat, None);
        }
        let command = message.voice.is_none() && message.text.starts_with('/');
        if command && is_group(&message) && !self.commands_us(&message) {
            self.info("group command for another bot", &chat, &sender);
            return None;
        }
        let admitted = Admitted {
            message,
            trusted,
            context: None,
        };
        if command {
            return Some(Route::Command(admitted));
        }
        self.turn(admitted).map(Route::Turn)
    }

    /// Every bot in the group gets the command, so an ungated `/restart` would
    /// restart them all: `/cmd@bot` is for that bot, a bare one for the bot the
    /// thread is with.
    fn commands_us(&self, message: &TelegramMessage) -> bool {
        match slash_command_target(&message.text) {
            Some(target) => self
                .bot_username
                .as_deref()
                .is_some_and(|us| same_name(us, &target)),
            None => lock(&self.groups)
                .get(&message.conversation_id)
                .is_some_and(|group| {
                    group
                        .last_addressed
                        .iter()
                        .any(|name| same_name(name, &self.persona))
                }),
        }
    }

    /// The group reply gate: `None` when the message is for another bot, which
    /// is then remembered as context. A DM always passes. Also takes a slash
    /// line that turned out not to be a command.
    pub fn turn(&self, mut admitted: Admitted) -> Option<Admitted> {
        let message = &admitted.message;
        if !is_group(message) {
            return Some(admitted);
        }
        let caption = message.caption.as_deref().unwrap_or("");
        let words = format!("{} {caption}", message.text);
        let from = match &message.from_username {
            Some(name) if js::truthy(Some(name)) => format!("@{}", js::to_string(Some(name))),
            _ => message.sender_id.clone(),
        };
        let line = [&message.text, caption]
            .iter()
            .map(|text| js::trim(text))
            .find(|text| !text.is_empty())
            .map(str::to_owned)
            .or_else(|| message.voice.as_ref().map(|_| "[voice message]".into()))
            .or_else(|| message.attachment.as_ref().map(|a| format!("[{}]", a.kind)))
            .unwrap_or_default();

        let mut groups = lock(&self.groups);
        let group = groups.entry(message.conversation_id.clone()).or_default();
        let matched = match_persona_names(&words, &self.names);
        let (ours, addressed) = decide_group_reply(&self.persona, &matched, &group.last_addressed);
        group.last_addressed = addressed;
        if !ours {
            group.seen.record_quiet(from, line, None, &[]);
            drop(groups);
            self.info(
                "group message not for this bot — staying quiet",
                &message.conversation_id,
                &message.sender_id,
            );
            return None;
        }
        let context = group.seen.take_context();
        group.seen.record_replied(from, line);
        drop(groups);
        admitted.context = context;
        Some(admitted)
    }

    /// A reaction wakes a turn that writes memory, so only the owner's counts.
    pub fn reaction(&self, reaction: telegram_parse::ChannelReaction) -> Option<ChannelReaction> {
        if self.principal(&reaction.sender_id) != Some(true) {
            self.info(
                "ignoring reaction from non-principal",
                &reaction.conversation_id,
                &reaction.sender_id,
            );
            return None;
        }
        Some(ChannelReaction {
            conversation_id: reaction.conversation_id,
            sender_id: reaction.sender_id,
            from_username: reaction.from_username,
            target_message_id: reaction.target_message_id,
            emoji: reaction.emoji,
            action: if reaction.action == "removed" {
                ReactionAction::Removed
            } else {
                ReactionAction::Added
            },
        })
    }

    /// Hold notices since the last call, as `(chat, line)` for each group the
    /// owner was active in lately (#768). A group learns the count, not what
    /// was held.
    pub fn hold_notices(&self) -> Vec<(String, String)> {
        lock(&self.hold)
            .due(None)
            .into_iter()
            .map(|(chat, notices)| (chat, group_hold_line(hold_count(&notices))))
            .collect()
    }

    pub fn is_open(&self) -> bool {
        self.allowed.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: i64 = 42;

    fn admission(dir: &Path) -> Admission {
        let account = json!({
            "allowedUserIds": [OWNER, 43],
            "groupPersonaNames": ["Kai", "Lena"],
        });
        Admission::new("kai", &account, Some("helper_bot".into()), dir)
    }

    fn from(sender: i64, kind: &str, body: Value) -> TelegramMessage {
        let mut message = body;
        message["from"] = json!({ "id": sender, "username": "ann" });
        message["chat"] = json!({ "id": 8, "type": kind });
        let update = [json!({ "update_id": 1, "message": message })];
        telegram_parse::parse_get_updates_result(&update, 0.0)
            .updates
            .remove(0)
    }

    fn group(text: &str) -> TelegramMessage {
        from(OWNER, "group", json!({ "text": text }))
    }

    fn turn(route: Option<Route>) -> Admitted {
        match route {
            Some(Route::Turn(turn)) => turn,
            other => panic!("not a turn: {other:?}"),
        }
    }

    #[test]
    fn strangers_are_ignored_and_an_open_bot_grants_no_authority() {
        let dir = tempfile::tempdir().unwrap();
        let hello = |sender| from(sender, "private", json!({ "text": "hi" }));
        let listed = admission(dir.path());
        assert!(listed.message(hello(7)).is_none());
        assert!(turn(listed.message(hello(OWNER))).trusted);
        let open = Admission::new("kai", &json!({}), None, dir.path());
        assert!(!turn(open.message(hello(7))).trusted);
    }

    #[test]
    fn a_group_message_wakes_the_named_bot_and_then_stays_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let bot = admission(dir.path());
        assert!(bot.message(group("morning")).is_none());
        assert!(bot.message(group("lena, status?")).is_none());
        assert!(bot
            .message(from(
                OWNER,
                "group",
                json!({ "voice": { "file_id": "v", "duration": 1 } })
            ))
            .is_none());
        let first = turn(bot.message(group("kai, your turn")));
        let context = first.context.unwrap();
        let lines = ["@ann: morning", "@ann: lena, status?", "voice message"];
        assert!(lines.iter().all(|line| context.contains(line)), "{context}");
        // Nothing missed since, so nothing to repeat.
        assert!(turn(bot.message(group("and now?"))).context.is_none());
        assert!(bot.message(group("thanks lena")).is_none());
    }

    #[test]
    fn a_username_the_other_bots_cannot_see_does_not_route() {
        let dir = tempfile::tempdir().unwrap();
        let bot = admission(dir.path());
        assert!(bot.message(group("@helper_bot hello")).is_none());
    }

    #[test]
    fn a_group_command_acts_on_one_bot_only() {
        let dir = tempfile::tempdir().unwrap();
        let bot = admission(dir.path());
        assert!(bot.message(group("/reset")).is_none());
        assert!(bot.message(group("/reset@lena_bot")).is_none());
        let ours = |text| matches!(bot.message(group(text)), Some(Route::Command(_)));
        assert!(ours("/reset@Helper_Bot"));
        turn(bot.message(group("kai?")));
        assert!(ours("/reset"));
        let dm = from(OWNER, "private", json!({ "text": "/reset" }));
        assert!(matches!(bot.message(dm), Some(Route::Command(_))));
    }

    #[test]
    fn only_the_owner_s_reactions_count() {
        let dir = tempfile::tempdir().unwrap();
        let reaction = |sender: &str| telegram_parse::ChannelReaction {
            conversation_id: "8".into(),
            sender_id: sender.into(),
            from_username: None,
            target_message_id: "1".into(),
            emoji: "👍".into(),
            action: "removed",
        };
        let bot = admission(dir.path());
        assert!(bot.reaction(reaction("7")).is_none());
        let ours = bot.reaction(reaction("42")).unwrap();
        assert_eq!(ours.action, ReactionAction::Removed);
        let open = Admission::new("kai", &json!({}), None, dir.path());
        assert!(open.reaction(reaction("42")).is_none());
    }

    #[test]
    fn a_hold_is_counted_in_the_owner_s_groups_only() {
        let dir = tempfile::tempdir().unwrap();
        let hold = || {
            let at = js::now_ms() as i64;
            let dir = dir.path().to_str();
            crate::turn::hold_relay::publish_hold_notice(dir, "judge", 2, "secret", at);
        };
        let bot = admission(dir.path());
        bot.message(from(OWNER, "private", json!({ "text": "hi" })));
        std::thread::sleep(std::time::Duration::from_millis(5));
        hold();
        assert!(bot.hold_notices().is_empty());
        bot.message(group("morning"));
        std::thread::sleep(std::time::Duration::from_millis(5));
        hold();
        let line = "🔒 I held 2 actions. Details in my DM.".to_owned();
        assert_eq!(bot.hold_notices(), [("8".to_owned(), line)]);
        assert!(bot.hold_notices().is_empty());
    }
}
