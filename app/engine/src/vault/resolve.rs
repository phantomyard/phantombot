//! Which persona's vault a `vault` command opens, and whether Rust may open it.
//!
//! The TypeScript CLI does a start-up bootstrap before every vault command
//! (`cliMain.ts`): `loadConfig`, the one-way plaintext import
//! (`migratePlaintextToVault`), then `loadVaultIntoEnv` for the LAUNCH persona,
//! which can evict retired config mirrors from that vault, create its
//! identity.json and vault.sqlite, and inject its values into the environment
//! the command then resolves its own persona from. The command then opens the
//! TARGET persona's vault, creating it (and the identity) if needed.
//!
//! Rust does none of those writes. [`resolve`] answers `None` (the command
//! goes to TypeScript) whenever the bootstrap or the open could change
//! anything or would answer differently:
//!
//! - an engine-scope marker or test-isolation root is set;
//! - a host location env var is set but empty, or not UTF-8;
//! - config.toml (host or default persona) or state.json will not parse, or
//!   names the default persona / personas dir with something not a string;
//! - a legacy plaintext env file exists (`~/.env` or the central one), so the
//!   import, or at least its warning, would run;
//! - a persona name is empty, padded, `.`/`..` or holds a path separator;
//! - the launch persona's directory exists and its identity or vault is
//!   missing or unreadable, or the vault holds a row TypeScript would warn
//!   about, evict or withhold (undecryptable, retired mirror, routing name),
//!   or one whose injection would change how the command resolves (a
//!   `PHANTOMBOT_*`, `XDG_*`, home or temp variable not already set);
//! - the target persona's identity.json or vault.sqlite is missing or
//!   unreadable.
//!
//! What TypeScript's bootstrap also does and Rust leaves out: the persona tmp
//! and scratch sweeps (age-gated housekeeping that every other command, the
//! daemon and provisioning still run).

use super::{identity, store};
use crate::paths;
use std::path::{Path, PathBuf};

/// The retired config.toml mirrors (`CONFIG_OWNED_ENV_MIRROR_HOMES` keys).
const CONFIG_OWNED_MIRRORS: [&str; 11] = [
    "PHANTOMBOT_HARNESS_CHAIN",
    "PHANTOMBOT_CLAUDE_BIN",
    "PHANTOMBOT_CLAUDE_MODEL",
    "PHANTOMBOT_CLAUDE_FALLBACK_MODEL",
    "PHANTOMBOT_CODEX_BIN",
    "PHANTOMBOT_CODEX_MODEL",
    "PHANTOMBOT_PI_BIN",
    "PHANTOMBOT_PI_PROVIDER",
    "PHANTOMBOT_PRIMARY_MODEL",
    "PHANTOMBOT_IMAGE_MODEL",
    "PHANTOMBOT_CODING_MODEL",
];

/// `ROUTING_ENV_NAMES`.
pub const ROUTING_NAMES: [&str; 2] = ["PHANTOMBOT_PERSONA", "PHANTOMBOT_DEFAULT_PERSONA"];

/// `isConfigOwnedEnvMirror`.
pub fn is_config_owned_mirror(name: &str) -> bool {
    CONFIG_OWNED_MIRRORS
        .iter()
        .any(|base| name == *base || name.starts_with(&format!("{base}_")))
}

pub fn is_routing_name(name: &str) -> bool {
    ROUTING_NAMES.contains(&name)
}

/// Host locations the TypeScript resolution reads with `hostLocationEnv`, or
/// `process.env.X ?? default`: set wins even when empty.
const HOST_LOCATIONS: [&str; 6] = [
    "PHANTOMBOT_CONFIG",
    "PHANTOMBOT_PERSONAS_DIR",
    "PHANTOMBOT_DEFAULT_PERSONA",
    "PHANTOMBOT_STATE",
    "PHANTOMBOT_USER_ENV_FILE",
    "PHANTOMBOT_ENV_FILE",
];

/// A vault row the bootstrap would inject that could change the answer.
fn shapes_resolution(name: &str) -> bool {
    name.starts_with("PHANTOMBOT_")
        || name.starts_with("XDG_")
        || name.starts_with("BUN_")
        || name.starts_with("NODE_")
        || matches!(
            name.to_ascii_uppercase().as_str(),
            "HOME"
                | "USERPROFILE"
                | "TMPDIR"
                | "TEMP"
                | "TMP"
                | "APPDATA"
                | "LOCALAPPDATA"
                | "PATH"
        )
}

/// A UTF-8 env value; `Err` when set but unusable here.
fn env(name: &str) -> Result<Option<String>, ()> {
    match std::env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(()),
    }
}

/// `tryReadToml` / `readConfigToml`: missing = empty, anything else unreadable
/// or unparseable = not ours.
fn read_toml(path: &Path) -> Option<toml::Table> {
    match std::fs::read_to_string(path) {
        Ok(text) => text.parse::<toml::Table>().ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(toml::Table::new()),
        Err(_) => None,
    }
}

/// `asString(toml[key])`, refusing an empty string (an empty personas dir or
/// persona would make TypeScript resolve a relative or parent path).
fn toml_string(t: &toml::Table, key: &str) -> Result<Option<String>, ()> {
    match t.get(key) {
        Some(toml::Value::String(s)) if s.is_empty() => Err(()),
        Some(toml::Value::String(s)) => Ok(Some(s.clone())),
        _ => Ok(None),
    }
}

pub(crate) fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\'])
        && crate::js::trim(name) == name
}

/// The resolution after a bootstrap Rust has proven inert.
pub struct Host {
    pub(crate) personas_dir: PathBuf,
    pub(crate) default_persona: String,
    pub(crate) env_persona: Option<String>,
    /// The host config.toml, parsed (empty when missing).
    pub(crate) global: toml::Table,
    /// The default persona's own config.toml layer, parsed (empty when missing).
    pub(crate) default_layer: toml::Table,
}

