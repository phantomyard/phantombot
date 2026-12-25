//! The Channels flow (`src/tui/channelsFlow.ts`).
//!
//! `phantombot telegram` and `phantombot phantomchat` ask the same questions
//! with @clack, which meant the Channels row left the app: no header, no
//! footer, no `esc`. This module keeps the CLI's write path (`applyTelegramConfig`,
//! `telegramGetMe`, `resolvePersonaWriteTarget`) and replaces only the asking,
//! so the two cannot drift apart.
//!
//! Every question is injected, so cancelling is a real answer at every step:
//! `None` from any question leaves the config untouched.

use crate::cli::js_number_string;
use crate::js;
use crate::persona::decode_npub_to_hex;

use super::app_settings::channels_failed;

const APP_URL: &str = "https://chat.phantomyard.ai";

// ---------------------------------------------------------------------------
// Questions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceOption {
    pub value: String,
    pub label: String,
    pub hint: Option<String>,
}

impl ChoiceOption {
    pub fn new(value: &str, label: &str, hint: Option<&str>) -> Self {
        ChoiceOption {
            value: value.to_string(),
            label: label.to_string(),
            hint: hint.map(str::to_string),
        }
    }
}

/// The Choose screen's input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChooseInput {
    pub title: String,
    pub description: Option<String>,
    pub initial: Option<String>,
    pub options: Vec<ChoiceOption>,
}

/// The Ask screen's input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueInput {
    pub title: String,
    pub hint: Option<String>,
    pub masked: bool,
    pub initial: Option<String>,
    /// When true an empty box IS an answer — resolves `""` (the npub prompt's
    /// trust-on-first-use). Off by default: for a token `""` erases nothing
    /// but proves nothing either.
    pub allow_empty: bool,
}

/// The Confirm screen's consequence panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consequence {
    pub summary: String,
    pub detail: String,
    pub long_running: bool,
    pub restarts: bool,
}

/// The Confirm screen's input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmInput {
    pub title: String,
    pub consequence: Consequence,
    pub danger: bool,
}

/// The questions the flow needs: the Choose screen, the Ask screen and the
/// Confirm screen.
pub trait ChannelsQuestions {
    /// `q.choose` — `None` when the user backed out.
    fn choose(&mut self, input: ChooseInput) -> Option<String>;
    /// `q.value` — `None` when the user backed out.
    fn value(&mut self, input: ValueInput) -> Option<String>;
    /// `q.confirm` — `false` when the user backed out (esc).
    fn confirm(&mut self, input: ConfirmInput) -> bool;
}

// ---------------------------------------------------------------------------
// Deps
// ---------------------------------------------------------------------------

/// The Telegram block already live for this persona, if any.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelsExisting {
    pub token: String,
    pub allowed_user_ids: Vec<f64>,
}

/// `getMe`'s answer — proves the token before it is written.
#[derive(Debug, Clone, PartialEq)]
pub enum TokenCheck {
    Ok { username: String, id: f64 },
    Err { error: String },
}

pub trait ChannelsDeps {
    /// The error a save (or the identity read) parked: the flow itself cannot fail.
    fn take_error(&mut self) -> Option<String>;
    /// The Telegram block already live for this persona, if any.
    fn existing(&self) -> Option<&ChannelsExisting>;
    /// `getMe` — proves the token before it is written.
    fn validate_token(&mut self, token: &str) -> TokenCheck;
    /// Writes the config block. Same function the CLI calls.
    fn save(&mut self, token: &str, allowed_user_ids: &[f64]);
    /// Where the write lands — shown back so the user knows which file moved.
    fn target_path(&self) -> &str;
}

/// What the persona's phantomchat identity and allowlist look like now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhantomchatExisting {
    pub npub: String,
    pub allowed_npubs: Vec<String>,
}

pub trait PhantomchatDeps {
    /// The error a save (or the identity read) parked: the flow itself cannot fail.
    fn take_error(&mut self) -> Option<String>;
    /// Reads the persona's identity, MINTING one only if it has none. Adoption
    /// order matters and belongs to the CLI helper, not here: identity.json
    /// also derives the vault key, so generating a second nsec would orphan
    /// every secret already encrypted under the first.
    fn identity(&mut self) -> PhantomchatExisting;
    /// Writes the allowlist. Same function the CLI calls; returns the path it
    /// landed at.
    fn save(&mut self, allowed_npubs: &[String]) -> String;
}

