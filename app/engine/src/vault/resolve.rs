//! Which persona's vault a `vault` command opens, and whether Rust may open it.
//!
//! The first [`host`] of a CLI process runs the start-up credential bootstrap
//! ([`super::bootstrap`]) and then resolves again, because the launch vault
//! may hold a value that moves the config or the personas directory.
//!
//! [`host`] and [`Host::target`] answer `None` when the command cannot go on,
//! and leave the reason in [`take_failure`]; `run_native` prints it the way
//! citty prints a thrown error. The reasons are TypeScript's: a config.toml or
//! state.json that will not parse, and an identity.json or vault.sqlite that
//! is there but will not open. An unusable file is never replaced.
//!
//! One is Rust's own: a persona name that is empty, padded, `.`/`..` or holds
//! a path separator is refused, where TypeScript joins it onto the personas
//! directory and creates a persona wherever that lands.
//!
//! What TypeScript's bootstrap also does and Rust leaves out: the persona tmp
//! and scratch sweeps (age-gated housekeeping that every other command, the
//! daemon and provisioning still run).

use super::{bootstrap, identity, store};
use crate::paths;
use std::cell::RefCell;
use std::path::{Path, PathBuf};

/// The retired config.toml mirrors and the `[harnesses]` setting each became
/// (`CONFIG_OWNED_ENV_MIRROR_HOMES`).
const CONFIG_OWNED_MIRRORS: [(&str, &[&str]); 11] = [
    ("PHANTOMBOT_HARNESS_CHAIN", &["chain"]),
    ("PHANTOMBOT_CLAUDE_BIN", &["claude", "bin"]),
    ("PHANTOMBOT_CLAUDE_MODEL", &["claude", "model"]),
    (
        "PHANTOMBOT_CLAUDE_FALLBACK_MODEL",
        &["claude", "fallback_model"],
    ),
    ("PHANTOMBOT_CODEX_BIN", &["codex", "bin"]),
    ("PHANTOMBOT_CODEX_MODEL", &["codex", "model"]),
    ("PHANTOMBOT_PI_BIN", &["pi", "bin"]),
    ("PHANTOMBOT_PI_PROVIDER", &["pi", "routing", "provider"]),
    (
        "PHANTOMBOT_PRIMARY_MODEL",
        &["pi", "routing", "primary_model"],
    ),
    ("PHANTOMBOT_IMAGE_MODEL", &["pi", "routing", "image_model"]),
    (
        "PHANTOMBOT_CODING_MODEL",
        &["pi", "routing", "coding_model"],
    ),
];

/// The setting a bare mirror name was retired into. A per-persona
/// `_<PERSONA>` name has none.
pub(super) fn mirror_home(name: &str) -> Option<&'static [&'static str]> {
    CONFIG_OWNED_MIRRORS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, p)| *p)
}

/// `ROUTING_ENV_NAMES`.
pub const ROUTING_NAMES: [&str; 2] = ["PHANTOMBOT_PERSONA", "PHANTOMBOT_DEFAULT_PERSONA"];

/// `isConfigOwnedEnvMirror`.
pub fn is_config_owned_mirror(name: &str) -> bool {
    CONFIG_OWNED_MIRRORS
        .iter()
        .any(|(base, _)| name == *base || name.starts_with(&format!("{base}_")))
}

pub fn is_routing_name(name: &str) -> bool {
    ROUTING_NAMES.contains(&name)
}

/// An env value; set wins even when empty, as `process.env.X ?? default` does.
fn env(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// The host config.toml.
pub(super) fn config_path() -> PathBuf {
    env("PHANTOMBOT_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            paths::xdg_config_home()
                .join("phantombot")
                .join("config.toml")
        })
}

/// `tryReadToml`: missing = empty, anything else unreadable or unparseable is
/// the error TypeScript throws.
pub(super) fn read_toml(path: &Path) -> Result<toml::Table, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => text
            .parse::<toml::Table>()
            .map_err(|e| toml_error(&text, &e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(e) => Err(format!("{e}: {}", path.display())),
    }
}

