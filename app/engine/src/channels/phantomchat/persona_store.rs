//! A persona's `phantomchat.json`
//! (`src/channels/phantomchat/personaStore.ts`): load and merge-save.
//!
//! The file carries channel settings only (relays, allowlist, greeted list).
//! The secret key lives in `identity.json`; a legacy `nsec` still inside
//! `phantomchat.json` is read when there is no `identity.json` key, and moved
//! there by the next save.
//!
//! Recorded divergences: a save writes the keys in sorted order, and carries
//! `group_bots` and `relay_npubs` over exactly as they stood (TypeScript drops
//! entries that do not parse, which every reader skips anyway).

use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::DEFAULT_PHANTOMCHAT_RELAYS;
use crate::persona::decode_allowed_npubs;
use crate::vault::identity;

pub const PHANTOMCHAT_FILE: &str = "phantomchat.json";

/// A persona's key in its two printable forms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NostrIdentity {
    pub nsec: String,
    pub npub: String,
}

/// `identityFromNsec`: `None` for anything that is not a valid secret key.
pub fn identity_from_nsec(nsec: &str) -> Option<NostrIdentity> {
    let secret = identity::decode_secret(crate::js::trim(nsec))?;
    let keys = nostr::Keys::new(nostr::SecretKey::from_slice(&secret).ok()?);
    Some(NostrIdentity {
        nsec: identity::encode_nsec(&secret),
        npub: super::control_link::npub(&keys.public_key().to_hex()),
    })
}

/// `PhantomchatPersonaConfig`, as far as setup reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonaChannel {
    pub identity: NostrIdentity,
    pub relays: Vec<String>,
    /// As written in the file.
    pub allowed_npubs: Vec<String>,
    /// Decoded lowercase hex: the comparison form.
    pub allowed_hex: Vec<String>,
    pub greeted: Vec<String>,
    pub path: PathBuf,
}

/// `asStringArray`.
fn string_array(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// `loadPhantomchatPersonaConfig`: `None` when the file is absent, does not
/// parse, or there is no usable key.
pub fn load(agent_dir: &Path) -> Option<PersonaChannel> {
    let path = agent_dir.join(PHANTOMCHAT_FILE);
    if !path.exists() {
        return None;
    }
    let skip = |message: String, error: String| {
        crate::log::warn(&message, &[("error", json!(error))]);
    };
    let parsed: Value = match std::fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|raw| {
            serde_json::from_str(&String::from_utf8_lossy(&raw)).map_err(|e| e.to_string())
        }) {
        Ok(parsed) => parsed,
        Err(e) => {
            skip(
                format!("phantomchat: failed to parse {} — skipping", path.display()),
                e,
            );
            return None;
        }
    };
    // identity.json wins even when its key is bad: falling back to another one
    // would put the persona on the wire under a key its vault does not use.
    let nsec = identity::read_nsec(&agent_dir.join(identity::IDENTITY_FILE)).or_else(|| {
        let legacy = crate::js::trim(parsed.get("nsec")?.as_str()?);
        (!legacy.is_empty()).then(|| legacy.to_string())
    })?;
    let Some(identity) = identity_from_nsec(&nsec) else {
        skip(
            format!(
                "phantomchat: invalid nsec for {} — skipping",
                agent_dir.display()
            ),
            "not a valid nsec or 64-char hex secret key".to_string(),
        );
        return None;
    };
    let mut relays = string_array(parsed.get("relays"));
    if relays.is_empty() {
        relays = DEFAULT_PHANTOMCHAT_RELAYS.map(str::to_owned).to_vec();
    }
    let allowed_npubs = string_array(parsed.get("allowed_npubs"));
    Some(PersonaChannel {
        identity,
        relays,
        allowed_hex: decode_allowed_npubs(&allowed_npubs),
        allowed_npubs,
        greeted: string_array(parsed.get("greeted")),
        path,
    })
}

/// What a save supplies. An omitted (`None`) field keeps what the file has; to
/// clear one, pass it empty.
#[derive(Debug, Clone, Default)]
pub struct SaveChannel {
    pub nsec: String,
    pub relays: Vec<String>,
    pub allowed_npubs: Vec<String>,
    pub tofu: Option<bool>,
    pub greeted: Option<Vec<String>>,
}

