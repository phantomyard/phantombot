//! `phantombot phantomchat` (`src/cli/phantomchat.ts`, R7): a persona's Nostr
//! key and the npubs it answers, plus the non-interactive `--list` and
//! `--allow` a desktop app uses.
//!
//! Relays are never asked for: the canonical list, else the cached one, else
//! the seed.
//!
//! Recorded divergence: at the plain-line prompt Enter keeps the current
//! allowlist, so a single space is what clears it (the Ink box is just emptied).

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::channel_setup::{pick_persona, PersonaPick, PrompterQuestions};
use crate::channels::phantomchat::persona_store::{
    identity_from_nsec, load, save, NostrIdentity, SaveChannel,
};
use crate::channels::phantomchat::DEFAULT_PHANTOMCHAT_RELAYS;
use crate::cli_prompt::Prompter;
use crate::cli_restart::maybe_prompt_restart;
use crate::config::Config;
use crate::persona::decode_npub_to_hex;
use crate::persona_default::list_persona_dirs;
use crate::services::lifecycle::ServiceControl;
use crate::tui::channels_flow::{configure_phantomchat, PhantomchatDeps, PhantomchatExisting};
use crate::tui::gate::valid_persona_name;
use crate::vault::identity;

/// `fetchCanonicalRelays`, injected so tests stay off the network.
pub type FetchRelaysFn<'a> = dyn FnMut() -> Option<Vec<String>> + 'a;

/// `ensurePhantomchatIdentity`: the persona's key, minted only when it has
/// none. identity.json also derives the vault key, so a second key would orphan
/// every stored secret: a key that is present but unusable is an error.
pub fn ensure_identity(agent_dir: &Path) -> Result<NostrIdentity, String> {
    if let Some(channel) = load(agent_dir) {
        return Ok(channel.identity);
    }
    let nsec = match identity::read_nsec(&agent_dir.join(identity::IDENTITY_FILE)) {
        Some(nsec) => nsec,
        None => identity::create_if_absent(
            agent_dir,
            &identity::encode_nsec(&identity::generate_secret()),
        )?,
    };
    identity_from_nsec(&nsec).ok_or_else(|| {
        format!(
            "the nsec in {} is not a valid secret key",
            agent_dir.join(identity::IDENTITY_FILE).display()
        )
    })
}

/// `savePhantomchatAllowlist`: an empty allowlist arms trust-on-first-use.
/// `greeted` is carried over, so nobody is greeted twice.
pub(crate) fn save_allowlist(
    agent_dir: &Path,
    nsec: &str,
    allowed_npubs: &[String],
    fetch_relays: &mut FetchRelaysFn<'_>,
) -> Result<PathBuf, String> {
    let existing = load(agent_dir);
    let relays = fetch_relays()
        .or_else(|| existing.as_ref().map(|c| c.relays.clone()))
        .unwrap_or_else(|| DEFAULT_PHANTOMCHAT_RELAYS.map(str::to_owned).to_vec());
    save(
        agent_dir,
        &SaveChannel {
            nsec: nsec.to_string(),
            relays,
            allowed_npubs: allowed_npubs.to_vec(),
            tofu: Some(allowed_npubs.is_empty()),
            greeted: existing.map(|c| c.greeted),
        },
    )
}

/// One persona as `--list` reports it; the field order is the JSON's.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonaListing {
    pub persona: String,
    /// `null` when it has no usable key yet. Listing never mints one.
    pub npub: Option<String>,
    /// The channel is set up.
    pub phantomchat: bool,
    pub allowed_npubs: Vec<String>,
}

/// `listPhantomchatPersonaListings`.
pub fn list_personas(config: &Config) -> Vec<PersonaListing> {
    let names = list_persona_dirs(config);
    let row = |name: &String| persona_listing(name, &config.personas_dir.join(name));
    names.iter().map(row).collect()
}

