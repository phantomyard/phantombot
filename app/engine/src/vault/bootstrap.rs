//! The credential part of the CLI's start-up bootstrap (`cliMain.ts`): the
//! one-way import of the legacy plaintext files (`lib/vaultMigrate.ts`), then
//! the launch persona's vault as `loadVaultIntoEnv` reads it (`lib/vault.ts`).
//!
//! TypeScript runs it before every command. Here the first
//! [`super::resolve::host`] of a CLI process runs it, so a command that needs
//! no host still touches nothing. Only a process that came in through
//! `run_native` does it at all ([`enter_cli`]): a unit test or an embedding
//! caller must never import the real `~/.env`.
//!
//! TypeScript injects every value of the launch vault into its environment.
//! Rust injects only the ones that shape how a command resolves
//! ([`shapes_resolution`]); every other value is read from the vault by the
//! code that needs it.

use super::{resolve, store};
use crate::env_file;
use crate::log;
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

static CLI: AtomicBool = AtomicBool::new(false);
static DONE: AtomicBool = AtomicBool::new(false);
/// The names this process injected (`vaultTrackedKeys`).
static INJECTED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// `run_native` marks its process as the CLI.
pub(crate) fn enter_cli() {
    CLI.store(true, Ordering::Relaxed);
}

/// True once per CLI process: the caller runs the bootstrap.
pub(super) fn due() -> bool {
    !cfg!(test) && CLI.load(Ordering::Relaxed) && !DONE.swap(true, Ordering::Relaxed)
}

