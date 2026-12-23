//! The channel half of `run`'s start-up (`src/cli/run.ts`, #861 item 12),
//! after [`crate::run_startup`] and before any listener: which PhantomChat
//! personas can run, the "back online" notice, the canonical relay list, and
//! what each persona's allowlist means for who gets an answer.
//!
//! Recorded divergences: TypeScript starts the Telegram listeners before it
//! fetches the relay list, here they wait for the fetch (5 s at most); and the
//! relay cache is written before the listeners start instead of alongside.

use std::io::Write;

use serde_json::{json, Value};

use super::daemon_plan::DaemonPlan;
use super::phantomchat::{
    channel_keys, channel_relays, group_roster,
    one_shot::RelayOneShotSend,
    persona_store::{self, SaveChannel},
};
use super::phantomchat_greet::string_list;
use super::relays_source::same_relays;
use crate::config::Config;
use crate::lifecycle_broadcast::{
    notify_lifecycle_back_if_pending, LifecycleAccount, NotifyLifecycleBackInput,
    NotifyLifecycleBackStatus, TelegramTransport,
};
use crate::persona::decode_allowed_npubs;
use crate::telegram_send::{HttpTelegramSender, ReqwestTelegramHttp};
use crate::{log, turn::chain::build_harness_chain, version};

/// Config, running personas, their accounts.
type BackOnline<'a> = dyn Fn(&Config, &[String], &[LifecycleAccount]) + 'a;

/// The network, for tests.
pub(super) struct Network<'a> {
    pub fetch_relays: &'a dyn Fn() -> Option<Vec<String>>,
    pub back_online: &'a BackOnline<'a>,
}

pub(super) fn prepare_channels(
    plan: &mut DaemonPlan,
    network: &Network<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    drop_personas_without_harness(plan, err);
    // From the cached relays: the fetch comes later, and the cache is the last
    // known-good set.
    if let Some(config) = plan.configs.get(&plan.default_persona) {
        (network.back_online)(config, &running_personas(plan), &lifecycle_accounts(plan));
    }
    if plan.phantomchat.is_empty() {
        return;
    }
    let canonical = (network.fetch_relays)();
    let _ = match &canonical {
        Some(relays) => writeln!(
            out,
            "  [phantomchat] canonical relays: {} from /relays.json",
            relays.len()
        ),
        None => writeln!(
            out,
            "  [phantomchat] /relays.json unavailable — using cached/seed relays per persona"
        ),
    };
    for (persona, dir, channel) in &mut plan.phantomchat {
        if let Some(canonical) = &canonical {
            if !same_relays(canonical, &channel_relays(channel)) {
                if let Err(e) = cache_relays(dir, canonical) {
                    log::warn(
                        &format!("phantomchat[{persona}]: relay cache write failed"),
                        &[("error", json!(e))],
                    );
                }
                channel["relays"] = json!(canonical);
            }
        }
        report_persona(persona, dir, channel, out, err);
    }
    let _ = out.flush();
}

/// One persona without a usable harness never stops the others, and must not
/// be reported as running either (phantombot#523).
fn drop_personas_without_harness(plan: &mut DaemonPlan, err: &mut dyn Write) {
    let configs = &plan.configs;
    plan.phantomchat.retain(|(persona, _, _)| {
        let Some(config) = configs.get(persona) else {
            return false;
        };
        let usable = !build_harness_chain(config, err, Some(persona)).is_empty();
        if !usable {
            let _ = writeln!(
                err,
                "warning: phantomchat persona '{persona}' has no usable harnesses — skipping"
            );
        }
        usable
    });
}