// ---------------------------------------------------------------------------
// Parsing helpers (`parseAllowedUserIds`, `parseAllowedNpubs`)
// ---------------------------------------------------------------------------

/// `raw.split(/[,\s]+/)` with ECMAScript `\s`, empties dropped.
fn split_list(raw: &str) -> Vec<&str> {
    raw.split(|c: char| c == ',' || js::is_space(c))
        .map(js::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

/// `Number(raw)` as the ECMAScript engine evaluates it: trimmed whitespace,
/// decimal or `0x`/`0b`/`0o` radix prefixes (unsigned only), `±Infinity`,
/// NaN otherwise.
fn js_number_str(s: &str) -> f64 {
    let t = js::trim(s);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefix, radix) in [
        ("0x", 16u32),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ] {
        if let Some(rest) = t.strip_prefix(prefix) {
            if rest.is_empty() || !rest.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return u128::from_str_radix(rest, radix)
                .map(|n| n as f64)
                .unwrap_or(f64::NAN);
        }
    }
    // A whole-string decimal parse, like JS (no trailing junk, no hex floats).
    if t.chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
    {
        t.parse::<f64>().ok().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    }
}

/// `parseAllowedUserIds`: comma/whitespace separated, keeping only positive
/// integers (JS `Number.isInteger(n) && n > 0`).
pub fn parse_allowed_user_ids(raw: &str) -> Vec<f64> {
    split_list(raw)
        .into_iter()
        .map(js_number_str)
        .filter(|n| n.is_finite() && n.fract() == 0.0 && *n > 0.0)
        .collect()
}

/// `parseAllowedNpubs`: comma/whitespace separated, keeping only entries that
/// decode to a valid pubkey. Returns the cleaned npub strings (not the hex) so
/// the human-readable form is what lands in phantomchat.json.
pub fn parse_allowed_npubs(raw: &str) -> Vec<String> {
    split_list(raw)
        .into_iter()
        .filter(|s| decode_npub_to_hex(s).is_some())
        .map(str::to_string)
        .collect()
}

/// `TOKEN_RE = /^\d+:[A-Za-z0-9_-]{30,}$/` — a bot token is a typo until it
/// fits this shape.
fn is_bot_token(s: &str) -> bool {
    let Some((digits, rest)) = s.split_once(':') else {
        return false;
    };
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && rest.len() >= 30
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

// ---------------------------------------------------------------------------
// The flows
// ---------------------------------------------------------------------------

/// PhantomChat (Nostr DMs) for one persona.
///
/// Only one question is ever asked — the allowlist — because everything else
/// (`the keypair, the relays`) is either already on disk or fetched from the
/// canonical relay list. An empty answer is not a cancel: it arms
/// trust-on-first-use, which is the documented way to pair a fresh phantom.
pub fn configure_phantomchat(
    persona: &str,
    q: &mut dyn ChannelsQuestions,
    deps: &mut dyn PhantomchatDeps,
) -> String {
    let existing = deps.identity();
    // The identity is read — and minted when absent — before anything is
    // asked. A key that cannot be read or created fails the row outright
    // (TS: `await deps.identity()` throws and the row's catch lands
    // `channels failed: …`), never asking for an npub it could not save
    // against. The parked error is reported the way `change_channels` reports
    // any other parked failure (`channels failed: <message>`).
    if let Some(error) = deps.take_error() {
        return channels_failed(&error);
    }
    let hint = format!(
        concat!(
            "To message '{persona}' you need the PhantomChat app on your device.\n\n",
            "1. Get PhantomChat: {url}\n",
            "   (open in a browser, or install the PWA / mobile app from there)\n",
            "2. Create your identity in the app, then copy YOUR npub\n",
            "   (Settings → Profile → \"Copy npub\"). It starts with 'npub1…'.\n",
            "3. Paste your npub below so '{persona}' can reach you.\n\n",
            "{persona} is {npub} — paste YOUR npub from the app; ",
            "empty arms trust-on-first-use."
        ),
        url = APP_URL,
        persona = persona,
        npub = existing.npub
    );
    let raw = q.value(ValueInput {
        title: "Paste YOUR npub from the PhantomChat app (starts with npub1…)".to_string(),
        hint: Some(hint),
        masked: false,
        initial: Some(existing.allowed_npubs.join(", ")),
        allow_empty: true,
    });
    let Some(raw) = raw else {
        return "phantomchat unchanged".to_string();
    };
    let allowed_npubs = parse_allowed_npubs(&raw);
    let saved_path = deps.save(&allowed_npubs);
    if allowed_npubs.is_empty() {
        format!("phantomchat saved to {saved_path} — trust-on-first-use armed")
    } else {
        format!("phantomchat saved to {saved_path}")
    }
}

/// Ask whether to touch a channel at all.
///
/// Both channels are OPTIONAL, and a phantom that already has one configured
/// must not be walked back through its setup to get past it. So each channel is
/// gated on an explicit choice whose default is to leave it alone.
pub fn offer_channel(q: &mut dyn ChannelsQuestions, title: &str, configured: Option<&str>) -> bool {
    let configured = configured.filter(|c| !c.is_empty());
    let answer = q.choose(ChooseInput {
        title: title.to_string(),
        description: None,
        initial: None,
        options: vec![
            match configured {
                Some(current) => ChoiceOption::new("skip", "Keep as it is", Some(current)),
                None => ChoiceOption::new("skip", "Skip", Some("optional — set it up later")),
            },
            ChoiceOption::new(
                "go",
                if configured.is_some() {
                    "Change it"
                } else {
                    "Set it up now"
                },
                None,
            ),
        ],
    });
    answer.as_deref() == Some("go")
}

pub fn configure_telegram(
    persona: &str,
    q: &mut dyn ChannelsQuestions,
    deps: &mut dyn ChannelsDeps,
) -> String {
    let existing = deps.existing().cloned();

    let mut token = existing
        .as_ref()
        .map(|e| e.token.clone())
        .filter(|t| !t.is_empty());
    let mut bot_username: Option<String> = None;
    if existing.is_some() {
        let action = q.choose(ChooseInput {
            title: format!("Telegram for {persona}"),
            description: None,
            initial: None,
            options: vec![
                ChoiceOption::new("users", "Allowed users", Some("keep the token")),
                ChoiceOption::new("replace", "Replace token", Some("and allowed users")),
            ],
        });
        let Some(action) = action else {
            return "channels unchanged".to_string();
        };
        if action == "replace" {
            token = None;
        }
    }

    if token.is_none() {
        // A malformed token is a TYPO, not a decision — re-ask until the shape
        // is right or the user backs out, the way the CLI's clack `validate`
        // does. A token that fails getMe still ends the flow: Telegram itself
        // refused it.
        let mut hint = concat!(
            "How to get a Telegram Bot Token:\n",
            "  1. Open Telegram and search for \"@BotFather\"\n",
            "  2. Send him: /newbot\n",
            "  3. Give it a name and a username (must end in 'bot')\n",
            "  4. Copy the HTTP API Token he gives you.\n\n",
            "How to find your User ID:\n",
            "  1. Search for \"@userinfobot\" in Telegram\n",
            "  2. Start the chat, it will reply with your ID (e.g. 123456789)."
        )
        .to_string();
        loop {
            let typed = q.value(ValueInput {
                title: "Paste the bot token from @BotFather (looks like 123456789:ABC…)"
                    .to_string(),
                hint: Some(hint.clone()),
                masked: true,
                initial: None,
                allow_empty: false,
            });
            let typed = match typed {
                Some(t) if !t.is_empty() => t,
                _ => return "channels unchanged".to_string(),
            };
            if !is_bot_token(&typed) {
                hint = format!(
                    concat!(
                        "That doesn't look like a bot token — it should read\n",
                        "NNNNNNNNN:AAAA... (digits, a colon, then 30+ letters/digits).\n\n{hint}"
                    ),
                    hint = hint
                );
                continue;
            }
            // A token is only accepted once Telegram itself has answered to
            // it: writing an unvalidated one leaves a persona that looks
            // configured and silently never receives a message.
            match deps.validate_token(&typed) {
                TokenCheck::Err { error } => {
                    return format!("channels unchanged — token rejected: {error}");
                }
                TokenCheck::Ok { username, .. } => {
                    token = Some(typed);
                    bot_username = Some(username);
                    break;
                }
            }
        }
    }

    let initial_ids = existing
        .as_ref()
        .map(|e| {
            e.allowed_user_ids
                .iter()
                .map(|n| js_number_string(*n))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let raw = q.value(ValueInput {
        title: "Paste your Telegram user ID from @userinfobot (e.g. 123456789) — comma-separate for more".to_string(),
        hint: Some("comma-separated; the first ID receives incident alerts".to_string()),
        masked: false,
        initial: Some(initial_ids),
        allow_empty: false,
    });
    let Some(raw) = raw else {
        return "channels unchanged".to_string();
    };
    let allowed_user_ids = parse_allowed_user_ids(&raw);

    if allowed_user_ids.is_empty() {
        let yes = q.confirm(ConfirmInput {
            title: "Answer anyone who messages this bot?".to_string(),
            consequence: Consequence {
                summary: "removes the allowlist".to_string(),
                detail: "With no allowed user IDs, every Telegram account that finds the bot is answered as a trusted principal.".to_string(),
                long_running: false,
                restarts: true,
            },
            danger: true,
        });
        if !yes {
            return "channels unchanged".to_string();
        }
    }

    let token = token.expect("the token prompt or the existing block filled it");
    deps.save(&token, &allowed_user_ids);
    let bot_suffix = bot_username
        .map(|u| format!(" — bot @{u}"))
        .unwrap_or_default();
    let open_suffix = if allowed_user_ids.is_empty() {
        " — allowlist OPEN"
    } else {
        ""
    };
    format!(
        "channels saved to {}{bot_suffix}{open_suffix}",
        deps.target_path()
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    const GOOD: &str = "12345678:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1";
    // A real npub (generated from a fixed test key) for the PhantomChat flows.
    const NPUB: &str = "npub1sn0wdenkukak0d9dfczzeacvhkrgz92ak56egt7vdgzn8pv2wfqqhrjdv9";

    #[derive(Default)]
    struct TestQuestions {
        chooses: VecDeque<Option<String>>,
        values: VecDeque<Option<String>>,
        confirms: VecDeque<bool>,
        seen_choices: Vec<ChooseInput>,
        seen_values: Vec<ValueInput>,
        seen_confirms: Vec<ConfirmInput>,
    }

    impl TestQuestions {
        fn new(chooses: Vec<Option<&str>>, values: Vec<Option<&str>>, confirms: Vec<bool>) -> Self {
            TestQuestions {
                chooses: chooses.into_iter().map(|c| c.map(str::to_string)).collect(),
                values: values.into_iter().map(|c| c.map(str::to_string)).collect(),
                confirms: confirms.into(),
                ..Default::default()
            }
        }
    }

    impl ChannelsQuestions for TestQuestions {
        fn choose(&mut self, input: ChooseInput) -> Option<String> {
            self.seen_choices.push(input);
            self.chooses.pop_front().flatten()
        }
        fn value(&mut self, input: ValueInput) -> Option<String> {
            self.seen_values.push(input);
            self.values.pop_front().flatten()
        }
        fn confirm(&mut self, input: ConfirmInput) -> bool {
            self.seen_confirms.push(input);
            self.confirms.pop_front().unwrap_or(false)
        }
    }

    struct TestDeps {
        existing: Option<ChannelsExisting>,
        username: String,
        reject: Option<String>,
        validate_calls: Vec<String>,
        saved: Vec<(String, Vec<f64>)>,
        target: String,
    }

    impl TestDeps {
        fn new() -> Self {
            TestDeps {
                existing: None,
                username: "bot".to_string(),
                reject: None,
                validate_calls: vec![],
                saved: vec![],
                target: "/tmp/config.toml".to_string(),
            }
        }
    }

    impl ChannelsDeps for TestDeps {
        fn take_error(&mut self) -> Option<String> {
            None
        }
        fn existing(&self) -> Option<&ChannelsExisting> {
            self.existing.as_ref()
        }
        fn validate_token(&mut self, token: &str) -> TokenCheck {
            self.validate_calls.push(token.to_string());
            match &self.reject {
                Some(error) => TokenCheck::Err {
                    error: error.clone(),
                },
                None => TokenCheck::Ok {
                    username: self.username.clone(),
                    id: 1.0,
                },
            }
        }
        fn save(&mut self, token: &str, allowed_user_ids: &[f64]) {
            self.saved
                .push((token.to_string(), allowed_user_ids.to_vec()));
        }
        fn target_path(&self) -> &str {
            &self.target
        }
    }

    // --- telegram -----------------------------------------------------------

    #[test]
    fn first_time_setup_validates_then_saves() {
        let mut q = TestQuestions::new(vec![], vec![Some(GOOD), Some("111, 222")], vec![]);
        let mut d = TestDeps::new();
        let notice = configure_telegram("robbie", &mut q, &mut d);
        assert_eq!(d.saved, vec![(GOOD.to_string(), vec![111.0, 222.0])]);
        assert!(notice.contains("saved"));
        assert_eq!(notice, "channels saved to /tmp/config.toml — bot @bot");
        assert_eq!(d.validate_calls, vec![GOOD.to_string()]);
    }

    #[test]
    fn a_rejected_token_is_never_written() {
        let mut q = TestQuestions::new(vec![], vec![Some(GOOD)], vec![]);
        let mut d = TestDeps::new();
        d.reject = Some("401 Unauthorized".to_string());
        let notice = configure_telegram("robbie", &mut q, &mut d);
        assert!(d.saved.is_empty());
        assert_eq!(
            notice,
            "channels unchanged — token rejected: 401 Unauthorized"
        );
    }

    #[test]
    fn esc_at_the_allowlist_leaves_the_config_untouched() {
        let mut q = TestQuestions::new(vec![], vec![Some(GOOD), None], vec![]);
        let mut d = TestDeps::new();
        let notice = configure_telegram("robbie", &mut q, &mut d);
        assert!(d.saved.is_empty());
        assert_eq!(notice, "channels unchanged");
    }

    #[test]
    fn emptying_the_allowlist_needs_an_explicit_yes() {
        let mut q = TestQuestions::new(vec![], vec![Some(GOOD), Some("")], vec![false]);
        let mut d = TestDeps::new();
        let declined = configure_telegram("robbie", &mut q, &mut d);
        assert!(d.saved.is_empty());
        assert_eq!(declined, "channels unchanged");
        assert_eq!(q.seen_confirms.len(), 1);
        let confirm = &q.seen_confirms[0];
        assert_eq!(confirm.title, "Answer anyone who messages this bot?");
        assert_eq!(confirm.consequence.summary, "removes the allowlist");
        assert_eq!(
            confirm.consequence.detail,
            "With no allowed user IDs, every Telegram account that finds the bot is answered as a trusted principal."
        );
        assert!(!confirm.consequence.long_running);
        assert!(confirm.consequence.restarts);
        assert!(confirm.danger);

        let mut q2 = TestQuestions::new(vec![], vec![Some(GOOD), Some("")], vec![true]);
        let mut d2 = TestDeps::new();
        let notice = configure_telegram("robbie", &mut q2, &mut d2);
        assert_eq!(d2.saved, vec![(GOOD.to_string(), vec![])]);
        assert!(notice.contains("OPEN"));
        assert_eq!(
            notice,
            "channels saved to /tmp/config.toml — bot @bot — allowlist OPEN"
        );
    }

    #[test]
    fn existing_config_allowed_users_keeps_the_token() {
        let mut q = TestQuestions::new(vec![Some("users")], vec![Some("7, 8")], vec![]);
        let mut d = TestDeps::new();
        d.existing = Some(ChannelsExisting {
            token: "old:token".to_string(),
            allowed_user_ids: vec![7.0],
        });
        configure_telegram("robbie", &mut q, &mut d);
        // The token was kept: no validate call and no token prompt.
        assert!(d.validate_calls.is_empty());
        assert_eq!(d.saved, vec![("old:token".to_string(), vec![7.0, 8.0])]);
        assert_eq!(q.seen_values.len(), 1);
        let value = &q.seen_values[0];
        assert_eq!(value.initial.as_deref(), Some("7"));
        assert_eq!(
            value.title,
            "Paste your Telegram user ID from @userinfobot (e.g. 123456789) — comma-separate for more"
        );
        assert_eq!(
            value.hint.as_deref(),
            Some("comma-separated; the first ID receives incident alerts")
        );
        assert!(!value.masked);
        assert!(!value.allow_empty);
        let choose = &q.seen_choices[0];
        assert_eq!(choose.title, "Telegram for robbie");
        assert_eq!(
            choose
                .options
                .iter()
                .map(|o| (o.value.as_str(), o.label.as_str(), o.hint.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("users", "Allowed users", Some("keep the token")),
                ("replace", "Replace token", Some("and allowed users")),
            ]
        );
    }

    #[test]
    fn existing_config_esc_on_the_action_menu_changes_nothing() {
        let mut q = TestQuestions::new(vec![None], vec![], vec![]);
        let mut d = TestDeps::new();
        d.existing = Some(ChannelsExisting {
            token: "old:token".to_string(),
            allowed_user_ids: vec![7.0],
        });
        assert_eq!(
            configure_telegram("robbie", &mut q, &mut d),
            "channels unchanged"
        );
        assert!(d.saved.is_empty());
    }

    #[test]
    fn existing_config_replace_token_reasks_and_validates() {
        let mut q = TestQuestions::new(vec![Some("replace")], vec![Some(GOOD), Some("9")], vec![]);
        let mut d = TestDeps::new();
        d.existing = Some(ChannelsExisting {
            token: "old:token".to_string(),
            allowed_user_ids: vec![7.0],
        });
        d.username = "newbot".to_string();
        let notice = configure_telegram("robbie", &mut q, &mut d);
        assert_eq!(d.validate_calls, vec![GOOD.to_string()]);
        assert_eq!(d.saved, vec![(GOOD.to_string(), vec![9.0])]);
        assert_eq!(notice, "channels saved to /tmp/config.toml — bot @newbot");
        // The allowlist prompt prefills from the existing block.
        assert_eq!(q.seen_values[1].initial.as_deref(), Some("7"));
    }

    #[test]
    fn a_malformed_token_is_a_typo_and_reasks_with_the_prefix() {
        let mut q = TestQuestions::new(
            vec![],
            vec![Some("not-a-token"), Some(GOOD), Some("1")],
            vec![],
        );
        let mut d = TestDeps::new();
        configure_telegram("robbie", &mut q, &mut d);
        assert_eq!(q.seen_values.len(), 3);
        let first = &q.seen_values[0];
        assert!(first.masked);
        assert_eq!(
            first.title,
            "Paste the bot token from @BotFather (looks like 123456789:ABC…)"
        );
        assert!(first
            .hint
            .as_deref()
            .unwrap()
            .starts_with("How to get a Telegram Bot Token:\n  1. Open Telegram and search for \"@BotFather\"\n  2. Send him: /newbot\n  3. Give it a name and a username (must end in 'bot')\n  4. Copy the HTTP API Token he gives you.\n\nHow to find your User ID:\n  1. Search for \"@userinfobot\" in Telegram\n  2. Start the chat, it will reply with your ID (e.g. 123456789)."));
        let second = &q.seen_values[1];
        let expected_prefix = concat!(
            "That doesn't look like a bot token — it should read\n",
            "NNNNNNNNN:AAAA... (digits, a colon, then 30+ letters/digits).\n\n"
        );
        let expected_hint = format!("{expected_prefix}{}", first.hint.as_deref().unwrap());
        assert_eq!(second.hint.as_deref(), Some(expected_hint.as_str()));
        // The typo never reached validateToken.
        assert_eq!(d.validate_calls, vec![GOOD.to_string()]);
        assert_eq!(d.saved, vec![(GOOD.to_string(), vec![1.0])]);
    }

    #[test]
    fn esc_at_the_token_prompt_changes_nothing() {
        let mut q = TestQuestions::new(vec![], vec![None], vec![]);
        let mut d = TestDeps::new();
        assert_eq!(
            configure_telegram("robbie", &mut q, &mut d),
            "channels unchanged"
        );
        assert!(d.saved.is_empty());
        // An empty box is a cancel for a token too (`!typed`).
        let mut q = TestQuestions::new(vec![], vec![Some("")], vec![]);
        let mut d = TestDeps::new();
        assert_eq!(
            configure_telegram("robbie", &mut q, &mut d),
            "channels unchanged"
        );
        assert!(d.saved.is_empty());
    }

    // --- phantomchat --------------------------------------------------------

    struct TestPhantomchatDeps {
        existing: PhantomchatExisting,
        saved: Vec<Vec<String>>,
    }

    impl PhantomchatDeps for TestPhantomchatDeps {
        fn take_error(&mut self) -> Option<String> {
            None
        }
        fn identity(&mut self) -> PhantomchatExisting {
            self.existing.clone()
        }
        fn save(&mut self, allowed_npubs: &[String]) -> String {
            self.saved.push(allowed_npubs.to_vec());
            "/tmp/phantomchat.json".to_string()
        }
    }

    fn phantom_deps() -> TestPhantomchatDeps {
        TestPhantomchatDeps {
            existing: PhantomchatExisting {
                npub: NPUB.to_string(),
                allowed_npubs: vec![],
            },
            saved: vec![],
        }
    }

    #[test]
    fn phantomchat_asks_the_npub_prompt_with_the_guide() {
        let mut q = TestQuestions::new(vec![], vec![Some(NPUB)], vec![]);
        let mut d = phantom_deps();
        let notice = configure_phantomchat("robbie", &mut q, &mut d);
        assert_eq!(d.saved, vec![vec![NPUB.to_string()]]);
        assert_eq!(notice, "phantomchat saved to /tmp/phantomchat.json");
        let value = &q.seen_values[0];
        assert_eq!(
            value.title,
            "Paste YOUR npub from the PhantomChat app (starts with npub1…)"
        );
        assert_eq!(
            value.hint.as_deref(),
            Some(concat!(
                "To message 'robbie' you need the PhantomChat app on your device.\n\n",
                "1. Get PhantomChat: https://chat.phantomyard.ai\n",
                "   (open in a browser, or install the PWA / mobile app from there)\n",
                "2. Create your identity in the app, then copy YOUR npub\n",
                "   (Settings → Profile → \"Copy npub\"). It starts with 'npub1…'.\n",
                "3. Paste your npub below so 'robbie' can reach you.\n\n",
                "robbie is npub1sn0wdenkukak0d9dfczzeacvhkrgz92ak56egt7vdgzn8pv2wfqqhrjdv9 — ",
                "paste YOUR npub from the app; empty arms trust-on-first-use."
            ))
        );
        assert_eq!(value.initial.as_deref(), Some(""));
        assert!(!value.masked);
        assert!(value.allow_empty);
    }

    #[test]
    fn phantomchat_empty_answer_arms_trust_on_first_use() {
        let mut q = TestQuestions::new(vec![], vec![Some("")], vec![]);
        let mut d = phantom_deps();
        let notice = configure_phantomchat("robbie", &mut q, &mut d);
        assert_eq!(d.saved, vec![Vec::<String>::new()]);
        assert_eq!(
            notice,
            "phantomchat saved to /tmp/phantomchat.json — trust-on-first-use armed"
        );
    }

    #[test]
    fn phantomchat_esc_changes_nothing() {
        let mut q = TestQuestions::new(vec![], vec![None], vec![]);
        let mut d = phantom_deps();
        assert_eq!(
            configure_phantomchat("robbie", &mut q, &mut d),
            "phantomchat unchanged"
        );
        assert!(d.saved.is_empty());
        assert_eq!(q.seen_values.len(), 1);
    }

    #[test]
    fn phantomchat_drops_garbage_and_keeps_only_valid_npubs() {
        let mut q = TestQuestions::new(vec![], vec![Some("npub1garbage, notanpub")], vec![]);
        let mut d = phantom_deps();
        let notice = configure_phantomchat("robbie", &mut q, &mut d);
        assert_eq!(d.saved, vec![Vec::<String>::new()]);
        assert!(notice.ends_with("trust-on-first-use armed"));

        // Existing allowlist prefills as a comma-joined list and passes through.
        let mut q = TestQuestions::new(vec![], vec![Some(NPUB)], vec![]);
        let mut d = phantom_deps();
        d.existing.allowed_npubs = vec![NPUB.to_string()];
        configure_phantomchat("robbie", &mut q, &mut d);
        assert_eq!(q.seen_values[0].initial.as_deref(), Some(NPUB));
    }

    // --- offerChannel -------------------------------------------------------

    #[test]
    fn offer_channel_unconfigured_defaults_to_skip() {
        let mut q = TestQuestions::new(vec![Some("go")], vec![], vec![]);
        assert!(offer_channel(&mut q, "Telegram", None));
        let choose = &q.seen_choices[0];
        assert_eq!(choose.title, "Telegram");
        assert_eq!(
            choose
                .options
                .iter()
                .map(|o| (o.value.as_str(), o.label.as_str(), o.hint.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("skip", "Skip", Some("optional — set it up later")),
                ("go", "Set it up now", None),
            ]
        );

        let mut q = TestQuestions::new(vec![Some("skip")], vec![], vec![]);
        assert!(!offer_channel(&mut q, "Telegram", None));

        let mut q = TestQuestions::new(vec![None], vec![], vec![]);
        assert!(!offer_channel(&mut q, "Telegram", None));
    }

    #[test]
    fn offer_channel_configured_offers_keep_and_change() {
        let mut q = TestQuestions::new(vec![Some("skip")], vec![], vec![]);
        assert!(!offer_channel(
            &mut q,
            "Telegram",
            Some("2 allowed user(s)")
        ));
        assert_eq!(
            q.seen_choices[0]
                .options
                .iter()
                .map(|o| (o.value.as_str(), o.label.as_str(), o.hint.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("skip", "Keep as it is", Some("2 allowed user(s)")),
                ("go", "Change it", None),
            ]
        );
        // Empty string is unconfigured, as the TS truthiness check says.
        let mut q = TestQuestions::new(vec![Some("go")], vec![], vec![]);
        assert!(offer_channel(&mut q, "Telegram", Some("")));
        assert_eq!(q.seen_choices[0].options[0].label, "Skip");
        assert_eq!(q.seen_choices[0].options[1].label, "Set it up now");
    }

    // --- parsers ------------------------------------------------------------

    #[test]
    fn parse_allowed_user_ids_keeps_positive_integers() {
        assert_eq!(parse_allowed_user_ids("111, 222"), vec![111.0, 222.0]);
        assert_eq!(parse_allowed_user_ids(" 7\t8\n9 "), vec![7.0, 8.0, 9.0]);
        assert_eq!(parse_allowed_user_ids(""), Vec::<f64>::new());
        assert_eq!(parse_allowed_user_ids("  "), Vec::<f64>::new());
        // Non-integers, zero, negatives and garbage are dropped.
        assert_eq!(
            parse_allowed_user_ids("1.5, 0, -5, abc, 1e3, 12.0, 0x10, 1_000"),
            vec![1000.0, 12.0, 16.0]
        );
    }

    #[test]
    fn parse_allowed_npubs_keeps_only_decodable_npubs() {
        let good = NPUB;
        assert_eq!(
            parse_allowed_npubs(&format!("{good}, npub1garbage, notanpub")),
            vec![good.to_string()]
        );
        assert_eq!(parse_allowed_npubs(""), Vec::<String>::new());
    }

    #[test]
    fn bot_token_shape_matches_the_js_regex() {
        assert!(is_bot_token(GOOD));
        assert!(!is_bot_token("123:short"));
        assert!(!is_bot_token("12345678:AAAA_bbbb-cccc"));
        assert!(is_bot_token("1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"));
        assert!(!is_bot_token(
            "12345678:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1\n"
        ));
        assert!(!is_bot_token(
            "12345678:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1 "
        ));
        assert!(!is_bot_token(":AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1"));
        assert!(!is_bot_token("12a:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1"));
        assert!(!is_bot_token(
            "12345678:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1:x"
        ));
    }
}
