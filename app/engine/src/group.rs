//! `phantombot group` (src/cli/group.ts, R7): ask the principal's PhantomChat
//! app to change the group or session this turn is in (`add`, `remove`,
//! `rename`), or `post` one plain message there. Protocol and rules:
//! channels/phantomchat/group_requests.rs.
//!
//! A member change the app made is announced in the group by this phantom, so
//! every member sees who did it. Trusted tier only, like `phantombot device`.

use std::collections::BTreeMap;
use std::io::Write;

use serde::Serialize;

use crate::channels::phantomchat::control_link::{self, Identity};
use crate::channels::phantomchat::group_control::load_membership;
use crate::channels::phantomchat::group_requests::{
    self, build_request, GroupAction, GroupRequestResult, DEFAULT_ANSWER_MS,
};
use crate::channels::phantomchat::one_shot::send_group_message;
use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::config::Config;
use crate::device::EXIT_UNAVAILABLE;
use crate::version;

pub struct GroupInput<'a> {
    pub action: GroupAction,
    /// add/remove: a name, npub or hex pubkey.
    pub member: Option<&'a str>,
    /// rename: the new title.
    pub title: Option<&'a str>,
    /// rename: the principal asked for it here (overrides their title lock).
    pub asked: bool,
    /// PhantomChat group id; default from PHANTOMBOT_CONVERSATION.
    pub group: Option<&'a str>,
    pub persona: Option<&'a str>,
    /// Seconds to wait for the app's answer.
    pub wait_s: Option<f64>,
    pub json: bool,
    pub env: &'a BTreeMap<String, String>,
    /// `None` loads the host config.
    pub config: Option<&'a Config>,
}

const NO_GROUP: &str = "not in a PhantomChat group or session (pass --group <id>)";

fn host_config(given: Option<&Config>) -> Result<Config, String> {
    match given {
        Some(config) => Ok(config.clone()),
        None => crate::config::load(None).map_err(|e| e.to_string()),
    }
}

/// How a member is named in the group notice: the name used, else a short npub.
fn member_label(reference: &str, hex: Option<&str>) -> String {
    let r = group_requests::member_ref(reference);
    let is_key = (r.len() == 64 && r.bytes().all(|b| b.is_ascii_hexdigit()))
        || r.to_lowercase().starts_with("npub1");
    let cut = |s: &str, n| crate::audio::utf16_prefix(s, n);
    match hex.filter(|h| !h.is_empty()) {
        _ if !is_key && !r.is_empty() => cut(r, 64),
        Some(hex) => format!("{}…", cut(&control_link::npub(hex), 16)),
        None => cut(r, 16),
    }
}

/// The result and, for a change the app made, whether the group was told.
#[derive(Serialize)]
struct Answer {
    #[serde(flatten)]
    result: GroupRequestResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    announced: Option<bool>,
}

fn request(input: &GroupInput<'_>, err: &mut dyn Write) -> Result<Answer, String> {
    if let Some(why) = control_link::untrusted_reason(input.env) {
        return Err(format!(
            "refused: {why}; group changes are for trusted turns only"
        ));
    }
    let conversation = input.env.get("PHANTOMBOT_CONVERSATION").map(String::as_str);
    // An id or a conversation key: a background run only has the key. A bad one
    // is refused, never replaced by the turn's own group.
    let group_id = match input.group.filter(|g| !g.is_empty()) {
        Some(group) => crate::tasks::tick_entry::group_id(group)
            .ok_or_else(|| format!("{group}: not a PhantomChat group"))?,
        None => control_link::group_id_for_conversation(conversation).ok_or(NO_GROUP)?,
    };
    let request = build_request(
        group_id,
        input.action,
        input.member,
        input.title,
        input.asked,
    )?;
    let config = host_config(input.config)?;
    let persona = control_link::persona_name(input.persona, input.env, &config);
    let identity = Identity::load(&config, &persona)?;
    // `Math.round(waitS * 1000)`.
    let wait = control_link::timer(
        input
            .wait_s
            .map_or(DEFAULT_ANSWER_MS, |s| (s * 1000.0 + 0.5).floor()),
    );
    control_link::block_on(async {
        let result = group_requests::send_group_request(identity.clone(), &request, wait).await?;
        let verb = match result.message.as_str() {
            "added" if result.status == "ok" => "Added",
            "removed" if result.status == "ok" => "Removed",
            _ => {
                return Ok(Answer {
                    result,
                    announced: None,
                })
            }
        };
        // No "@": a notice is not a handoff and must wake nobody.
        let mut announced = false;
        let members = result.members.as_deref().unwrap_or_default();
        if let Some(target) = request.target.as_deref().filter(|_| !members.is_empty()) {
            let who = member_label(target, result.target.as_deref());
            let way = if verb == "Added" { "to" } else { "from" };
            let text =
                format!("{verb} {who} {way} this group (as a phantom, through the admin's app).");
            match send_group_message(&identity.keys, &identity.relays, group_id, members, &text)
                .await
            {
                Ok(()) => announced = true,
                Err(e) => {
                    let _ = writeln!(err, "change made, but the group notice was not sent: {e}");
                }
            }
        }
        Ok(Answer {
            result,
            announced: Some(announced),
        })
    })?
}

