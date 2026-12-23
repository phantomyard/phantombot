//! The environment a harness spawn starts from (`src/lib/vault.ts`:
//! `harnessSpawnEnv`, `agentSpawnEnv`).
//!
//! TypeScript's daemon writes the persona's vault into its own environment
//! before each spawn. Turns of several personas run on threads here, so every
//! spawn gets its own copy with the same rules applied:
//!
//! - In the daemon and the CLI a value the process was started with wins over
//!   the vault. A vault that does not open leaves the secrets of its last good
//!   read when the last read was this persona's, and none otherwise.
//! - Inside an engine scope the environment is the embedding application's:
//!   the vault wins, a row that does not decrypt withholds the application's
//!   value of that name too, and a vault that does not open refuses the spawn.

use super::bootstrap;
use crate::config::{load, Config};
use crate::engine_scope::{in_engine_scope, scoped_persona};
use crate::log;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

type Env = BTreeMap<String, String>;

/// What one persona's spawns start from.
#[derive(Debug, Clone, PartialEq)]
pub struct SpawnEnv {
    /// Everything, for phantombot's own reads (a provider key).
    pub all: Env,
    /// The names in it that count as vault secrets.
    vault_names: BTreeSet<String>,
}

/// The last vault the daemon read, for the one that stops opening.
struct LastRead {
    dir: PathBuf,
    values: Vec<(String, String)>,
}

static LAST: Mutex<Option<LastRead>> = Mutex::new(None);
static CONFIGS: Mutex<Option<HashMap<String, Config>>> = Mutex::new(None);

/// `cachedConfig` / `cachedPersonaConfig`. A config change restarts the
/// daemon; an engine scope has roots of its own.
fn config(persona: Option<&str>) -> Result<Config, String> {
    let key = format!(
        "{}\0{}\0{}",
        crate::paths::xdg_config_home().display(),
        crate::engine_scope::host_location_env("PHANTOMBOT_CONFIG").unwrap_or_default(),
        persona.unwrap_or_default()
    );
    let hit = |c: &Option<HashMap<String, Config>>| c.as_ref().and_then(|c| c.get(&key).cloned());
    if let Some(config) = hit(&CONFIGS.lock().unwrap_or_else(|e| e.into_inner())) {
        return Ok(config);
    }
    let config = match persona {
        Some(persona) => load::load_for_persona(persona),
        None => load::load(None),
    }
    .map_err(|e| e.to_string())?;
    CONFIGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_default()
        .insert(key, config.clone());
    Ok(config)
}

/// `(await loadConfig()).defaultPersona`, from the cached config.
pub fn default_persona() -> Result<String, String> {
    Ok(config(None)?.default_persona)
}

fn named(persona: Option<&str>) -> Option<String> {
    persona.filter(|p| !p.is_empty()).map(str::to_string)
}

/// `harnessSpawnEnv`. An error refuses the spawn; only an engine scope gives
/// one.
pub fn harness_spawn_env(persona: Option<&str>) -> Result<SpawnEnv, String> {
    let ambient = crate::turn::env::process_env();
    let injected = bootstrap::injected();
    if in_engine_scope() {
        let config = config(None)?;
        let name = named(persona)
            .or_else(scoped_persona)
            .unwrap_or_else(|| config.default_persona.clone());
        return scoped(
            ambient,
            &config.personas_dir.join(&name),
            &config.config_path,
            &name,
        );
    }
    let Ok(config) = config(None) else {
        return Ok(SpawnEnv {
            all: ambient,
            vault_names: injected,
        });
    };
    let name = named(persona)
        .or_else(|| named(ambient.get("PHANTOMBOT_PERSONA").map(String::as_str)))
        .unwrap_or_else(|| config.default_persona.clone());
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    Ok(daemon(
        ambient,
        &injected,
        &config.personas_dir.join(name),
        &config.config_path,
        &mut last,
    ))
}

/// No process environment can hold these.
fn fits(name: &str, value: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0']) && !value.contains('\0')
}

fn daemon(
    mut all: Env,
    injected: &BTreeSet<String>,
    dir: &Path,
    host_config: &Path,
    last: &mut Option<LastRead>,
) -> SpawnEnv {
    // What the start-up bootstrap put there was the launch persona's.
    for name in injected {
        all.remove(name);
    }
    let mut vault_names = injected.clone();
    match bootstrap::read_all(dir, host_config) {
        Some(read) => {
            vault_names.extend(read.bad);
            *last = Some(LastRead {
                dir: dir.to_path_buf(),
                values: read.values,
            });
        }
        None if last.as_ref().is_some_and(|l| l.dir == dir) => {}
        None => *last = None,
    }
    for (name, value) in last.iter().flat_map(|l| &l.values) {
        if fits(name, value) {
            vault_names.insert(name.clone());
            all.entry(name.clone()).or_insert_with(|| value.clone());
        }
    }
    SpawnEnv { all, vault_names }
}