impl Host {
    /// The target vault for `--persona` (`resolvePersona`: flag, then
    /// `PHANTOMBOT_PERSONA`, then the default), when Rust may open it as-is.
    pub fn target(&self, explicit_persona: Option<&str>) -> Option<store::Vault> {
        let target = explicit_persona
            .or(self.env_persona.as_deref())
            .unwrap_or(&self.default_persona);
        if !plain_name(target) {
            return None;
        }
        open(&self.personas_dir.join(target))
    }
}

/// `Some` when TypeScript's start-up bootstrap would change nothing on disk,
/// print nothing, and leave the environment the command resolves from as it
/// is; see the module docs.
pub fn host() -> Option<Host> {
    if std::env::var_os("PHANTOMBOT_ENGINE_SCOPE").is_some()
        || std::env::var_os("PHANTOMBOT_TEST_ISOLATION_ROOT").is_some()
    {
        return None;
    }
    let mut host = std::collections::HashMap::new();
    for name in HOST_LOCATIONS {
        match env(name).ok()? {
            Some(v) if v.is_empty() => return None,
            Some(v) => {
                host.insert(name, v);
            }
            None => {}
        }
    }
    let config_home = paths::xdg_config_home();
    let data_home = paths::xdg_data_home();

    let config_path = host
        .get("PHANTOMBOT_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| config_home.join("phantombot").join("config.toml"));
    let global = read_toml(&config_path)?;

    let state_path = host
        .get("PHANTOMBOT_STATE")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_home.join("phantombot").join("state.json"));
    let state_default = match std::fs::read_to_string(&state_path) {
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text).ok()? {
            serde_json::Value::Object(o) => match o.get("default_persona") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(s)) => Some(s.clone()),
                Some(_) => return None,
            },
            _ => None,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return None,
    };

    let personas_dir = match host.get("PHANTOMBOT_PERSONAS_DIR") {
        Some(d) => PathBuf::from(d),
        None => toml_string(&global, "personas_dir")
            .ok()?
            .map(PathBuf::from)
            .unwrap_or_else(|| data_home.join("phantombot").join("personas")),
    };
    let default_persona = match host.get("PHANTOMBOT_DEFAULT_PERSONA") {
        Some(p) => p.clone(),
        None => match state_default {
            Some(p) => p,
            None => toml_string(&global, "default_persona")
                .ok()?
                .unwrap_or_else(|| "phantom".into()),
        },
    };
    if !plain_name(&default_persona) {
        return None;
    }
    // loadConfig also reads the default persona's own layer.
    let default_layer = read_toml(&personas_dir.join(&default_persona).join("config.toml"))?;

    let user_env = host
        .get("PHANTOMBOT_USER_ENV_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::home().join(".env"));
    let central_env = host
        .get("PHANTOMBOT_ENV_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| config_home.join("phantombot").join(".env"));
    if exists_or_unknown(&user_env) || exists_or_unknown(&central_env) {
        return None;
    }

    let env_persona = env("PHANTOMBOT_PERSONA").ok()?.filter(|p| !p.is_empty());
    if let Some(p) = &env_persona {
        if !plain_name(p) {
            return None;
        }
    }
    let launch = env_persona.as_deref().unwrap_or(&default_persona);
    let launch_dir = personas_dir.join(launch);
    match std::fs::metadata(&launch_dir) {
        Ok(_) => {
            if !launch_vault_is_inert(&launch_dir)? {
                return None;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    Some(Host {
        personas_dir,
        default_persona,
        env_persona,
        global,
        default_layer,
    })
}

/// `existsSync`, with "cannot tell" counted as present (TypeScript decides).
fn exists_or_unknown(p: &Path) -> bool {
    match std::fs::symlink_metadata(p) {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

pub(crate) fn open(persona_dir: &Path) -> Option<store::Vault> {
    let secret = identity::read_secret(persona_dir)?;
    if !store::vault_path(persona_dir).is_file() {
        return None;
    }
    store::Vault::open_existing(persona_dir, &secret).ok()
}

/// `Some(true)` when `loadVaultIntoEnv` on this persona would only inject
/// values that cannot affect the command; `None` when it would write, warn,
/// or could not be judged.
fn launch_vault_is_inert(dir: &Path) -> Option<bool> {
    let vault = open(dir)?;
    for name in vault.list().ok()? {
        if is_config_owned_mirror(&name) || is_routing_name(&name) {
            return Some(false);
        }
        if vault.get(&name).ok()??.is_err() {
            return Some(false);
        }
        if shapes_resolution(&name) && std::env::var_os(&name).is_none() {
            return Some(false);
        }
    }
    Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_and_routing_names_match_config_ts() {
        assert!(is_config_owned_mirror("PHANTOMBOT_PRIMARY_MODEL"));
        assert!(is_config_owned_mirror("PHANTOMBOT_PRIMARY_MODEL_KAI"));
        assert!(!is_config_owned_mirror("PHANTOMBOT_PRIMARY_MODELX"));
        assert!(!is_config_owned_mirror("GITHUB_TOKEN"));
        assert!(is_routing_name("PHANTOMBOT_PERSONA"));
        assert!(!is_routing_name("PHANTOMBOT_PERSONA_KAI"));
    }

    #[test]
    fn only_plain_persona_names() {
        for ok in ["kai", "robbie-2", "a.b"] {
            assert!(plain_name(ok), "{ok}");
        }
        for bad in ["", ".", "..", "a/b", "a\\b", " kai", "kai "] {
            assert!(!plain_name(bad), "{bad:?}");
        }
    }
}