pub(crate) fn persona_listing(persona: &str, dir: &Path) -> PersonaListing {
    let persona = persona.to_string();
    match load(dir) {
        Some(channel) => PersonaListing {
            persona,
            npub: Some(channel.identity.npub),
            phantomchat: true,
            allowed_npubs: channel.allowed_npubs,
        },
        None => PersonaListing {
            persona,
            npub: identity::read_nsec(&dir.join(identity::IDENTITY_FILE))
                .and_then(|nsec| identity_from_nsec(&nsec))
                .map(|id| id.npub),
            phantomchat: false,
            allowed_npubs: Vec::new(),
        },
    }
}

/// `--allow --json`; the field order is the JSON's.
#[derive(Serialize)]
struct Allowed<'a> {
    persona: &'a str,
    npub: String,
    added: bool,
}

pub(crate) enum AllowError {
    BadNpub(String),
    Failed(String),
}

/// `allowPhantomchatNpub`: add one npub, setting the channel up when it is not
/// yet. Returns the persona's npub and whether the list changed.
pub(crate) fn allow_npub(
    agent_dir: &Path,
    npub: &str,
    fetch_relays: &mut FetchRelaysFn<'_>,
) -> Result<(String, bool), AllowError> {
    let candidate = crate::js::trim(npub);
    let hex = match decode_npub_to_hex(candidate) {
        Some(hex) if candidate.starts_with("npub1") => hex,
        _ => {
            let shown = if candidate.is_empty() {
                "(empty)"
            } else {
                candidate
            };
            return Err(AllowError::BadNpub(format!("not a valid npub: {shown}")));
        }
    };
    let id = ensure_identity(agent_dir).map_err(AllowError::Failed)?;
    let existing = load(agent_dir);
    if existing
        .as_ref()
        .is_some_and(|c| c.allowed_hex.contains(&hex))
    {
        return Ok((id.npub, false));
    }
    let mut allowed = existing
        .as_ref()
        .map(|c| c.allowed_npubs.clone())
        .unwrap_or_default();
    allowed.push(candidate.to_string());
    // An existing file keeps its relays (the daemon refreshes them on start);
    // only a new one needs a list now.
    let saved = match existing {
        Some(c) => save_allowlist(agent_dir, &id.nsec, &allowed, &mut || {
            Some(c.relays.clone())
        }),
        None => save_allowlist(agent_dir, &id.nsec, &allowed, fetch_relays),
    };
    saved.map_err(AllowError::Failed)?;
    Ok((id.npub, true))
}

fn json_line(v: &impl Serialize) -> String {
    serde_json::to_string(v).expect("strings and booleans always serialise")
}

pub struct ScriptedInput<'a> {
    pub list: bool,
    pub allow: Option<&'a str>,
    pub persona: Option<&'a str>,
    pub json: bool,
    pub config: &'a Config,
    pub fetch_relays: &'a mut FetchRelaysFn<'a>,
}

/// `runPhantomchatScripted`: `--list` / `--allow`. Exit 2 on a usage error
/// (missing or unknown persona, bad npub), 1 on a write failure.
pub fn run_scripted(input: ScriptedInput<'_>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut fail = |code: i32, message: &str| {
        let _ = writeln!(err, "phantomchat: {message}");
        code
    };
    if input.list && input.allow.is_some() {
        return fail(2, "--list and --allow cannot be combined");
    }
    if input.list {
        let rows = list_personas(input.config);
        if input.json {
            let _ = writeln!(out, "{}", json_line(&rows));
        } else {
            for r in rows {
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}",
                    r.persona,
                    r.npub.as_deref().unwrap_or("-"),
                    if r.phantomchat {
                        "phantomchat"
                    } else {
                        "no channel"
                    }
                );
            }
        }
        return 0;
    }
    let Some(persona) = input.persona.filter(|p| !p.is_empty()) else {
        return fail(2, "--allow needs --persona <name>");
    };
    if !valid_persona_name(persona) || !list_persona_dirs(input.config).iter().any(|p| p == persona)
    {
        return fail(2, &format!("no persona '{persona}'"));
    }
    let allow = input.allow.unwrap_or_default();
    let dir = input.config.personas_dir.join(persona);
    let (npub, added) = match allow_npub(&dir, allow, input.fetch_relays) {
        Ok(result) => result,
        Err(AllowError::BadNpub(message)) => return fail(2, &message),
        Err(AllowError::Failed(message)) => return fail(1, &message),
    };
    let _ = if input.json {
        let allowed = Allowed {
            persona,
            npub,
            added,
        };
        writeln!(out, "{}", json_line(&allowed))
    } else if added {
        writeln!(
            out,
            "allowed {allow} on '{persona}' — restart phantombot to apply"
        )
    } else {
        writeln!(out, "{allow} is already allowed on '{persona}'")
    };
    0
}