fn scoped(mut all: Env, dir: &Path, host_config: &Path, persona: &str) -> Result<SpawnEnv, String> {
    let read = bootstrap::read_all(dir, host_config).ok_or_else(|| {
        format!(
            "vault: persona '{persona}' has no readable vault (missing persona directory, or the \
             vault cannot be opened); refusing to spawn with the application's credentials. \
             Check the persona name and its identity/vault files."
        )
    })?;
    let mut vault_names = BTreeSet::new();
    for name in read.bad {
        all.remove(&name);
        vault_names.insert(name);
    }
    let mut shadowed = vec![];
    for (name, value) in read.values {
        vault_names.insert(name.clone());
        if !fits(&name, &value) {
            all.remove(&name);
            continue;
        }
        if all
            .insert(name.clone(), value.clone())
            .is_some_and(|v| v != value)
        {
            shadowed.push(name);
        }
    }
    if !shadowed.is_empty() && bootstrap::first_time(&format!("{}\0{shadowed:?}", dir.display())) {
        log::warn(
            &format!(
                "vault: persona '{persona}' vault value overrides the application's environment \
                 for {} (inside an engine the vault wins)",
                shadowed.join(", ")
            ),
            &[("persona", json!(persona)), ("keys", json!(shadowed))],
        );
    }
    Ok(SpawnEnv { all, vault_names })
}

impl SpawnEnv {
    /// `agentSpawnEnv`: what the agent itself gets. With a `[vault] agent_env`
    /// list, only the vault secrets it names.
    pub fn for_agent(&self, persona: Option<&str>) -> Result<Env, String> {
        let name = match named(persona).or_else(scoped_persona) {
            Some(name) => name,
            None => config(None)?.default_persona,
        };
        Ok(self.keep(config(Some(&name))?.vault_agent_env.as_deref()))
    }

    fn keep(&self, allow: Option<&[String]>) -> Env {
        let mut env = self.all.clone();
        if let Some(allow) = allow {
            env.retain(|name, _| !self.vault_names.contains(name) || allow.contains(name));
        }
        env
    }
}

#[cfg(test)]
mod tests {
    use super::super::resolve;
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// A persona directory whose vault holds `rows`.
    fn persona(root: &Path, name: &str, rows: &[(&str, &str)]) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let vault = resolve::open_or_create(&dir).unwrap();
        for (k, v) in rows {
            vault.set(k, v).unwrap();
        }
        dir
    }

    fn unreadable(dir: &Path) {
        std::fs::write(dir.join("identity.json"), "{ cut off").unwrap();
    }

    #[test]
    fn the_daemon_fills_gaps_and_never_mixes_personas() {
        let t = tempfile::tempdir().unwrap();
        let none = t.path().join("config.toml");
        let kai = persona(t.path(), "kai", &[("TOKEN", "kai"), ("SHELL_KEY", "vault")]);
        let lena = persona(t.path(), "lena", &[("OTHER", "lena")]);
        let ambient = env(&[("SHELL_KEY", "shell"), ("PHANTOMBOT_X", "launch")]);
        let injected = BTreeSet::from(["PHANTOMBOT_X".to_string()]);
        let mut last = None;

        let got = daemon(ambient.clone(), &injected, &kai, &none, &mut last);
        assert_eq!(got.all, env(&[("SHELL_KEY", "shell"), ("TOKEN", "kai")]));

        // A `vault set` of the turn before is seen by the next one.
        resolve::open_or_create(&kai)
            .unwrap()
            .set("TOKEN", "new")
            .unwrap();
        let got = daemon(ambient.clone(), &injected, &kai, &none, &mut last);
        assert_eq!(got.all["TOKEN"], "new");

        // The same persona's vault stops opening: its secrets stay.
        unreadable(&kai);
        let got = daemon(ambient.clone(), &injected, &kai, &none, &mut last);
        assert_eq!(got.all["TOKEN"], "new");

        let got = daemon(ambient.clone(), &injected, &lena, &none, &mut last);
        assert_eq!(got.all, env(&[("OTHER", "lena"), ("SHELL_KEY", "shell")]));

        // Another persona was read since: nothing stands in.
        let got = daemon(ambient, &injected, &kai, &none, &mut last);
        assert_eq!(got.all, env(&[("SHELL_KEY", "shell")]));
    }

    #[test]
    fn inside_an_engine_the_vault_wins_or_the_spawn_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let none = t.path().join("config.toml");
        let kai = persona(t.path(), "kai", &[("TOKEN", "kai"), ("BROKEN", "x")]);
        rusqlite::Connection::open(kai.join("vault.sqlite"))
            .unwrap()
            .execute_batch(
                "UPDATE secrets SET ciphertext = x'00112233445566778899aabbccddeeff' \
                 WHERE name = 'BROKEN'",
            )
            .unwrap();
        let ambient = env(&[("TOKEN", "app"), ("BROKEN", "app"), ("PATH", "/bin")]);
        let got = scoped(ambient.clone(), &kai, &none, "kai").unwrap();
        assert_eq!(got.all, env(&[("PATH", "/bin"), ("TOKEN", "kai")]));

        for dir in [t.path().join("typo"), {
            unreadable(&kai);
            kai
        }] {
            let why = scoped(ambient.clone(), &dir, &none, "kai").unwrap_err();
            assert!(why.contains("refusing to spawn"), "{why}");
        }
        assert!(!t.path().join("typo").exists());
    }

    #[test]
    fn an_agent_env_list_withholds_every_other_vault_secret() {
        let spawn = SpawnEnv {
            all: env(&[("A", "1"), ("B", "2"), ("PATH", "/bin")]),
            vault_names: BTreeSet::from(["A".to_string(), "B".to_string()]),
        };
        assert_eq!(spawn.keep(None), spawn.all);
        assert_eq!(
            spawn.keep(Some(&["B".to_string(), "PATH".to_string()])),
            env(&[("B", "2"), ("PATH", "/bin")])
        );
        assert_eq!(spawn.keep(Some(&[])), env(&[("PATH", "/bin")]));
    }
}