/// smol-toml's `TomlError` layout: the reason, then the line with a caret and
/// its neighbours. The reason itself is this parser's wording.
fn toml_error(text: &str, e: &toml::de::Error) -> String {
    let at = e.span().map_or(0, |s| s.start).min(text.len());
    let before = String::from_utf8_lossy(&text.as_bytes()[..at]).into_owned();
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    let width = (line + 1).to_string().len();
    let mut out = format!("Invalid TOML document: {}\n\n", e.message());
    for (i, l) in text.lines().enumerate().map(|(i, l)| (i + 1, l)) {
        if i.abs_diff(line) > 1 || l.is_empty() {
            continue;
        }
        out.push_str(&format!("{i:<width$}:  {l}\n"));
        if i == line {
            out.push_str(&format!("{}^\n", " ".repeat(width + column + 2)));
        }
    }
    out
}

/// `asString(toml[key])`.
fn toml_string(t: &toml::Table, key: &str) -> Option<String> {
    t.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

thread_local! {
    /// Per thread: a command runs on one, and a long-lived process answers
    /// for several at once.
    static FAILURE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Records why the command cannot go on.
pub(crate) fn fail(why: String) {
    FAILURE.set(Some(why));
}

/// [`fail`] for a command handler: the exit code that means "could not go on".
pub(crate) fn stopped(why: impl std::fmt::Display) -> i32 {
    fail(why.to_string());
    i32::MIN
}

/// The recorded reason, once.
pub(crate) fn take_failure() -> Option<String> {
    FAILURE.take()
}

pub(crate) fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\'])
        && crate::js::trim(name) == name
}

fn bad_name(name: &str) -> String {
    format!("invalid persona name: {name:?}")
}

/// [`plain_name`], with the refusal recorded.
pub(crate) fn check_name(name: &str) -> Option<()> {
    if plain_name(name) {
        return Some(());
    }
    fail(bad_name(name));
    None
}

/// The host paths, personas and config layers a command resolves from.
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
    /// `PHANTOMBOT_PERSONA`, then the default), created on first use
    /// as `openPersonaVault` does.
    pub fn target(&self, explicit_persona: Option<&str>) -> Option<store::Vault> {
        let target = explicit_persona
            .or(self.env_persona.as_deref())
            .unwrap_or(&self.default_persona);
        check_name(target)?;
        open_or_create(&self.personas_dir.join(target))
            .map_err(fail)
            .ok()
    }
}

/// The host this process runs on; the first call of a CLI process also runs
/// the start-up bootstrap. See the module docs for `None`.
pub fn host() -> Option<Host> {
    let bootstrap = bootstrap::due();
    let mut host = resolve();
    if bootstrap {
        match &host {
            Ok(h) => {
                bootstrap::run(h);
                host = resolve();
            }
            Err(e) => crate::log::warn(
                "startup: vault bootstrap failed",
                &[("error", serde_json::json!(e))],
            ),
        }
    }
    host.map_err(fail).ok()
}

fn resolve() -> Result<Host, String> {
    let data = paths::xdg_data_home().join("phantombot");
    let global = read_toml(&config_path())?;
    let state_path = env("PHANTOMBOT_STATE")
        .map(PathBuf::from)
        .unwrap_or_else(|| data.join("state.json"));
    let state = crate::state::load_state_in(&state_path)?;
    let personas_dir = env("PHANTOMBOT_PERSONAS_DIR")
        .or_else(|| toml_string(&global, "personas_dir"))
        .map(PathBuf::from)
        .unwrap_or_else(|| data.join("personas"));
    let default_persona = env("PHANTOMBOT_DEFAULT_PERSONA")
        .or(state.default_persona)
        .or_else(|| toml_string(&global, "default_persona"))
        .unwrap_or_else(|| "phantom".into());
    let env_persona = env("PHANTOMBOT_PERSONA").filter(|p| !p.is_empty());
    for name in [Some(&default_persona), env_persona.as_ref()]
        .into_iter()
        .flatten()
    {
        if !plain_name(name) {
            return Err(bad_name(name));
        }
    }
    // loadConfig also reads the default persona's own layer.
    let default_layer = read_toml(&personas_dir.join(&default_persona).join("config.toml"))?;
    Ok(Host {
        personas_dir,
        default_persona,
        env_persona,
        global,
        default_layer,
    })
}