/// The file's current keys, including ones this build does not know. A file
/// that does not hold a JSON object is moved to `.corrupt-<time>` first, so its
/// allowlist stays recoverable. One that cannot be READ is an error: it may be
/// perfectly valid, and must be neither renamed nor overwritten.
fn read_base(path: &Path) -> Result<Map<String, Value>, String> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(_) => {
            return Err(format!(
                "phantomchat: {} exists but could not be read",
                path.display()
            ))
        }
    };
    let error = match serde_json::from_str(&String::from_utf8_lossy(&raw)) {
        Ok(Value::Object(map)) => return Ok(map),
        Ok(_) => "not a JSON object".to_string(),
        Err(e) => e.to_string(),
    };
    let stamp = crate::js::iso(crate::js::now_ms()).replace([':', '.'], "-");
    let mut backup = path.as_os_str().to_owned();
    backup.push(format!(".corrupt-{stamp}"));
    let backup = PathBuf::from(backup);
    std::fs::rename(path, &backup).map_err(|e| e.to_string())?;
    crate::log::warn(
        &format!(
            "phantomchat: {} is unparseable — moved to {}; continuing with an empty base",
            path.display(),
            backup.display()
        ),
        &[("error", json!(error))],
    );
    Ok(Map::new())
}

/// `savePhantomchatPersonaConfig`: put the key in `identity.json` if there is
/// none, then replace `phantomchat.json` atomically at mode 0600.
pub fn save(agent_dir: &Path, data: &SaveChannel) -> Result<PathBuf, String> {
    let path = agent_dir.join(PHANTOMCHAT_FILE);
    std::fs::create_dir_all(agent_dir).map_err(|e| e.to_string())?;
    if !data.nsec.is_empty() {
        identity::create_if_absent(agent_dir, &data.nsec)?;
    }
    let mut body = read_base(&path)?;
    body.remove("nsec");
    body.insert("relays".into(), json!(data.relays));
    body.insert("allowed_npubs".into(), json!(data.allowed_npubs));
    let tofu = data
        .tofu
        .unwrap_or_else(|| body.get("tofu") == Some(&Value::Bool(true)));
    body.remove("tofu");
    if tofu {
        body.insert("tofu".into(), Value::Bool(true));
    }
    let greeted = data
        .greeted
        .clone()
        .unwrap_or_else(|| string_array(body.get("greeted")));
    body.remove("greeted");
    if !greeted.is_empty() {
        body.insert("greeted".into(), json!(greeted));
    }
    let text = serde_json::to_string_pretty(&Value::Object(body)).map_err(|e| e.to_string())?;
    let mut builder = tempfile::Builder::new();
    builder.prefix("phantomchat.json.").suffix(".tmp");
    // Mode 0600 on Unix; deleted on drop when it is not persisted.
    let mut tmp = builder.tempfile_in(agent_dir).map_err(|e| e.to_string())?;
    writeln!(tmp, "{text}").map_err(|e| e.to_string())?;
    tmp.persist(&path).map_err(|e| e.error.to_string())?;
    Ok(path)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn fresh() -> NostrIdentity {
        identity_from_nsec(&identity::encode_nsec(&identity::generate_secret())).unwrap()
    }

    fn data(id: &NostrIdentity) -> SaveChannel {
        SaveChannel {
            nsec: id.nsec.clone(),
            relays: vec!["wss://a.example".into()],
            ..Default::default()
        }
    }

    pub(crate) fn raw(dir: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(dir.join(PHANTOMCHAT_FILE)).unwrap()).unwrap()
    }

    fn put(dir: &Path, body: &str) {
        std::fs::write(dir.join(PHANTOMCHAT_FILE), body).unwrap();
    }

    fn backups(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().contains("phantomchat.json.corrupt-"))
            .collect()
    }

    #[test]
    fn a_save_round_trips_and_keeps_the_key_out_of_the_channel_file() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("lena");
        let (id, owner) = (fresh(), fresh());
        let mut d = data(&id);
        d.allowed_npubs = vec![owner.npub.clone()];
        let path = save(&dir, &d).unwrap();
        assert_eq!(path, dir.join(PHANTOMCHAT_FILE));
        let c = load(&dir).unwrap();
        assert_eq!(c.identity, id);
        assert_eq!(c.relays, d.relays);
        assert_eq!(c.allowed_npubs, d.allowed_npubs);
        assert_eq!(c.allowed_hex, decode_allowed_npubs(&d.allowed_npubs));
        assert!(raw(&dir).get("nsec").is_none());
        assert_eq!(
            identity::read_nsec(&dir.join(identity::IDENTITY_FILE)),
            Some(id.nsec)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let names = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(names, 2, "no tempfile left behind");
    }

    #[test]
    fn a_legacy_key_loads_and_moves_to_identity_json_on_the_next_save() {
        let t = tempfile::tempdir().unwrap();
        let id = fresh();
        put(
            t.path(),
            &json!({"nsec": id.nsec, "relays": [], "allowed_npubs": [], "future_setting": 42})
                .to_string(),
        );
        assert_eq!(load(t.path()).unwrap().identity, id);
        save(t.path(), &data(&id)).unwrap();
        assert!(raw(t.path()).get("nsec").is_none());
        assert_eq!(raw(t.path())["future_setting"], 42);
        assert_eq!(load(t.path()).unwrap().identity, id);
    }

    #[test]
    fn an_omitted_field_keeps_the_file_and_an_empty_one_clears_it() {
        let t = tempfile::tempdir().unwrap();
        let (id, sibling) = (fresh(), fresh());
        let bots = json!([{"name": "kai", "npub": sibling.npub}]);
        put(
            t.path(),
            &json!({"tofu": true, "greeted": ["npub1x"], "group_bots": bots,
                    "relay_npubs": [sibling.npub]})
            .to_string(),
        );
        save(t.path(), &data(&id)).unwrap();
        let r = raw(t.path());
        assert_eq!(r["tofu"], true);
        assert_eq!(r["greeted"], json!(["npub1x"]));
        assert_eq!(r["group_bots"], bots);
        assert_eq!(r["relay_npubs"], json!([sibling.npub]));
        let mut d = data(&id);
        d.tofu = Some(false);
        d.greeted = Some(vec![]);
        save(t.path(), &d).unwrap();
        let r = raw(t.path());
        assert!(r.get("tofu").is_none());
        assert!(r.get("greeted").is_none());
        assert_eq!(r["group_bots"], bots);
    }

    #[test]
    fn missing_relays_fall_back_to_the_default_set() {
        let t = tempfile::tempdir().unwrap();
        let mut d = data(&fresh());
        d.relays.clear();
        save(t.path(), &d).unwrap();
        assert_eq!(load(t.path()).unwrap().relays, DEFAULT_PHANTOMCHAT_RELAYS);
    }

    #[test]
    fn no_file_no_key_a_bad_key_or_bad_json_is_not_a_channel() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(load(t.path()), None);
        for body in [
            r#"{"relays":["wss://a.example"]}"#,
            r#"{"nsec":"not-an-nsec"}"#,
            "{ not json",
        ] {
            put(t.path(), body);
            assert_eq!(load(t.path()), None, "{body}");
        }
        // A bad identity.json key is never replaced by the legacy one.
        put(t.path(), &json!({"nsec": fresh().nsec}).to_string());
        std::fs::write(t.path().join("identity.json"), r#"{"nsec":"nsec1bad"}"#).unwrap();
        assert_eq!(load(t.path()), None);
    }

    #[test]
    fn a_corrupt_file_is_backed_up_byte_for_byte_before_the_save() {
        for corrupt in [
            r#"{"relays": ["wss://a.example"], "allowed_npubs": ["npub1brok"#,
            "[1, 2, 3]",
        ] {
            let t = tempfile::tempdir().unwrap();
            put(t.path(), corrupt);
            save(t.path(), &data(&fresh())).unwrap();
            let b = backups(t.path());
            assert_eq!(b.len(), 1);
            assert_eq!(std::fs::read_to_string(&b[0]).unwrap(), corrupt);
            assert!(load(t.path()).is_some());
        }
        let t = tempfile::tempdir().unwrap();
        save(t.path(), &data(&fresh())).unwrap();
        assert!(backups(t.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_fails_the_save_and_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join(PHANTOMCHAT_FILE);
        let valid = r#"{"allowed_npubs":["npub1ok"]}"#;
        put(t.path(), valid);
        let mode = |m| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(m));
        mode(0o000).unwrap();
        if std::fs::read(&path).is_ok() {
            return; // root ignores the mode bits
        }
        let e = save(t.path(), &data(&fresh())).unwrap_err();
        assert!(e.contains("could not be read"), "{e}");
        assert!(backups(t.path()).is_empty());
        mode(0o644).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), valid);
    }
}