struct FlowDeps<'a> {
    agent_dir: &'a Path,
    identity: NostrIdentity,
    fetch_relays: &'a mut FetchRelaysFn<'a>,
    /// The flow cannot fail; the caller reports this instead of its message.
    error: Option<String>,
}

impl PhantomchatDeps for FlowDeps<'_> {
    fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }
    fn identity(&mut self) -> PhantomchatExisting {
        PhantomchatExisting {
            npub: self.identity.npub.clone(),
            allowed_npubs: load(self.agent_dir)
                .map(|c| c.allowed_npubs)
                .unwrap_or_default(),
        }
    }
    fn save(&mut self, allowed_npubs: &[String]) -> String {
        match save_allowlist(
            self.agent_dir,
            &self.identity.nsec,
            allowed_npubs,
            self.fetch_relays,
        ) {
            Ok(path) => path.display().to_string(),
            Err(e) => {
                self.error = Some(e);
                String::new()
            }
        }
    }
}

pub struct RunPhantomchatInput<'a> {
    pub persona: Option<&'a str>,
    pub config: &'a Config,
    pub state_path: &'a Path,
    pub prompter: &'a mut dyn Prompter,
    pub err: &'a mut dyn Write,
    pub fetch_relays: &'a mut FetchRelaysFn<'a>,
    pub service: &'a mut dyn ServiceControl,
}