pub fn run_group(input: &GroupInput<'_>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let answer = match request(input, err) {
        Ok(answer) => answer,
        Err(e) => {
            let _ = writeln!(err, "{e}");
            return 1;
        }
    };
    let result = &answer.result;
    let _ = if input.json {
        let text = serde_json::to_string(&answer).expect("strings serialize");
        writeln!(out, "{text}")
    } else {
        let mut text = result.status.to_string();
        if !result.message.is_empty() {
            text += &format!(": {}", result.message);
        }
        if let Some(name) = result.name.as_deref().filter(|n| !n.is_empty()) {
            text += &format!("\ntitle: {name}");
        }
        if let Some(members) = &result.members {
            text += &format!("\nmembers: {}", members.len());
        }
        if answer.announced == Some(true) {
            text += "\nthe group was told";
        }
        writeln!(out, "{text}")
    };
    match result.status {
        "ok" => 0,
        "timeout" => EXIT_UNAVAILABLE,
        _ => 1,
    }
}

pub struct GroupPostInput<'a> {
    /// The exact text to publish in the group.
    pub message: &'a str,
    /// Group id or conversation key (default PHANTOMBOT_CONVERSATION).
    pub group: Option<&'a str>,
    pub persona: Option<&'a str>,
    pub env: &'a BTreeMap<String, String>,
    /// `None` loads the host config.
    pub config: Option<&'a Config>,
}

/// `postGroupMessage`: the conversation posted to and its member count.
fn post(
    config: &Config,
    persona: &str,
    group: &str,
    text: &str,
) -> Result<(String, usize), String> {
    let dir = config.personas_dir.join(persona);
    let (keys, relays) =
        control_link::load_channel(&dir).ok_or_else(|| control_link::no_channel(persona))?;
    let id = crate::tasks::tick_entry::group_id(group)
        .ok_or_else(|| format!("{group}: not a PhantomChat group"))?;
    // An unreadable state file starts empty, as in TypeScript's store.
    let state = load_membership(&dir, id).ok().flatten().unwrap_or_default();
    if state.left {
        return Err(format!("{group}: this phantom was removed from the group"));
    }
    let members = state.live_members();
    if members.is_empty() {
        return Err(format!(
            "{group}: no member list for this group (no turn taken there yet)"
        ));
    }
    crate::channels::phantomchat::own_handoffs::note(&dir, id, text);
    control_link::block_on(send_group_message(&keys, &relays, id, members, text))??;
    Ok((format!("phantomchat:group:{id}"), members.len()))
}

/// `phantombot group post "<text>"`: the message a group-bound task posts on
/// each fire, available by hand.
pub fn run_group_post(input: &GroupPostInput<'_>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut fail = |message: String, code: i32| {
        let _ = writeln!(err, "{message}");
        code
    };
    if let Some(why) = control_link::untrusted_reason(input.env) {
        return fail(
            format!("refused: {why}; posting into a group is for trusted turns only"),
            1,
        );
    }
    if crate::js::trim(input.message).is_empty() {
        return fail("nothing to post — pass a message".into(), 2);
    }
    let group = input
        .group
        .or(input.env.get("PHANTOMBOT_CONVERSATION").map(String::as_str))
        .filter(|g| !g.is_empty());
    let Some(group) = group else {
        return fail(NO_GROUP.into(), 1);
    };
    let config = match host_config(input.config) {
        Ok(config) => config,
        Err(e) => return fail(e, 1),
    };
    let persona = control_link::persona_name(input.persona, input.env, &config);
    match post(&config, &persona, group, input.message) {
        Ok((conversation, members)) => {
            let _ = writeln!(out, "posted in {conversation} ({members} members)");
            0
        }
        Err(e) => fail(format!("post failed: {e}"), 1),
    }
}