pub(crate) fn injected() -> BTreeSet<String> {
    INJECTED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The two legacy files, in import order.
struct Legacy {
    user: PathBuf,
    central: PathBuf,
}

/// The legacy plaintext files this host would import, or `None` inside an
/// engine scope: an engine scope's roots are the application's own, the
/// legacy files are the host's: never fold one into the other.
fn legacy_files() -> Option<Legacy> {
    if std::env::var_os(crate::engine_scope::ENV_ENGINE_SCOPE).is_some_and(|v| !v.is_empty()) {
        return None;
    }
    Some(Legacy {
        user: std::env::var_os("PHANTOMBOT_USER_ENV_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::paths::home().join(".env")),
        central: env_file::default_env_file_path(),
    })
}

pub(super) fn run(host: &resolve::Host) {
    let legacy = legacy_files();
    let launch = host.env_persona.as_deref().unwrap_or(&host.default_persona);
    run_for(host, legacy.as_ref(), launch, &resolve::config_path());
}

/// `cliMain.ts`'s start-up bootstrap for the bare `phantombot` launch: the
/// legacy plaintext import, `loadVaultIntoEnv(activePersonaDir)` for `persona`
/// — the launch persona the flags resolved, which `--persona foo` makes
/// something other than `PHANTOMBOT_PERSONA` — and the startup sweeps of that
/// persona's `tmp/` and `scratch/` dirs (`cleanupPersonaTmpDir`,
/// `sweepScratch`). Once per CLI process, best-effort: a failure is logged and
/// the launch carries on.
pub(crate) fn launch(persona: &str) {
    if !due() {
        return;
    }
    match resolve::resolve() {
        Ok(host) => launch_with(
            &host,
            legacy_files().as_ref(),
            persona,
            &resolve::config_path(),
        ),
        Err(error) => crate::log::warn(
            "startup: vault bootstrap failed",
            &[("error", json!(error))],
        ),
    }
}

fn launch_with(host: &resolve::Host, legacy: Option<&Legacy>, persona: &str, host_config: &Path) {
    run_for(host, legacy, persona, host_config);
    let dir = host.personas_dir.join(persona);
    crate::turn::argv_files::cleanup_persona_tmp_dir(&dir, None);
    crate::turn::scratch::sweep_scratch(&dir, None, None);
}

fn run_for(host: &resolve::Host, legacy: Option<&Legacy>, launch: &str, host_config: &Path) {
    if let Some(legacy) = legacy {
        migrate(legacy, &host.personas_dir, &host.default_persona);
    }
    let persona_dir = host.personas_dir.join(launch);
    let Some(Read { values, .. }) = read_all(&persona_dir, host_config) else {
        return;
    };
    // `vault.ts` `noteVaultLoadedPersonaDir`: the provenance resolvers
    // (`config::load`'s `ambient_config_secret`, `get_persona_secret`, …) use
    // it to tell this persona's own injected key from one that must never
    // stand in for another phantom's.
    let persona_dir_str = persona_dir.to_string_lossy().into_owned();
    super::tracking::note_vault_loaded_persona_dir(Some(&persona_dir_str));
    let mut injected = INJECTED.lock().unwrap_or_else(|e| e.into_inner());
    for (name, value) in values {
        // `set_var` panics on these; no process environment can hold them.
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            continue;
        }
        if shapes_resolution(&name) && std::env::var_os(&name).is_none() {
            std::env::set_var(&name, value);
            // `vault.ts` `noteVaultInjection`: remember that this process
            // injected `name` from a VAULT, so a resolver for another persona
            // refuses it instead of treating it as a host-wide shell export.
            super::tracking::track_vault_key(&name);
            injected.insert(name);
        }
    }
}

/// A vault row whose value changes how a command resolves.
fn shapes_resolution(name: &str) -> bool {
    ["PHANTOMBOT_", "XDG_", "BUN_", "NODE_"]
        .iter()
        .any(|p| name.starts_with(p))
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

// ─── vaultMigrate.ts ───────────────────────────────────────────────────────

fn stamp_path(env_path: &Path) -> PathBuf {
    let mut s = env_path.as_os_str().to_owned();
    s.push(".migrated-to-vault");
    PathBuf::from(s)
}

/// `migratePlaintextToVault`: `~/.env` into every persona's vault, then the
/// central file, whose colliding keys lose. Each file is stamped once every
/// value read back, never deleted, and a stamped file is not read again.
fn migrate(legacy: &Legacy, personas_dir: &Path, default_persona: &str) {
    if !legacy.user.exists() && !legacy.central.exists() {
        return;
    }
    let mut personas: Vec<String> = std::fs::read_dir(personas_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    if !personas.iter().any(|p| p == default_persona) {
        personas.push(default_persona.to_string());
    }
    let dirs: Vec<(String, PathBuf)> = personas
        .into_iter()
        .map(|p| {
            let dir = personas_dir.join(&p);
            (p, dir)
        })
        .collect();
    let won = import(&legacy.user, &dirs, &BTreeSet::new(), &USER);
    import(&legacy.central, &dirs, &won, &CENTRAL);
}

struct Wording {
    parse: &'static str,
    open: &'static str,
    done: &'static str,
    failed: &'static str,
}

const USER: Wording = Wording {
    parse: "vault-migrate: could not parse ~/.env — leaving it unimported",
    open: "vault-migrate: could not open vault for ~/.env fan-out — not stamping as imported",
    done: "vault-migrate: fanned ~/.env into all persona vaults",
    failed:
        "vault-migrate: ~/.env read-back failed in at least one persona — not stamping as imported",
};
const CENTRAL: Wording = Wording {
    parse: "vault-migrate: could not parse central .env — leaving it unimported",
    open: "vault-migrate: could not open vault for central fan-out",
    done: "vault-migrate: fanned central .env into all persona vaults",
    failed: "vault-migrate: central .env read-back failed in at least one persona — not stamping as imported",
};

/// One file. Returns the keys it has settled, now or on an earlier start:
/// those win over the next file's. A failed import settles nothing, so the
/// next file may fill the gap.
fn import(
    path: &Path,
    personas: &[(String, PathBuf)],
    skip: &BTreeSet<String>,
    w: &Wording,
) -> BTreeSet<String> {
    let none = BTreeSet::new();
    if !path.exists() {
        return none;
    }
    if stamp_path(path).exists() {
        warn_present(path, true);
        return stamped_keys(path);
    }
    let vars = match env_file::load_env_file(path) {
        Ok(v) => v,
        Err(e) => {
            log::warn(w.parse, &[("error", json!(e))]);
            return none;
        }
    };
    let (dropped, entries): (Vec<_>, Vec<_>) = vars
        .into_iter()
        .partition(|(k, _)| resolve::is_config_owned_mirror(k) || resolve::is_routing_name(k));
    if !dropped.is_empty() {
        let names: Vec<String> = dropped.into_iter().map(|(k, _)| k).collect();
        log::warn(
            &format!(
                "vault-migrate: NOT importing non-secret names from {} — retired config.toml mirrors would override config.toml on every startup, and routing names would let a vault choose which phantom a process is. Set a model with `phantombot /model` or in config.toml; choose a phantom with --persona or the configured default: {}",
                path.display(),
                names.join(", ")
            ),
            &[],
        );
    }
    let mut all_ok = true;
    for (persona, dir) in personas {
        match resolve::open_or_create(dir) {
            Ok(vault) => all_ok &= write_and_verify(&vault, &entries, skip),
            Err(e) => {
                all_ok = false;
                log::warn(w.open, &[("persona", json!(persona)), ("error", json!(e))]);
            }
        }
    }
    if !all_ok {
        log::warn(w.failed, &[]);
    } else if stamp(path, &entries) {
        log::info(
            w.done,
            &[
                ("personaCount", json!(personas.len())),
                ("keyCount", json!(entries.len())),
            ],
        );
        warn_present(path, true);
        return entries.into_iter().map(|(k, _)| k).collect();
    }
    warn_present(path, false);
    none
}

fn write_and_verify(
    vault: &store::Vault,
    entries: &[(String, String)],
    skip: &BTreeSet<String>,
) -> bool {
    let mut all_ok = true;
    for (name, value) in entries.iter().filter(|(n, _)| !skip.contains(n)) {
        match vault.set(name, value).and_then(|()| vault.get(name)) {
            Ok(Some(Ok(back))) if back == *value => {}
            Ok(_) => {
                all_ok = false;
                log::warn(
                    "vault-migrate: read-back mismatch",
                    &[("name", json!(name))],
                );
            }
            Err(e) => {
                all_ok = false;
                log::warn(
                    "vault-migrate: write/read-back failed",
                    &[("name", json!(name)), ("error", json!(e.to_string()))],
                );
            }
        }
    }
    all_ok
}

/// `stampMigrated`: names only, never values, mode 600.
fn stamp(path: &Path, entries: &[(String, String)]) -> bool {
    let mut body = format!(
        "# phantombot: imported into the encrypted persona vaults on {}.\n\
         # This file's plaintext sibling is NO LONGER READ at runtime. It is kept\n\
         # only so you can roll back to an older phantombot. Delete both when you\n\
         # are satisfied; manage secrets with `phantombot vault`.\n",
        crate::js::iso(crate::js::now_ms())
    );
    for (name, _) in entries {
        body.push_str(&format!("# key: {name}\n"));
    }
    let to = stamp_path(path);
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    let written = open
        .open(&to)
        .and_then(|mut f| std::io::Write::write_all(&mut f, body.as_bytes()));
    if let Err(e) = &written {
        log::warn(
            "vault-migrate: could not write migration stamp — will retry next startup",
            &[
                ("path", json!(to.to_string_lossy())),
                ("error", json!(e.to_string())),
            ],
        );
    }
    written.is_ok()
}

/// `stampedKeys`: the `# key: NAME` lines, or none when it cannot be read.
fn stamped_keys(path: &Path) -> BTreeSet<String> {
    let body = std::fs::read(stamp_path(path)).unwrap_or_default();
    String::from_utf8_lossy(&body)
        .split('\n')
        .filter_map(|l| {
            let name = l
                .strip_prefix('#')?
                .trim_start()
                .strip_prefix("key:")?
                .trim();
            (!name.is_empty() && !name.contains(char::is_whitespace)).then(|| name.to_string())
        })
        .collect()
}

fn warn_present(path: &Path, imported: bool) {
    log::warn(
        &format!(
            "DEPRECATED: plaintext env file {} still exists and is NO LONGER READ. {}Manage secrets with `phantombot vault set/get/list`. The file is kept only for rollback — delete it once you are satisfied.",
            path.display(),
            if imported {
                "Its keys were imported into the encrypted persona vaults; edits to it now do NOTHING. "
            } else {
                "It has NOT been imported (see the errors above); its keys are NOT available. "
            }
        ),
        &[],
    );
}

// ─── readAllVaultValues ────────────────────────────────────────────────────

/// What [`read_all`] found.
pub(super) struct Read {
    pub values: Vec<(String, String)>,
    /// The names whose rows do not decrypt.
    pub bad: Vec<String>,
}

/// True the first time `key` is asked about: a vault is read before every
/// spawn, and says what is wrong with it once.
pub(super) fn first_time(key: &str) -> bool {
    static SEEN: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    SEEN.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.to_string())
}

/// A persona's vault values, `None` without a persona directory or a vault
/// that opens. Retired mirrors and routing names are withheld; a mirror whose
/// setting config.toml states is deleted, the rest are kept and named.
pub(super) fn read_all(persona_dir: &Path, host_config: &Path) -> Option<Read> {
    if !persona_dir.exists() {
        return None;
    }
    let vault = resolve::open_or_create(persona_dir).ok()?;
    let mut values = vec![];
    let (mut bad, mut routing, mut orphaned) = (vec![], vec![], vec![]);
    let mut superseded: Vec<(String, String, String)> = vec![];
    // `list` is sorted, so every list below is too.
    for name in vault.list().ok()? {
        if resolve::is_config_owned_mirror(&name) {
            match mirror_setting(&name, persona_dir, host_config) {
                Some((key, value)) => {
                    // Best effort: a row that stays is withheld all the same.
                    let _ = vault.unset(&name);
                    superseded.push((name, key, value));
                }
                None => orphaned.push(name),
            }
        } else if resolve::is_routing_name(&name) {
            routing.push(name);
        } else {
            match vault.get(&name) {
                Ok(Some(Ok(v))) => values.push((name, v)),
                Ok(None) => {}
                _ => bad.push(name),
            }
        }
    }
    let dir = persona_dir.display();
    if first_time(&format!("mirrors\0{dir}\0{superseded:?}\0{orphaned:?}")) {
        warn_mirrors(&superseded, &orphaned);
    }
    if !routing.is_empty() && first_time(&format!("routing\0{dir}\0{routing:?}")) {
        log::warn(
            &format!(
                "vault: ignoring {} in this phantom's vault — a vault cannot choose which phantom a process is (that comes from --persona, the environment phantombot was started in, or the configured default). The row is kept but never loaded.",
                routing.join(", ")
            ),
            &[
                ("keys", json!(routing)),
                ("personaDir", json!(persona_dir.to_string_lossy())),
            ],
        );
    }
    if !bad.is_empty() && first_time(&format!("bad\0{bad:?}")) {
        log::warn(
            &format!(
                "vault: {} undecryptable key{} ({}) — skipped; other secrets loaded normally",
                bad.len(),
                if bad.len() == 1 { "" } else { "s" },
                bad.join(", ")
            ),
            &[("count", json!(bad.len())), ("keys", json!(bad))],
        );
    }
    Some(Read { values, bad })
}

fn warn_mirrors(superseded: &[(String, String, String)], orphaned: &[String]) {
    let total = superseded.len() + orphaned.len();
    if total == 0 {
        return;
    }
    let mut text = format!(
        "vault: withheld {total} retired config.toml mirror{} — these are settings, not secrets, and they outranked config.toml on every startup.",
        if total == 1 { "" } else { "s" }
    );
    for (name, key, value) in superseded {
        text.push_str(&format!(
            "\n  {name}: dropped from the vault; {key} = \"{value}\" now applies."
        ));
    }
    for name in orphaned {
        text.push_str(&format!(
            "\n  {name}: no config.toml setting for it, so the BUILT-IN DEFAULT now applies and the value may change. The vault row is kept (inert) so the old value is still readable with `phantombot vault get` — set it for real with `phantombot harness`, then remove the row."
        ));
    }
    let names: Vec<&String> = superseded.iter().map(|(n, _, _)| n).collect();
    log::warn(
        &text,
        &[("superseded", json!(names)), ("orphaned", json!(orphaned))],
    );
}

/// `configOwnedEnvMirrorSetting`: the config.toml setting a bare mirror name
/// was retired into, from the persona's file, then the host's. A file that
/// cannot be read answers "none", which keeps the row.
fn mirror_setting(name: &str, persona_dir: &Path, host_config: &Path) -> Option<(String, String)> {
    let path = resolve::mirror_home(name)?;
    for file in [&persona_dir.join("config.toml"), host_config] {
        let table = resolve::read_toml(file).ok()?;
        let mut node = table.get("harnesses");
        for segment in path {
            node = node
                .and_then(|n| n.as_table())
                .and_then(|t| t.get(*segment));
        }
        let value = match node {
            Some(toml::Value::Array(a)) => a
                .iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(","),
            Some(toml::Value::String(s)) => crate::js::trim(s).to_string(),
            _ => continue,
        };
        if !value.is_empty() {
            return Some((format!("harnesses.{}", path.join(".")), value));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fix {
        t: tempfile::TempDir,
        legacy: Legacy,
    }

    fn fix(user: Option<&str>, central: Option<&str>) -> Fix {
        let t = tempfile::tempdir().unwrap();
        let legacy = Legacy {
            user: t.path().join(".env"),
            central: t.path().join("central.env"),
        };
        for (p, body) in [(&legacy.user, user), (&legacy.central, central)] {
            if let Some(b) = body {
                std::fs::write(p, b).unwrap();
            }
        }
        for p in ["kai", "lena", ".git"] {
            std::fs::create_dir_all(t.path().join("personas").join(p)).unwrap();
        }
        Fix { t, legacy }
    }

    impl Fix {
        fn dir(&self, p: &str) -> PathBuf {
            self.t.path().join("personas").join(p)
        }
        fn migrate(&self) {
            migrate(&self.legacy, &self.t.path().join("personas"), "kai");
        }
        fn get(&self, p: &str, k: &str) -> Option<String> {
            let v = resolve::open(&self.dir(p))?;
            v.get(k).unwrap().map(|r| r.unwrap())
        }
    }

    #[test]
    fn both_files_reach_every_persona_and_the_user_file_wins() {
        let f = fix(Some("A=user\nB='two words'\n"), Some("A=central\nC=3\n"));
        f.migrate();
        for p in ["kai", "lena"] {
            assert_eq!(f.get(p, "A").as_deref(), Some("user"), "{p}");
            assert_eq!(f.get(p, "B").as_deref(), Some("two words"), "{p}");
            assert_eq!(f.get(p, "C").as_deref(), Some("3"), "{p}");
        }
        assert!(f.legacy.user.exists() && f.legacy.central.exists());
        let stamp = std::fs::read_to_string(stamp_path(&f.legacy.user)).unwrap();
        assert!(stamp.contains("# key: A\n# key: B\n"), "{stamp}");
        assert!(!stamp.contains("user\n") && !stamp.contains("two words"));
        assert!(!f.dir(".git").join("identity.json").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(stamp_path(&f.legacy.user)).unwrap();
            assert_eq!(mode.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn a_stamped_file_never_overwrites_a_later_rotation() {
        let f = fix(Some("A=old\n"), None);
        f.migrate();
        resolve::open(&f.dir("kai"))
            .unwrap()
            .set("A", "rotated")
            .unwrap();
        f.migrate();
        assert_eq!(f.get("kai", "A").as_deref(), Some("rotated"));
    }

    #[test]
    fn the_stamp_still_wins_for_a_central_file_imported_later() {
        let f = fix(Some("A=user\n"), None);
        f.migrate();
        std::fs::write(&f.legacy.central, "A=central\nC=3\n").unwrap();
        f.migrate();
        assert_eq!(f.get("lena", "A").as_deref(), Some("user"));
        assert_eq!(f.get("lena", "C").as_deref(), Some("3"));
    }

    #[test]
    fn one_vault_that_will_not_open_leaves_the_file_unstamped() {
        let f = fix(Some("A=1\n"), None);
        let id = f.dir("lena").join("identity.json");
        std::fs::write(&id, "{ cut off").unwrap();
        f.migrate();
        assert_eq!(f.get("kai", "A").as_deref(), Some("1"));
        assert!(!stamp_path(&f.legacy.user).exists());
        assert_eq!(std::fs::read_to_string(&id).unwrap(), "{ cut off");
    }

    #[test]
    fn settings_and_routing_names_are_not_imported() {
        let f = fix(
            Some("PHANTOMBOT_PRIMARY_MODEL=m\nPHANTOMBOT_PERSONA=x\nKEEP=1\n"),
            None,
        );
        f.migrate();
        let v = resolve::open(&f.dir("kai")).unwrap();
        assert_eq!(v.list().unwrap(), ["KEEP"]);
    }

    #[test]
    fn a_mirror_goes_only_when_config_states_its_setting() {
        let f = fix(None, None);
        let dir = f.dir("kai");
        let v = resolve::open_or_create(&dir).unwrap();
        for (k, val) in [
            ("PHANTOMBOT_HARNESS_CHAIN", "old"),
            ("PHANTOMBOT_PI_BIN", "old"),
            ("PHANTOMBOT_PRIMARY_MODEL_KAI", "old"),
            ("PHANTOMBOT_PERSONA", "lena"),
            ("KEEP", "k"),
        ] {
            v.set(k, val).unwrap();
        }
        drop(v);
        let host = f.t.path().join("config.toml");
        std::fs::write(&host, "[harnesses]\nchain = [\"claude\", \"pi\"]\n").unwrap();
        assert_eq!(
            mirror_setting("PHANTOMBOT_HARNESS_CHAIN", &dir, &host),
            Some(("harnesses.chain".into(), "claude,pi".into()))
        );
        let values = read_all(&dir, &host).unwrap().values;
        assert_eq!(values, [("KEEP".to_string(), "k".to_string())]);
        assert_eq!(
            resolve::open(&dir).unwrap().list().unwrap(),
            [
                "KEEP",
                "PHANTOMBOT_PERSONA",
                "PHANTOMBOT_PI_BIN",
                "PHANTOMBOT_PRIMARY_MODEL_KAI"
            ]
        );
    }

    #[test]
    fn an_unreadable_config_keeps_the_mirror() {
        let f = fix(None, None);
        let dir = f.dir("kai");
        std::fs::write(dir.join("config.toml"), "broken = \n").unwrap();
        let host = f.t.path().join("config.toml");
        std::fs::write(&host, "[harnesses.pi]\nbin = \"pi\"\n").unwrap();
        assert_eq!(mirror_setting("PHANTOMBOT_PI_BIN", &dir, &host), None);
    }

    #[test]
    fn a_read_never_provisions_a_persona() {
        let f = fix(None, None);
        assert!(read_all(&f.dir("nobody"), Path::new("/nonexistent")).is_none());
        assert!(!f.dir("nobody").exists());
    }

    // ─── the bare launch's bootstrap (`cliMain.ts` + `tui::start`) ─────────

    fn host(f: &Fix, default: &str, env_persona: Option<&str>) -> resolve::Host {
        resolve::Host {
            personas_dir: f.t.path().join("personas"),
            default_persona: default.to_string(),
            env_persona: env_persona.map(str::to_string),
        }
    }

    fn host_config(f: &Fix) -> PathBuf {
        let path = f.t.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        path
    }

    /// Removes the probe name from the process environment on drop, pass or
    /// fail: a test must not leak an injected name into its neighbours.
    struct Probe(&'static str);
    impl Drop for Probe {
        fn drop(&mut self) {
            std::env::remove_var(self.0);
        }
    }

    fn set_old_mtime(path: &Path) {
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(26 * 3600);
        let file = std::fs::File::open(path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
    }

    #[test]
    fn launch_loads_the_flags_persona_vault_not_the_env_or_default_one() {
        const NAME: &str = "PHANTOMBOT_LAUNCH_PROBE_A";
        let _probe = Probe(NAME);
        std::env::remove_var(NAME);
        let f = fix(None, None);
        resolve::open_or_create(&f.dir("kai"))
            .unwrap()
            .set(NAME, "kai")
            .unwrap();
        resolve::open_or_create(&f.dir("lena"))
            .unwrap()
            .set(NAME, "lena")
            .unwrap();
        let h = host(&f, "kai", Some("kai"));
        // `phantombot --persona lena`: the flag's persona is loaded, not the
        // env/default one the lazy `resolve::host()` would have picked.
        launch_with(&h, None, "lena", &host_config(&f));
        assert_eq!(std::env::var(NAME).as_deref(), Ok("lena"));
        assert!(injected().contains(NAME));
    }

    #[test]
    fn launch_migrates_the_legacy_plaintext_file_before_reading_the_vault() {
        const NAME: &str = "PHANTOMBOT_LAUNCH_PROBE_B";
        let _probe = Probe(NAME);
        std::env::remove_var(NAME);
        let f = fix(Some(&format!("{NAME}=from-env-file\n")), None);
        let h = host(&f, "kai", None);
        launch_with(&h, Some(&f.legacy), "kai", &host_config(&f));
        assert_eq!(std::env::var(NAME).as_deref(), Ok("from-env-file"));
        assert_eq!(f.get("kai", NAME).as_deref(), Some("from-env-file"));
        assert!(stamp_path(&f.legacy.user).exists());
    }

    #[test]
    fn launch_reaps_stale_persona_tmp_and_scratch_dirs_keeps_fresh_and_foreign() {
        let f = fix(None, None);
        let dir = f.dir("kai");
        let tmp = dir.join("tmp");
        let stale_tmp = tmp.join("phantombot-harness-old");
        let stale_route = tmp.join("phantombot-route-old");
        let fresh_tmp = tmp.join("phantombot-harness-new");
        let foreign = tmp.join("someone-elses-old");
        for p in [&stale_tmp, &stale_route, &fresh_tmp, &foreign] {
            std::fs::create_dir_all(p).unwrap();
        }
        for p in [&stale_tmp, &stale_route, &foreign] {
            set_old_mtime(p);
        }
        let trusted = dir.join("scratch").join("trusted");
        let stale_scratch = trusted.join("conv-old");
        let fresh_scratch = trusted.join("conv-new");
        std::fs::create_dir_all(&stale_scratch).unwrap();
        std::fs::create_dir_all(&fresh_scratch).unwrap();
        set_old_mtime(&stale_scratch);
        let h = host(&f, "kai", None);
        launch_with(&h, None, "kai", &host_config(&f));
        assert!(!stale_tmp.exists(), "stale harness tmp dir reaped");
        assert!(!stale_route.exists(), "stale route tmp dir reaped");
        assert!(fresh_tmp.exists(), "fresh harness tmp dir kept");
        assert!(foreign.exists(), "foreign tmp entry never touched");
        assert!(!stale_scratch.exists(), "stale scratch dir reaped");
        assert!(fresh_scratch.exists(), "fresh scratch dir kept");
    }

    /// A key a launch injected belongs to the launch persona alone: tracked
    /// as vault-injected, and never read as an ambient key for another
    /// phantom's config (the same two-persona reproduction as the review).
    #[test]
    fn a_launched_vault_key_never_serves_another_personas_config() {
        const NAME: &str = "PHANTOMBOT_GEMINI_API_KEY";
        let _serial = crate::vault::tracking::lock_for_testing();
        crate::vault::tracking::reset_vault_tracking_for_testing();
        let _probe = Probe(NAME);
        std::env::remove_var(NAME);
        let base = tempfile::tempdir().unwrap();
        let root = base.path();
        let personas = root.join("data").join("phantombot").join("personas");
        for p in ["kai", "lena"] {
            std::fs::create_dir_all(personas.join(p)).unwrap();
        }
        let cfg_home = root.join("cfg");
        let cfg_dir = cfg_home.join("phantombot");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg_path = cfg_dir.join("config.toml");
        std::fs::write(&cfg_path, "default_persona = \"kai\"\n").unwrap();
        resolve::open_or_create(&personas.join("kai"))
            .unwrap()
            .set(NAME, "kai-key")
            .unwrap();
        let h = resolve::Host {
            personas_dir: personas.clone(),
            default_persona: "kai".to_string(),
            env_persona: None,
        };
        let scope = crate::engine_scope::EngineScope {
            config_home: cfg_home.to_string_lossy().to_string(),
            data_home: root.join("data").to_string_lossy().to_string(),
            state_home: root.join("state").to_string_lossy().to_string(),
            log_sink: None,
            persona: None,
        };
        let (lena, kai) = crate::engine_scope::run_in_engine_scope(scope, || {
            launch_with(&h, None, "kai", &cfg_path);
            (
                crate::config::load(Some("lena")).unwrap(),
                crate::config::load(Some("kai")).unwrap(),
            )
        });
        assert_eq!(std::env::var(NAME).as_deref(), Ok("kai-key"));
        assert!(crate::vault::tracking::is_vault_injected_env_key(NAME));
        assert_eq!(
            lena.embeddings["provider"], "none",
            "lena must not see kai's vault key as ambient"
        );
        assert_eq!(kai.embeddings["provider"], "gemini");
        assert_eq!(kai.embeddings["gemini"]["apiKey"], "kai-key");
    }

    #[test]
    fn launch_reaps_only_the_launch_personas_tmp_dir() {
        let f = fix(None, None);
        let lena_tmp = f.dir("lena").join("tmp").join("phantombot-harness-old");
        std::fs::create_dir_all(&lena_tmp).unwrap();
        set_old_mtime(&lena_tmp);
        let h = host(&f, "kai", None);
        launch_with(&h, None, "kai", &host_config(&f));
        assert!(lena_tmp.exists(), "another persona's tmp dir is not ours");
    }
}