/// Every persona this process starts, once each.
fn running_personas(plan: &DaemonPlan) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let telegram = plan.telegram.iter().map(|l| &l.persona);
    for name in telegram.chain(plan.phantomchat.iter().map(|(name, _, _)| name)) {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

/// The real persona → account map. A persona on both channels has two entries;
/// a PhantomChat persona with an empty allowlist has nobody to tell.
fn lifecycle_accounts(plan: &DaemonPlan) -> Vec<LifecycleAccount> {
    let telegram = plan.telegram.iter().map(|l| LifecycleAccount::Telegram {
        persona: l.persona.clone(),
        token: l.account["token"].as_str().unwrap_or_default().to_string(),
        chat_ids: l.account["allowedUserIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|id| id.as_i64().or_else(|| id.as_f64().map(|n| n as i64)))
            .collect(),
    });
    let phantomchat = plan
        .phantomchat
        .iter()
        .filter_map(|(persona, dir, channel)| {
            let mut recipient_hexes: Vec<String> = Vec::new();
            for hex in decode_allowed_npubs(&string_list(channel, "allowed_npubs")) {
                if !recipient_hexes.contains(&hex) {
                    recipient_hexes.push(hex);
                }
            }
            if recipient_hexes.is_empty() {
                return None;
            }
            Some(LifecycleAccount::Phantomchat {
                persona: persona.clone(),
                secret_key: channel_keys(dir, channel)?
                    .secret_key()
                    .to_secret_bytes()
                    .to_vec(),
                relays: channel_relays(channel),
                recipient_hexes,
            })
        });
    telegram.chain(phantomchat).collect()
}

/// `cacheRelaysForPersona`: only the relay list changes. No usable config is
/// not an error, there is just nothing to cache into.
fn cache_relays(dir: &std::path::Path, relays: &[String]) -> Result<(), String> {
    let Some(existing) = persona_store::load(dir) else {
        return Ok(());
    };
    persona_store::save(
        dir,
        &SaveChannel {
            nsec: existing.identity.nsec,
            relays: relays.to_vec(),
            allowed_npubs: existing.allowed_npubs,
            tofu: None,
            greeted: None,
        },
    )
    .map(|_| ())
}

fn report_persona(
    persona: &str,
    dir: &std::path::Path,
    channel: &Value,
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    let allowed = decode_allowed_npubs(&string_list(channel, "allowed_npubs")).len();
    let tofu = channel["tofu"] == true;
    if allowed == 0 && !tofu {
        log::warn(
            &format!("phantomchat[{persona}]: no allowed_npubs and TOFU off — ANYONE who DMs this persona will be answered (untrusted: screened, no slash commands)"),
            &[],
        );
        let _ = writeln!(
            err,
            "warning: phantomchat persona '{persona}' has no allowlist — anyone who DMs it will be answered as an untrusted sender, and nobody can run slash commands. Set allowed_npubs via `phantombot phantomchat --persona {persona}`."
        );
    }
    let label = match (allowed, tofu) {
        (0, true) => "TOFU (trust first DM)".to_string(),
        (0, false) => "ANY (no allowlist)".to_string(),
        (n, _) => n.to_string(),
    };
    let npub = channel_keys(dir, channel)
        .map(|keys| super::phantomchat::control_link::npub(&keys.public_key().to_hex()))
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "  [phantomchat:{persona}] npub {npub}, {} relay(s), allowed npubs: {label}",
        channel_relays(channel).len()
    );
    let siblings = group_roster(channel).names;
    if !siblings.is_empty() {
        let names: Vec<&str> = std::iter::once(persona)
            .chain(siblings.iter().map(String::as_str))
            .collect();
        let _ = writeln!(
            out,
            "  [phantomchat:{persona}] group roster: {} ({} sibling bot(s) ignored in groups)",
            names.join(", "),
            siblings.len()
        );
    }
    let relayed = decode_allowed_npubs(&string_list(channel, "relay_npubs")).len();
    if relayed > 0 {
        let _ = writeln!(
            out,
            "  [phantomchat:{persona}] relay npubs: {relayed} (untrusted tier — screened, no slash commands)"
        );
    }
}

struct Telegram {
    token: String,
}

impl TelegramTransport for Telegram {
    fn send_message(&self, chat_id: &str, text: &str) -> Result<(), String> {
        HttpTelegramSender {
            token: self.token.clone(),
            http: &ReqwestTelegramHttp,
        }
        .send_message(chat_id, text)
    }
}

/// Tell the personas warned before `/restart` or `/update` that we are back.
pub(super) fn back_online(config: &Config, running: &[String], accounts: &[LifecycleAccount]) {
    let telegram = |token: &str| -> Result<Box<dyn TelegramTransport>, String> {
        Ok(Box::new(Telegram {
            token: token.to_string(),
        }))
    };
    let back = notify_lifecycle_back_if_pending(&NotifyLifecycleBackInput {
        config,
        current_version: version::VERSION,
        running_personas: Some(running),
        accounts: Some(accounts),
        path: None,
        now_ms: None,
        create_transport: Some(&telegram),
        send_phantomchat: Some(&RelayOneShotSend),
    });
    if back.status == NotifyLifecycleBackStatus::Notified {
        log::info(
            "run: lifecycle back-online notified",
            &[("sent", json!(back.sent))],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::daemon_plan::TelegramListener;
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::path::Path;

    const CANONICAL: &str = "wss://canonical.example";

    fn npub() -> String {
        persona_store::tests::fresh().npub
    }

    fn config(dir: &Path, chain: &[&str]) -> Config {
        let mut c = crate::notify::tests::bare_config();
        c.default_persona = "main".into();
        c.personas_dir = dir.to_path_buf();
        c.harnesses.chain = chain.iter().map(|s| s.to_string()).collect();
        c
    }

    /// A PhantomChat persona on disk, its file as `extra` on top of one cached
    /// relay.
    fn add(plan: &mut DaemonPlan, root: &Path, name: &str, chain: &[&str], extra: Value) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let mut channel = json!({
            "nsec": persona_store::tests::fresh().nsec,
            "relays": ["wss://cached.example"],
        });
        for (k, v) in extra.as_object().unwrap() {
            channel[k] = v.clone();
        }
        std::fs::write(dir.join("phantomchat.json"), channel.to_string()).unwrap();
        plan.configs.insert(name.into(), config(root, chain));
        plan.phantomchat.push((name.into(), dir, channel));
    }

    fn plan(root: &Path) -> DaemonPlan {
        DaemonPlan {
            default_persona: "main".into(),
            telegram: Vec::new(),
            phantomchat: Vec::new(),
            configs: HashMap::from([("main".to_string(), config(root, &["claude"]))]),
        }
    }

    #[derive(Default)]
    struct Seen {
        fetches: usize,
        running: Vec<String>,
        accounts: Vec<LifecycleAccount>,
        out: String,
        err: String,
    }

    fn prepare(plan: &mut DaemonPlan, relays: Option<&[&str]>) -> Seen {
        let seen = RefCell::new(Seen::default());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        prepare_channels(
            plan,
            &Network {
                fetch_relays: &|| {
                    seen.borrow_mut().fetches += 1;
                    relays.map(|r| r.iter().map(|s| s.to_string()).collect())
                },
                back_online: &|_, running, accounts| {
                    assert_eq!(seen.borrow().fetches, 0, "the notice goes out first");
                    seen.borrow_mut().running = running.to_vec();
                    seen.borrow_mut().accounts = accounts.to_vec();
                },
            },
            &mut out,
            &mut err,
        );
        let mut seen = seen.into_inner();
        seen.out = String::from_utf8(out).unwrap();
        seen.err = String::from_utf8(err).unwrap();
        seen
    }

    fn stored(plan: &DaemonPlan, i: usize) -> Value {
        persona_store::tests::raw(&plan.phantomchat[i].1)
    }

    #[test]
    fn fetched_relays_are_used_and_cached_for_each_persona_and_change_nothing_else() {
        let t = tempfile::tempdir().unwrap();
        let mut p = plan(t.path());
        let owner = npub();
        let bots = json!([{"name": "kai", "npub": npub()}]);
        add(
            &mut p,
            t.path(),
            "main",
            &["claude"],
            json!({"allowed_npubs": [owner], "greeted": [owner], "group_bots": bots, "later": 1}),
        );
        add(&mut p, t.path(), "lena", &["claude"], json!({"tofu": true}));
        let seen = prepare(&mut p, Some(&[CANONICAL, "wss://two.example"]));
        assert_eq!(seen.fetches, 1, "one fetch for every persona");
        assert!(seen
            .out
            .starts_with("  [phantomchat] canonical relays: 2 from /relays.json\n"));
        for i in 0..2 {
            let want = [CANONICAL, "wss://two.example"];
            assert_eq!(channel_relays(&p.phantomchat[i].2), want);
            assert_eq!(stored(&p, i)["relays"], json!(want));
        }
        let main = stored(&p, 0);
        assert_eq!(main["allowed_npubs"], json!([owner]));
        assert_eq!(main["greeted"], json!([owner]));
        assert_eq!(main["group_bots"], bots);
        assert_eq!(main["later"], 1);
        assert_eq!(stored(&p, 1)["tofu"], true);
    }

    #[test]
    fn without_a_fetched_list_the_cached_relays_stay() {
        let t = tempfile::tempdir().unwrap();
        let mut p = plan(t.path());
        add(&mut p, t.path(), "main", &["claude"], json!({}));
        let before = std::fs::read(p.phantomchat[0].1.join("phantomchat.json")).unwrap();
        let seen = prepare(&mut p, None);
        assert!(seen.out.starts_with(
            "  [phantomchat] /relays.json unavailable — using cached/seed relays per persona\n"
        ));
        assert_eq!(
            channel_relays(&p.phantomchat[0].2),
            ["wss://cached.example"]
        );
        let after = std::fs::read(p.phantomchat[0].1.join("phantomchat.json")).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn an_unchanged_list_does_not_rewrite_the_file() {
        let t = tempfile::tempdir().unwrap();
        let mut p = plan(t.path());
        add(&mut p, t.path(), "main", &["claude"], json!({}));
        let before = std::fs::read(p.phantomchat[0].1.join("phantomchat.json")).unwrap();
        prepare(&mut p, Some(&["wss://cached.example"]));
        let after = std::fs::read(p.phantomchat[0].1.join("phantomchat.json")).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn a_failed_cache_write_still_uses_the_fetched_relays() {
        let t = tempfile::tempdir().unwrap();
        let mut p = plan(t.path());
        add(&mut p, t.path(), "main", &["claude"], json!({}));
        // A directory in the file's place: readable config in memory, no save.
        let file = p.phantomchat[0].1.join("phantomchat.json");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        prepare(&mut p, Some(&[CANONICAL]));
        assert_eq!(channel_relays(&p.phantomchat[0].2), [CANONICAL]);
    }

    #[test]
    fn only_an_open_persona_is_warned_about() {
        let t = tempfile::tempdir().unwrap();
        let mut p = plan(t.path());
        add(&mut p, t.path(), "open", &["claude"], json!({}));
        add(
            &mut p,
            t.path(),
            "first",
            &["claude"],
            json!({"tofu": true}),
        );
        add(
            &mut p,
            t.path(),
            "owned",
            &["claude"],
            json!({"allowed_npubs": [npub()], "relay_npubs": [npub()],
                   "group_bots": [{"name": "kai", "npub": npub()}]}),
        );
        // An entry that does not decode lets nobody in, so this one is open too.
        add(
            &mut p,
            t.path(),
            "typo",
            &["claude"],
            json!({"allowed_npubs": ["npub1nope"]}),
        );
        let seen = prepare(&mut p, None);
        let warned: Vec<&str> = seen.err.lines().collect();
        assert_eq!(warned.len(), 2, "{}", seen.err);
        assert_eq!(warned[0], "warning: phantomchat persona 'open' has no allowlist — anyone who DMs it will be answered as an untrusted sender, and nobody can run slash commands. Set allowed_npubs via `phantombot phantomchat --persona open`.");
        assert!(warned[1].contains("'typo'"));
        for line in [
            "[phantomchat:first] npub npub1",
            ", 1 relay(s), allowed npubs: ANY (no allowlist)\n",
            ", 1 relay(s), allowed npubs: TOFU (trust first DM)\n",
            ", 1 relay(s), allowed npubs: 1\n",
            "[phantomchat:owned] group roster: owned, kai (1 sibling bot(s) ignored in groups)\n",
            "[phantomchat:owned] relay npubs: 1 (untrusted tier — screened, no slash commands)\n",
        ] {
            assert!(seen.out.contains(line), "{line}\n{}", seen.out);
        }
    }

    #[test]
    fn the_back_online_notice_covers_exactly_what_runs() {
        let t = tempfile::tempdir().unwrap();
        let mut p = plan(t.path());
        let owner = persona_store::tests::fresh().npub;
        p.telegram.push(TelegramListener {
            persona: "main".into(),
            account: json!({"token": "t-main", "allowedUserIds": [42]}),
            source: "default".into(),
        });
        // On both channels, its owner listed twice.
        add(
            &mut p,
            t.path(),
            "main",
            &["claude"],
            json!({"allowed_npubs": [owner, owner]}),
        );
        add(&mut p, t.path(), "open", &["claude"], json!({}));
        add(
            &mut p,
            t.path(),
            "ghost",
            &["bogus-harness"],
            json!({"allowed_npubs": [owner]}),
        );
        let seen = prepare(&mut p, Some(&[CANONICAL]));
        assert_eq!(seen.running, ["main", "open"]);
        assert!(seen
            .err
            .contains("phantomchat persona 'ghost' has no usable harnesses — skipping"));
        assert_eq!(p.phantomchat.len(), 2, "and it is not started");
        assert_eq!(seen.accounts.len(), 2);
        assert_eq!(
            seen.accounts[0],
            LifecycleAccount::Telegram {
                persona: "main".into(),
                token: "t-main".into(),
                chat_ids: vec![42],
            }
        );
        match &seen.accounts[1] {
            LifecycleAccount::Phantomchat {
                persona,
                relays,
                recipient_hexes,
                ..
            } => {
                assert_eq!(persona, "main");
                assert_eq!(relays, &["wss://cached.example"]);
                assert_eq!(recipient_hexes, &decode_allowed_npubs(&[owner]));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_telegram_only_host_fetches_no_relays() {
        let t = tempfile::tempdir().unwrap();
        let mut p = plan(t.path());
        p.telegram.push(TelegramListener {
            persona: "main".into(),
            account: json!({"token": "t"}),
            source: "default".into(),
        });
        let seen = prepare(&mut p, Some(&[CANONICAL]));
        assert_eq!(seen.fetches, 0);
        assert_eq!(seen.running, ["main"]);
        assert_eq!(seen.out, "");
    }
}