/// `openPersonaVault`: the persona's vault, with identity.json and
/// vault.sqlite created if missing. An identity that is there but unreadable
/// is an error and stays as it is.
pub(crate) fn open_or_create(persona_dir: &Path) -> Result<store::Vault, String> {
    let sandboxed = std::env::var_os("PHANTOMBOT_SECURITY_SESSION").is_some();
    open_or_create_unless(sandboxed, persona_dir)
}

fn open_or_create_unless(sandboxed: bool, persona_dir: &Path) -> Result<store::Vault, String> {
    if sandboxed {
        return open(persona_dir)
            .ok_or_else(|| "the persona's vault is not readable from this session".to_string());
    }
    crate::test_guard::assert_test_writable(
        &store::vault_path(persona_dir).to_string_lossy(),
        "a persona vault",
    )?;
    let secret = identity::get_or_create(persona_dir)?;
    store::Vault::open_or_create(persona_dir, &secret).map_err(|e| e.to_string())
}

/// The vault when identity.json and vault.sqlite both exist; creates neither.
pub(crate) fn open(persona_dir: &Path) -> Option<store::Vault> {
    let secret = identity::read_secret(persona_dir)?;
    if !store::vault_path(persona_dir).is_file() {
        return None;
    }
    store::Vault::open_existing(persona_dir, &secret).ok()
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
    fn a_first_use_creates_the_vault_and_a_reopen_reads_it_back() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("fresh");
        assert!(open(&dir).is_none());
        assert!(!dir.exists(), "a read never provisions a persona");
        let vault = open_or_create_unless(false, &dir).unwrap();
        vault.set("API_KEY", "v1").unwrap();
        drop(vault);
        let again = open(&dir).unwrap();
        assert_eq!(again.get("API_KEY").unwrap().unwrap().unwrap(), "v1");
        drop(again);
        let same = open_or_create_unless(false, &dir).unwrap();
        assert_eq!(same.list().unwrap(), ["API_KEY"]);
    }

    #[test]
    fn a_sandboxed_session_never_creates_an_identity() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("hidden");
        assert!(open_or_create_unless(true, &dir).is_err());
        assert!(!dir.exists());
    }

    #[test]
    fn an_unreadable_identity_opens_nothing_and_keeps_the_vault() {
        let t = tempfile::tempdir().unwrap();
        open_or_create_unless(false, t.path()).unwrap();
        let id = t.path().join(identity::IDENTITY_FILE);
        std::fs::write(&id, "{ cut off").unwrap();
        let before = std::fs::read(store::vault_path(t.path())).unwrap();
        assert!(open_or_create_unless(false, t.path()).is_err());
        assert_eq!(std::fs::read_to_string(&id).unwrap(), "{ cut off");
        assert_eq!(std::fs::read(store::vault_path(t.path())).unwrap(), before);
    }

    #[test]
    fn a_config_error_points_at_the_line() {
        let text = "a = 1\nb = \nc = 3\n";
        let e = text.parse::<toml::Table>().unwrap_err();
        let msg = toml_error(text, &e);
        assert!(msg.starts_with("Invalid TOML document: "), "{msg}");
        assert!(msg.contains("\n\n1:  a = 1\n2:  b = \n"), "{msg}");
        assert!(msg.ends_with("^\n3:  c = 3\n"), "{msg}");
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