/// `runPhantomchat`: the wizard. Exit 0 for a saved, unchanged or cancelled
/// run; 1 when the key or the file could not be read or written.
pub fn run_phantomchat(input: RunPhantomchatInput<'_>) -> i32 {
    let RunPhantomchatInput {
        persona,
        config,
        state_path,
        prompter,
        err,
        fetch_relays,
        service,
    } = input;
    prompter.intro("Configure phantomchat (Nostr NIP-17 DMs)");
    let result = (|| {
        let persona = match pick_persona(persona, "PhantomChat", config, state_path, prompter)? {
            PersonaPick::Persona(persona) => persona,
            PersonaPick::Stop(message) => return Ok(message),
        };
        let agent_dir = config.personas_dir.join(&persona);
        let mut deps = FlowDeps {
            identity: ensure_identity(&agent_dir)?,
            agent_dir: &agent_dir,
            fetch_relays,
            error: None,
        };
        let message = configure_phantomchat(
            &persona,
            &mut PrompterQuestions {
                prompter: &mut *prompter,
            },
            &mut deps,
        );
        if let Some(e) = deps.take_error() {
            return Err(e);
        }
        maybe_prompt_restart(service, prompter);
        Ok(message)
    })();
    match result {
        Ok(message) => {
            prompter.outro(&message);
            0
        }
        Err::<_, String>(e) => {
            let _ = writeln!(err, "phantomchat: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel_setup::testing::FakePrompter;
    use crate::channels::phantomchat::persona_store::tests::{fresh, raw};
    use crate::cli_restart::testing::FakeService;
    use crate::embedding_cli::tests::cfg;
    use serde_json::{json, Value};

    /// A personas dir holding `kai` and `lena`, neither with a key.
    fn host() -> (tempfile::TempDir, Config) {
        let t = tempfile::tempdir().unwrap();
        let mut c = cfg(t.path(), Value::Null);
        c.personas_dir = t.path().join("personas");
        c.default_persona = "kai".into();
        for p in ["kai", "lena"] {
            std::fs::create_dir_all(c.personas_dir.join(p)).unwrap();
        }
        (t, c)
    }

    fn scripted(
        c: &Config,
        list: bool,
        allow: Option<&str>,
        persona: Option<&str>,
        json: bool,
    ) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let input = ScriptedInput {
            list,
            allow,
            persona,
            json,
            config: c,
            fetch_relays: &mut || Some(vec!["wss://relay.test".into()]),
        };
        let code = run_scripted(input, &mut out, &mut err);
        let text = |b| String::from_utf8(b).unwrap();
        (code, text(out), text(err))
    }

    #[test]
    fn list_reports_every_persona_and_never_mints_a_key() {
        let (_t, c) = host();
        let (lena, owner) = (fresh(), fresh());
        let dir = c.personas_dir.join("lena");
        let channel = SaveChannel {
            nsec: lena.nsec.clone(),
            relays: vec!["wss://r".into()],
            allowed_npubs: vec![owner.npub.clone()],
            ..Default::default()
        };
        save(&dir, &channel).unwrap();
        let (code, out, _) = scripted(&c, true, None, None, true);
        assert_eq!(code, 0);
        assert_eq!(
            out,
            format!(
                "[{{\"persona\":\"kai\",\"npub\":null,\"phantomchat\":false,\"allowedNpubs\":[]}},{{\"persona\":\"lena\",\"npub\":\"{}\",\"phantomchat\":true,\"allowedNpubs\":[\"{}\"]}}]\n",
                lena.npub, owner.npub
            )
        );
        assert!(!c.personas_dir.join("kai/identity.json").exists());
        // The channel file gone, the key still names the persona.
        std::fs::remove_file(dir.join("phantomchat.json")).unwrap();
        let (_, out, _) = scripted(&c, true, None, None, false);
        assert_eq!(
            out,
            format!("kai\t-\tno channel\nlena\t{}\tno channel\n", lena.npub)
        );
    }

    #[test]
    fn allow_sets_up_a_bare_persona_and_is_idempotent() {
        let (_t, c) = host();
        let owner = fresh();
        let dir = c.personas_dir.join("kai");
        let (code, out, _) = scripted(&c, false, Some(&owner.npub), Some("kai"), true);
        assert_eq!(code, 0);
        let npub = load(&dir).unwrap().identity.npub;
        assert_eq!(
            out,
            format!("{{\"persona\":\"kai\",\"npub\":\"{npub}\",\"added\":true}}\n")
        );
        assert_eq!(
            raw(&dir),
            json!({"relays": ["wss://relay.test"], "allowed_npubs": [owner.npub]})
        );
        let (code, out, _) = scripted(&c, false, Some(&owner.npub), Some("kai"), true);
        assert_eq!(code, 0);
        assert_eq!(
            out,
            format!("{{\"persona\":\"kai\",\"npub\":\"{npub}\",\"added\":false}}\n")
        );
        assert_eq!(
            load(&dir).unwrap().allowed_npubs,
            std::slice::from_ref(&owner.npub)
        );
        let (_, out, _) = scripted(&c, false, Some(&owner.npub), Some("kai"), false);
        assert_eq!(out, format!("{} is already allowed on 'kai'\n", owner.npub));
    }

    #[test]
    fn allow_appends_and_keeps_the_key_relays_and_greeted_list() {
        let (_t, c) = host();
        let (lena, a, b) = (fresh(), fresh(), fresh());
        let dir = c.personas_dir.join("lena");
        let channel = SaveChannel {
            nsec: lena.nsec.clone(),
            relays: vec!["wss://r".into()],
            allowed_npubs: vec![a.npub.clone()],
            greeted: Some(vec![a.npub.clone()]),
            tofu: None,
        };
        save(&dir, &channel).unwrap();
        let (code, out, _) = scripted(&c, false, Some(&b.npub), Some("lena"), false);
        assert_eq!(code, 0);
        assert_eq!(
            out,
            format!(
                "allowed {} on 'lena' — restart phantombot to apply\n",
                b.npub
            )
        );
        assert_eq!(
            raw(&dir),
            json!({"relays": ["wss://r"], "allowed_npubs": [a.npub, b.npub], "greeted": [a.npub]})
        );
        assert_eq!(load(&dir).unwrap().identity, lena);
    }

    #[test]
    fn a_usage_error_exits_2_and_writes_nothing() {
        let (_t, c) = host();
        let owner = fresh().npub;
        let hex = decode_npub_to_hex(&owner).unwrap();
        let twice = format!("{owner},{owner}");
        for (list, allow, persona, message) in [
            (false, "npub1garbage", Some("kai"), "not a valid npub"),
            (false, "", Some("kai"), "not a valid npub: (empty)"),
            (false, &hex, Some("kai"), "not a valid npub"),
            (false, &twice, Some("kai"), "not a valid npub"),
            (false, &owner, None, "needs --persona"),
            (false, &owner, Some("nobody"), "no persona 'nobody'"),
            (false, &owner, Some("../kai"), "no persona"),
            (true, &owner, Some("kai"), "cannot be combined"),
        ] {
            let (code, out, err) = scripted(&c, list, Some(allow), persona, true);
            assert_eq!((code, out.as_str()), (2, ""), "{message}");
            assert!(err.contains(message), "{err}");
        }
        let left = std::fs::read_dir(c.personas_dir.join("kai")).unwrap();
        assert_eq!(left.count(), 0);
    }

    #[test]
    fn a_key_that_is_present_but_bad_is_an_error_not_a_new_key() {
        let (_t, c) = host();
        let path = c.personas_dir.join("kai/identity.json");
        for bad in [r#"{"nsec":"nsec1bad"}"#, "{ torn"] {
            std::fs::write(&path, bad).unwrap();
            let (code, _, err) = scripted(&c, false, Some(&fresh().npub), Some("kai"), true);
            assert_eq!(code, 1);
            assert!(err.contains("identity.json"), "{err}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
    }

    fn wizard(
        c: &Config,
        relays: Option<&str>,
        p: &mut FakePrompter,
    ) -> (i32, String, FakeService) {
        let mut err = Vec::new();
        let mut service = FakeService::default();
        let code = run_phantomchat(RunPhantomchatInput {
            persona: None,
            config: c,
            state_path: &c.personas_dir.join("state.json"),
            prompter: p,
            err: &mut err,
            fetch_relays: &mut || relays.map(|r| vec![r.to_string()]),
            service: &mut service,
        });
        (code, String::from_utf8(err).unwrap(), service)
    }

    #[test]
    fn the_wizard_mints_a_key_saves_the_allowlist_and_reuses_both() {
        let (_t, c) = host();
        let owner = fresh();
        let dir = c.personas_dir.join("kai");
        let mut p = FakePrompter::new(&["kai", &owner.npub]);
        let (code, err, service) = wizard(&c, None, &mut p);
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(service.calls, ["rerender"]);
        let first = load(&dir).unwrap();
        assert_eq!(first.allowed_npubs, std::slice::from_ref(&owner.npub));
        assert_eq!(first.relays, DEFAULT_PHANTOMCHAT_RELAYS);
        assert!(p.values[0]
            .hint
            .as_ref()
            .unwrap()
            .contains(&first.identity.npub));
        assert_eq!(
            p.outros,
            [format!("phantomchat saved to {}", first.path.display())]
        );
        // Emptying the list arms trust-on-first-use, under the same key.
        let mut p = FakePrompter::new(&["kai", ""]);
        assert_eq!(wizard(&c, Some("wss://new.test"), &mut p).0, 0);
        assert_eq!(p.values[0].initial.as_deref(), Some(owner.npub.as_str()));
        assert_eq!(
            raw(&dir),
            json!({"relays": ["wss://new.test"], "allowed_npubs": [], "tofu": true})
        );
        assert_eq!(load(&dir).unwrap().identity, first.identity);
    }

    #[test]
    fn backing_out_leaves_no_channel_file() {
        let (_t, c) = host();
        let mut p = FakePrompter::new(&["kai"]);
        assert_eq!(wizard(&c, None, &mut p).0, 0);
        assert_eq!(p.outros, ["phantomchat unchanged"]);
        assert!(!c.personas_dir.join("kai/phantomchat.json").exists());
    }
}