fn change(a: &Parsed, action: GroupAction) -> i32 {
    let env = std::env::vars().collect();
    let (member, title) = (a.text("member"), a.text("title"));
    let (group, persona) = (a.text("group"), a.text("persona"));
    run_group(
        &GroupInput {
            action,
            member: member.as_deref(),
            title: title.as_deref(),
            asked: a.truthy("asked"),
            group: group.as_deref(),
            persona: persona.as_deref(),
            wait_s: a.text("wait").map(|text| crate::mcp::js_number(&text)),
            json: a.truthy("json"),
            env: &env,
            config: None,
        },
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
}

fn add_run(a: &Parsed) -> i32 {
    change(a, GroupAction::AddMember)
}

fn remove_run(a: &Parsed) -> i32 {
    change(a, GroupAction::RemoveMember)
}

fn rename_run(a: &Parsed) -> i32 {
    change(a, GroupAction::Rename)
}

fn post_run(a: &Parsed) -> i32 {
    let env = std::env::vars().collect();
    let (group, persona) = (a.text("group"), a.text("persona"));
    run_group_post(
        &GroupPostInput {
            message: &a.text("message").unwrap_or_default(),
            group: group.as_deref(),
            persona: persona.as_deref(),
            env: &env,
            config: None,
        },
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
}

const PERSONA_DESC: &str = "Persona (default PHANTOMBOT_PERSONA, then the default persona).";

const MEMBER_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "member",
        kind: ArgKind::Positional,
        required: true,
        description: "Phantom contact name, npub or hex.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "group",
        kind: ArgKind::String,
        required: false,
        description: "PhantomChat group id (default: from PHANTOMBOT_CONVERSATION).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "wait",
        kind: ArgKind::String,
        required: false,
        description: "Seconds to wait for the app's answer (default 20).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: PERSONA_DESC,
        default: None,
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "Print the app's answer as JSON.",
        default: None,
        alias: None,
    },
];

const RENAME_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "title",
        kind: ArgKind::Positional,
        required: true,
        description: "The new title (short).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "group",
        kind: ArgKind::String,
        required: false,
        description: "PhantomChat group id (default: from PHANTOMBOT_CONVERSATION).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "wait",
        kind: ArgKind::String,
        required: false,
        description: "Seconds to wait for the app's answer (default 20).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: PERSONA_DESC,
        default: None,
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "Print the app's answer as JSON.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "asked",
        kind: ArgKind::Boolean,
        required: false,
        description:
            "Your principal asked for this rename here: renames a group, or a session a person titled.",
        default: None,
        alias: None,
    },
];

const POST_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "message",
        kind: ArgKind::Positional,
        required: true,
        description: "The exact text to post.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "group",
        kind: ArgKind::String,
        required: false,
        description: "Group id or conversation key (default: this turn's PhantomChat group).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: PERSONA_DESC,
        default: None,
        alias: None,
    },
];

const ADD: CommandDef = CommandDef {
    name: "add",
    description: "Add a phantom to this group (never a person). Exit 3 = app offline.",
    args: MEMBER_ARGS,
    subcommands: &[],
    run: Some(add_run),
};

const REMOVE: CommandDef = CommandDef {
    name: "remove",
    description: "Remove a phantom from this group, yourself included (never a person).",
    args: MEMBER_ARGS,
    subcommands: &[],
    run: Some(remove_run),
};

const RENAME: CommandDef = CommandDef {
    name: "rename",
    description:
        "Retitle this session (never once a person chose its title); with --asked, the group or session your principal asked you to rename.",
    args: RENAME_ARGS,
    subcommands: &[],
    run: Some(rename_run),
};

const POST: CommandDef = CommandDef {
    name: "post",
    description:
        "Post one plain message into the group as this phantom, from outside a turn (what a group-bound task posts on each fire). Trusted turns only. An @name in it wakes that phantom, as in any reply.",
    args: POST_ARGS,
    subcommands: &[],
    run: Some(post_run),
};

const GROUP_SUBCOMMANDS: &[CommandDef] = &[ADD, REMOVE, RENAME, POST];

pub(crate) const GROUP: CommandDef = CommandDef {
    name: "group",
    description:
        "Post into a PhantomChat group, or ask your principal's app to add or remove a phantom or rename this session.",
    args: &[],
    subcommands: GROUP_SUBCOMMANDS,
    run: None,
};

/// `group` (the command name, then its arguments). Always answered natively.
pub fn run(args: &[String]) -> Option<i32> {
    Some(cli::run_command(
        &GROUP,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::phantomchat::control_link::fake::{env, tagged, FakeApp, Reply};
    use crate::channels::phantomchat::group_requests::{GROUP_REQUEST_TAG, GROUP_REQUEST_TYPE};
    use nostr::Keys;
    use serde_json::{json, Value};

    fn gid() -> String {
        "ab".repeat(48)
    }

    /// The app's answer to one request, signed by `from`.
    fn answer(from: &Keys, request: &Value, mut body: Value) -> Reply {
        body["type"] = json!(GROUP_REQUEST_TYPE);
        body["t"] = json!("result");
        body["requestId"] = request["requestId"].clone();
        (from.clone(), tagged(GROUP_REQUEST_TAG), body.to_string(), 0)
    }

    /// An app answering every group request with `reply(request)`.
    fn app(reply: impl Fn(&Keys, &Value) -> Option<Value> + Send + Sync + 'static) -> FakeApp {
        FakeApp::start(true, move |owner, rumor| {
            let request: Value = serde_json::from_str(&rumor.content).unwrap();
            if request["type"] != GROUP_REQUEST_TYPE {
                return vec![];
            }
            reply(owner, &request)
                .map(|body| answer(owner, &request, body))
                .into_iter()
                .collect()
        })
    }

    struct Run {
        code: i32,
        out: String,
        err: String,
    }

    fn collect(run: impl FnOnce(&mut dyn Write, &mut dyn Write) -> i32) -> Run {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&mut out, &mut err);
        Run {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }

    fn change_in(
        app: &FakeApp,
        vars: &[(&str, &str)],
        action: GroupAction,
        value: &str,
        asked: bool,
        json: bool,
    ) -> Run {
        let (config, env) = (app.config(), env(vars));
        let input = GroupInput {
            action,
            member: Some(value),
            title: Some(value),
            asked,
            group: None,
            persona: None,
            wait_s: Some(1.0),
            json,
            env: &env,
            config: Some(&config),
        };
        collect(|out, err| run_group(&input, out, err))
    }

    fn change(app: &FakeApp, action: GroupAction, value: &str) -> Run {
        let conversation = format!("phantomchat:group:{}", gid());
        let vars = [
            ("PHANTOMBOT_CONVERSATION", conversation.as_str()),
            ("PHANTOMBOT_TURN_ID", "t1"),
            ("PHANTOMBOT_TRUSTED", "1"),
        ];
        change_in(app, &vars, action, value, false, false)
    }

    #[test]
    fn add_asks_the_app_and_tells_the_group_without_an_at() {
        let kai = Keys::generate().public_key().to_hex();
        let target = kai.clone();
        let app = app(move |owner, _| {
            let members = [owner.public_key().to_hex(), target.clone()];
            Some(json!({"status":"ok","message":"added","target":target,"members":members}))
        });
        let run = change(&app, GroupAction::AddMember, "@Kai");
        assert_eq!((run.code, run.err.as_str()), (0, ""));
        assert_eq!(run.out, "ok: added\nmembers: 2\nthe group was told\n");
        let received = app.received();
        let (tags, body) = &received[0];
        assert_eq!(body["action"], "add_member");
        assert_eq!(body["target"], "Kai");
        assert_eq!(body["groupId"], gid());
        assert!(tagged(GROUP_REQUEST_TAG).iter().all(|t| tags.contains(t)));
        assert!(!tags.iter().any(|t| t[0] == "group"));
        let (tags, notice) = &received[1];
        assert!(tags.contains(&vec!["group".to_string(), gid()]));
        assert_eq!(
            notice["content"],
            "Added Kai to this group (as a phantom, through the admin's app)."
        );
        assert_eq!(app.published(), 4, "the request, two members, ourselves");
    }

    #[test]
    fn a_background_run_adds_a_teammate_to_its_session() {
        let app = app(|owner, _| {
            let members = [owner.public_key().to_hex()];
            Some(json!({"status":"ok","message":"already a member","members":members}))
        });
        let config = app.config();
        let env: BTreeMap<String, String> = [
            ("PHANTOMBOT_CONVERSATION", "tick:7"),
            ("PHANTOMBOT_TURN_ID", "t1"),
            ("PHANTOMBOT_TRUSTED", "1"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        let key = format!("phantomchat:group:{}", gid());
        let input = GroupInput {
            action: GroupAction::AddMember,
            member: Some("Kai"),
            title: None,
            asked: false,
            group: Some(&key),
            persona: None,
            wait_s: Some(1.0),
            json: false,
            env: &env,
            config: Some(&config),
        };
        let run = collect(|out, err| run_group(&input, out, err));
        assert_eq!((run.code, run.err.as_str()), (0, ""));
        assert_eq!(app.received()[0].1["groupId"], gid());
        // From a live turn, a bad group must not become that turn's group.
        let live = format!("phantomchat:group:{}", gid());
        let mut env = env.clone();
        env.insert("PHANTOMBOT_CONVERSATION".into(), live);
        for bad in ["phantomchat:group:", "session:abc", " "] {
            let input = GroupInput {
                group: Some(bad),
                env: &env,
                ..input
            };
            let run = collect(|out, err| run_group(&input, out, err));
            assert_eq!(run.code, 1);
            assert!(run.err.contains("not a PhantomChat group"), "{}", run.err);
        }
        assert_eq!(app.received().len(), 1, "a bad group asks the app nothing");
    }

    #[test]
    fn a_refusal_and_a_no_op_announce_nothing() {
        let refused = app(|_, _| Some(json!({"status":"refused","message":"never a person"})));
        let run = change(&refused, GroupAction::AddMember, "Corinne");
        assert_eq!(
            (run.code, run.out.as_str()),
            (1, "refused: never a person\n")
        );
        assert_eq!(refused.published(), 1);

        let no_op = app(|owner, _| {
            let members = [owner.public_key().to_hex()];
            Some(json!({"status":"ok","message":"already a member","members":members}))
        });
        let run = change(&no_op, GroupAction::AddMember, "Kai");
        assert_eq!(run.code, 0);
        assert_eq!(run.out, "ok: already a member\nmembers: 1\n");
        assert_eq!(no_op.published(), 1);
    }

    #[test]
    fn rename_sends_the_cleaned_title_and_asked_only_when_given() {
        let app = app(|_, request| {
            Some(json!({"status":"ok","message":"renamed","name":request["name"]}))
        });
        let run = change(&app, GroupAction::Rename, "Deye\nbattery review");
        assert_eq!(run.out, "ok: renamed\ntitle: Deye battery review\n");
        let conversation = format!("phantomchat:group:{}", gid());
        let vars = [
            ("PHANTOMBOT_CONVERSATION", conversation.as_str()),
            ("PHANTOMBOT_TRUSTED", "1"),
        ];
        let run = change_in(&app, &vars, GroupAction::Rename, "Q4 VAT", true, true);
        let owner = app.owner.public_key().to_hex();
        assert_eq!(
            run.out,
            format!(
                "{{\"status\":\"ok\",\"message\":\"renamed\",\"name\":\"Q4 VAT\",\"answeredBy\":\"{owner}\"}}\n"
            )
        );
        let asked: Vec<Value> = app
            .received()
            .iter()
            .map(|r| r.1["asked"].clone())
            .collect();
        assert_eq!(asked, [Value::Null, json!(true)]);
    }

    #[test]
    fn silence_and_a_strangers_answer_are_an_offline_app() {
        let stranger = Keys::generate();
        let app = FakeApp::start(true, move |_, rumor| {
            let request = serde_json::from_str(&rumor.content).unwrap();
            vec![answer(
                &stranger,
                &request,
                json!({"status":"ok","message":"added"}),
            )]
        });
        let run = change(&app, GroupAction::RemoveMember, "Kai");
        assert_eq!(run.code, EXIT_UNAVAILABLE);
        assert!(run
            .out
            .starts_with("timeout: no answer from the principal's app"));
    }

    #[test]
    fn refused_outside_a_trusted_turn_and_outside_a_group() {
        let app = app(|_, _| None);
        let group = [("PHANTOMBOT_CONVERSATION", "phantomchat:group:abcd")];
        let run = change_in(&app, &group, GroupAction::AddMember, "Kai", false, false);
        assert!(run.code == 1 && run.err.contains("group changes are for trusted turns only"));
        let dm = [
            ("PHANTOMBOT_CONVERSATION", "phantomchat:abc"),
            ("PHANTOMBOT_TRUSTED", "1"),
        ];
        let run = change_in(&app, &dm, GroupAction::Rename, "x", false, false);
        assert_eq!((run.code, run.err), (1, format!("{NO_GROUP}\n")));
        assert_eq!(app.published(), 0);
    }

    #[test]
    fn the_notice_names_a_member_by_name_or_short_npub() {
        let hex = Keys::generate().public_key().to_hex();
        let npub = control_link::npub(&hex);
        assert_eq!(member_label(" @Kai ", Some(&hex)), "Kai");
        assert_eq!(member_label(&npub, Some(&hex)), format!("{}…", &npub[..16]));
        assert_eq!(member_label(&hex, None), &hex[..16]);
    }

    fn post_as(app: &FakeApp, vars: &[(&str, &str)], group: Option<&str>, message: &str) -> Run {
        let (config, env) = (app.config(), env(vars));
        let input = GroupPostInput {
            message,
            group,
            persona: None,
            env: &env,
            config: Some(&config),
        };
        collect(|out, err| run_group_post(&input, out, err))
    }

    #[test]
    fn post_sends_one_plain_message_to_the_current_roster() {
        let app = app(|_, _| None);
        let (owner, own) = (app.owner.public_key(), app.persona.public_key());
        let state = json!({
            "group:room": {"roster": [owner.to_hex(), own.to_hex()]},
            "group:gone": {"left": true, "seen": [owner.to_hex()]},
        });
        let file = app.dir.path().join("ana/phantomchat-groups.json");
        std::fs::write(file, state.to_string()).unwrap();

        let run = post_as(&app, &[], Some("room"), "Nightly is green");
        assert_eq!((run.code, run.err.as_str()), (0, ""));
        assert_eq!(run.out, "posted in phantomchat:group:room (2 members)\n");
        let received = app.received();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].1["content"], "Nightly is green");
        assert_eq!(received[0].1["type"], "text");
        assert_eq!(app.published(), 2, "the owner and our own copy");
        // The listener counts a handoff from here, not from our own copy.
        let run = post_as(&app, &[], Some("room"), "@Lena review");
        assert_eq!(run.code, 0);
        let ana = app.dir.path().join("ana");
        let noted = crate::channels::phantomchat::own_handoffs::pending(&ana, "room");
        assert_eq!(noted.len(), 1);
        assert_eq!(noted[0].text, "@Lena review");

        for (group, why) in [
            ("gone", "gone: this phantom was removed from the group"),
            (
                "phantomchat:group:new",
                "phantomchat:group:new: no member list for this group (no turn taken there yet)",
            ),
            ("telegram:1", "telegram:1: not a PhantomChat group"),
        ] {
            let run = post_as(&app, &[], Some(group), "x");
            assert_eq!((run.code, run.err), (1, format!("post failed: {why}\n")));
        }
        assert_eq!(app.published(), 4);
    }

    #[test]
    fn post_needs_a_message_a_group_and_a_trusted_turn() {
        let app = app(|_, _| None);
        assert_eq!(post_as(&app, &[], Some("room"), "  ").code, 2);
        assert_eq!(post_as(&app, &[], None, "x").err, format!("{NO_GROUP}\n"));
        let turn = [("PHANTOMBOT_TURN_ID", "t1")];
        let run = post_as(&app, &turn, Some("room"), "x");
        assert!(run.code == 1 && run.err.starts_with("refused: this is not a trusted turn"));
    }

    #[test]
    fn group_has_add_remove_rename_and_post() {
        assert_eq!(GROUP.name, "group");
        let names: Vec<&str> = GROUP.subcommands.iter().map(|c| c.name).collect();
        assert_eq!(names, vec!["add", "remove", "rename", "post"]);
    }

    #[test]
    fn member_commands_take_a_required_member_and_rename_takes_asked() {
        for cmd in [&ADD, &REMOVE] {
            assert_eq!(cmd.args[0].name, "member");
            assert_eq!(cmd.args[0].kind, ArgKind::Positional);
            assert!(cmd.args[0].required);
            assert_eq!(cmd.args.len(), 5);
        }
        assert_eq!(RENAME.args[0].name, "title");
        assert!(RENAME.args[0].required);
        assert_eq!(RENAME.args.len(), 6);
        assert_eq!(RENAME.args[5].name, "asked");
        assert_eq!(RENAME.args[5].kind, ArgKind::Boolean);
    }

    #[test]
    fn post_takes_the_message_positional_and_no_wait_or_json() {
        let names: Vec<&str> = POST.args.iter().map(|a| a.name).collect();
        assert_eq!(names, vec!["message", "group", "persona"]);
        assert!(POST.args[0].required);
        assert_eq!(POST.args[0].kind, ArgKind::Positional);
    }
}
