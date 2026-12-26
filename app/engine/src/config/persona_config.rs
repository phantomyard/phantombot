//! Per-persona config layering (`src/lib/personaConfig.ts`) and the harness
//! write-target resolver (`src/lib/harnessWriteTarget.ts`).
//!
//! One phantombot process serves every persona on the host. Host-wide knobs
//! live in `<config-home>/phantombot/config.toml`; a persona's own settings
//! live in `<personas-root>/<persona>/config.toml`. Reads are a per-key deep
//! merge with the persona file winning; env vars still outrank both (applied
//! later in the config loader).
//!
//! Writes follow the read rule backwards (`resolve_persona_write_target`):
//! a persona file that exists and is non-empty is written; otherwise the
//! global file keeps its historical shape. Harness writes are stricter
//! (`resolve_harness_write_target`): a NON-DEFAULT persona always gets its
//! own `config.toml` materialised on first write, because `[harnesses.pi.
//! routing]` written globally would be inherited by every other persona.
//!
//! Migration (`migrate_persona_config`) is copy-never-delete, additive and
//! idempotent: persona-scoped keys are seeded into a missing/partial persona
//! file, existing keys are never overwritten, and the global file is left
//! byte-identical so a rollback to an older binary keeps working.
//!
//! Ordering note: `toml::Table` without `preserve_order` iterates keys
//! alphabetically, so reported `keys`/`added` lists are sorted by key while
//! TypeScript reports insertion order. The written TOML is equivalent.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use toml::{Table, Value};

/// Top-level config keys that describe ONE persona rather than the host.
/// Used only by migration, to decide what to seed a fresh persona file with.
/// The READ path is not restricted to this list: any key in a persona's
/// `config.toml` overrides the global one.
pub const PERSONA_SCOPED_KEYS: &[&str] = &[
    "channels",
    "voice",
    "harnesses",
    "telegram_streaming",
    "chattiness",
    "retrieval",
    "durable_facts",
];

/// Keys that belong to the HOST and must never be taken from a persona file:
/// a persona cannot elect itself default, change the release ring, relocate
/// the personas root, or repoint the shared memory database.
pub const HOST_ONLY_KEYS: &[&str] = &[
    "default_persona",
    "autostart_personas",
    "autostart_modes",
    "update_channel",
    "personas_dir",
    "memory_db",
];

/// Drop host-level keys from a persona layer. Returns a new table.
pub fn strip_host_only_keys(toml: Table) -> Table {
    let mut out = Table::new();
    for (k, v) in toml {
        if HOST_ONLY_KEYS.contains(&k.as_str()) {
            crate::log::warn(
                "personaConfig: ignoring host-level key in persona config.toml",
                &[("key", serde_json::Value::String(k))],
            );
            continue;
        }
        out.insert(k, v);
    }
    out
}

/// Path to a persona's own config file.
pub fn persona_config_path(personas_dir: &Path, persona: &str) -> PathBuf {
    personas_dir.join(persona).join("config.toml")
}

/// `readConfigToml`: read + parse; a missing file reads as `{}`, any other
/// read or parse failure is an error.
pub fn read_config_toml(path: &Path) -> io::Result<Table> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Table::new()),
        Err(e) => return Err(e),
    };
    content
        .parse::<Table>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// `writeConfigToml`: mkdir parents, write `<toml>\n`.
pub fn write_config_toml(path: &Path, data: &Table) -> io::Result<()> {
    crate::test_guard::assert_test_writable(&path.to_string_lossy(), "config.toml")
        .map_err(io::Error::other)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = toml::to_string(data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    std::fs::write(path, format!("{text}\n"))
}

/// `updateConfigToml` (lib/configWriter.ts): read, mutate, write back.
/// Round-tripping through `toml::to_string` drops comments, as in TypeScript.
pub fn update_config_toml(path: &Path, mutator: impl FnOnce(&mut Table)) -> io::Result<()> {
    let mut current = read_config_toml(path)?;
    mutator(&mut current);
    write_config_toml(path, &current)
}

/// `setIn`: set a nested key path, creating intermediate tables as needed.
/// A non-table intermediate is replaced by a fresh table.
pub fn set_in(root: &mut Table, path: &[&str], value: Value) {
    let Some((last, prefix)) = path.split_last() else {
        return;
    };
    let mut cur = root;
    for key in prefix {
        if !matches!(cur.get(*key), Some(Value::Table(_))) {
            cur.insert((*key).to_string(), Value::Table(Table::new()));
        }
        cur = match cur.get_mut(*key) {
            Some(Value::Table(t)) => t,
            _ => return,
        };
    }
    cur.insert((*last).to_string(), value);
}

/// `getIn`: a nested value, or `None` when any segment is missing.
pub fn get_in<'a>(root: &'a Table, path: &[&str]) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    let mut cur = root.get(*first)?;
    for key in rest {
        cur = match cur {
            Value::Table(t) => t.get(*key)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// `getIn` for mutation; `None` when any segment is missing or not a table.
pub fn get_in_mut<'a>(root: &'a mut Table, path: &[&str]) -> Option<&'a mut Value> {
    let (first, rest) = path.split_first()?;
    let mut cur = root.get_mut(*first)?;
    for key in rest {
        cur = match cur {
            Value::Table(t) => t.get_mut(*key)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// `readPersonaToml`: read a persona's config.toml. A missing file reads as `{}`.
pub fn read_persona_toml(personas_dir: &Path, persona: &str) -> io::Result<Table> {
    read_config_toml(&persona_config_path(personas_dir, persona))
}

/// Deep per-key merge: `override_` wins; tables recurse; arrays and scalars
/// replace wholesale. Neither input is mutated.
pub fn merge_toml(base: &Table, override_: &Table) -> Table {
    let mut out = base.clone();
    for (key, value) in override_ {
        let merged = match (out.get(key), value) {
            (Some(Value::Table(prev)), Value::Table(next)) => Value::Table(merge_toml(prev, next)),
            _ => value.clone(),
        };
        out.insert(key.clone(), merged);
    }
    out
}

/// Which file a per-persona setting is written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonaWriteScope {
    /// `<persona>/config.toml` exists (or is forced): it outranks the global file.
    Persona,
    /// No persona file yet: the global file keeps its historical shape.
    Global,
}

impl PersonaWriteScope {
    pub fn as_str(self) -> &'static str {
        match self {
            PersonaWriteScope::Persona => "persona",
            PersonaWriteScope::Global => "global",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonaWriteTarget {
    pub path: PathBuf,
    pub scope: PersonaWriteScope,
}

/// The read rule backwards: a persona file that exists and is NON-EMPTY wins
/// the read, so a write must land there; otherwise write the global file.
pub fn resolve_persona_write_target(
    config_path: &Path,
    personas_dir: &Path,
    persona: &str,
) -> io::Result<PersonaWriteTarget> {
    let path = persona_config_path(personas_dir, persona);
    let existing = read_config_toml(&path)?;
    if !existing.is_empty() {
        return Ok(PersonaWriteTarget {
            path,
            scope: PersonaWriteScope::Persona,
        });
    }
    Ok(PersonaWriteTarget {
        path: config_path.to_path_buf(),
        scope: PersonaWriteScope::Global,
    })
}

/// Fill in only what `existing` does not already say. Recurses into tables;
/// never overwrites a value the persona file already has. Returns the merged
/// table and the TOP-LEVEL keys that gained something.
pub fn seed_missing(existing: &Table, seed: &Table) -> (Table, Vec<String>) {
    let mut added = Vec::new();
    let mut merged = existing.clone();
    for (key, value) in seed {
        match (merged.get(key), value) {
            (None, _) => {
                merged.insert(key.clone(), value.clone());
                added.push(key.clone());
            }
            (Some(Value::Table(prev)), Value::Table(next)) => {
                let (sub_merged, sub_added) = seed_missing(prev, next);
                if !sub_added.is_empty() {
                    merged.insert(key.clone(), Value::Table(sub_merged));
                    added.push(key.clone());
                }
            }
            // Scalar or array already present: the persona file wins, untouched.
            _ => {}
        }
    }
    (merged, added)
}

pub struct MigratePersonaConfigInput<'a> {
    pub personas_dir: &'a Path,
    pub persona: &'a str,
    /// Parsed contents of the global config.toml.
    pub global_toml: &'a Table,
    /// True when `persona` is the host's default persona.
    pub is_default: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrateSkipReason {
    Exists,
    NothingToCopy,
}

impl MigrateSkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            MigrateSkipReason::Exists => "exists",
            MigrateSkipReason::NothingToCopy => "nothing-to-copy",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigratePersonaConfigResult {
    NotMigrated { reason: MigrateSkipReason },
    Migrated { keys: Vec<String>, path: PathBuf },
}

/// Build the seed from the global file: persona-scoped keys, with the
/// legacy routing tables translated (`channels.telegram.personas` → own
/// account; `harnesses.personas` → own chain) and dropped.
fn build_seed(global_toml: &Table, persona: &str, is_default: bool) -> Table {
    let mut seed = Table::new();
    for key in PERSONA_SCOPED_KEYS {
        if let Some(value) = global_toml.get(*key) {
            seed.insert((*key).to_string(), value.clone());
        }
    }

    // `[channels.telegram.personas]` is a routing table for the OLD layout.
    // The persona takes its OWN entry as its `[channels.telegram]`; the table
    // itself is dropped.
    let mut channels_empty = false;
    if let Some(Value::Table(channels)) = seed.get_mut("channels") {
        if let Some(Value::Table(telegram)) = channels.get("telegram") {
            let table = match telegram.get("personas") {
                Some(Value::Table(t)) => Some(t),
                _ => None,
            };
            let own = table.and_then(|t| t.get(persona)).cloned();
            let mut own_account = telegram.clone();
            own_account.remove("personas");
            let own_non_empty = match &own {
                Some(Value::Table(t)) => !t.is_empty(),
                _ => false,
            };
            let replacement: Option<Table> = if is_default {
                // The unsuffixed host account remains authoritative when
                // present; older hosts stored the default persona only in the
                // legacy table, so translate that matching entry.
                if !own_account.is_empty() {
                    Some(own_account)
                } else if let Some(Value::Table(own_t)) = &own {
                    own_non_empty.then(|| own_t.clone())
                } else {
                    None
                }
            } else if let Some(Value::Table(own_t)) = &own {
                own_non_empty.then(|| own_t.clone())
            } else {
                // A non-default persona with no bot of its own inherits
                // nothing from the default persona's Telegram block.
                None
            };
            match replacement {
                Some(t) => {
                    channels.insert("telegram".into(), Value::Table(t));
                }
                None => {
                    channels.remove("telegram");
                }
            }
        }
        channels_empty = channels.is_empty();
    }
    if channels_empty {
        seed.remove("channels");
    }

    // `[harnesses]` is copied whole minus the host-shaped `personas` routing
    // table; that persona's OWN legacy entry becomes the plain chain.
    let mut harnesses_empty = false;
    if let Some(Value::Table(harnesses)) = seed.get_mut("harnesses") {
        let personas = harnesses.remove("personas");
        let own = match personas {
            Some(Value::Table(mut t)) => t.remove(persona),
            _ => None,
        };
        if let Some(Value::Table(own_t)) = own {
            if let Some(chain) = own_t.get("chain") {
                if chain.is_array() {
                    harnesses.insert("chain".into(), chain.clone());
                }
            }
        }
        harnesses_empty = harnesses.is_empty();
    }
    if harnesses_empty {
        seed.remove("harnesses");
    }

    seed
}

/// Seed `<persona>/config.toml` from the global file, once. Idempotent: the
/// presence of the persona file's keys is the guard. Never writes an empty
/// file.
pub fn migrate_persona_config(
    input: MigratePersonaConfigInput<'_>,
) -> io::Result<MigratePersonaConfigResult> {
    let path = persona_config_path(input.personas_dir, input.persona);
    let existing = read_config_toml(&path)?;

    let seed = build_seed(input.global_toml, input.persona, input.is_default);
    if seed.is_empty() {
        return Ok(MigratePersonaConfigResult::NotMigrated {
            reason: MigrateSkipReason::NothingToCopy,
        });
    }

    let (merged, added) = seed_missing(&existing, &seed);
    if added.is_empty() {
        return Ok(MigratePersonaConfigResult::NotMigrated {
            reason: MigrateSkipReason::Exists,
        });
    }

    write_config_toml(&path, &merged)?;
    crate::log::info(
        "personaConfig: seeded persona config from global config.toml",
        &[
            (
                "persona",
                serde_json::Value::String(input.persona.to_string()),
            ),
            (
                "path",
                serde_json::Value::String(path.to_string_lossy().into_owned()),
            ),
            (
                "keys",
                serde_json::Value::Array(
                    added
                        .iter()
                        .cloned()
                        .map(serde_json::Value::String)
                        .collect(),
                ),
            ),
        ],
    );
    Ok(MigratePersonaConfigResult::Migrated { keys: added, path })
}

/// `personaEnvSuffix`: uppercase, every run of non-alphanumerics → `_`.
/// An empty persona name is refused, as in TypeScript.
pub fn persona_env_suffix(persona_name: &str) -> Result<String, &'static str> {
    if persona_name.is_empty() {
        return Err("personaEnvSuffix: persona name must be non-empty");
    }
    let mut out = String::new();
    let mut in_gap = false;
    for ch in persona_name.chars() {
        let up = ch.to_ascii_uppercase();
        if up.is_ascii_uppercase() || up.is_ascii_digit() {
            if in_gap {
                out.push('_');
                in_gap = false;
            }
            out.push(up);
        } else {
            in_gap = true;
        }
    }
    // Trailing separators collapse away: `replace(/[^A-Z0-9]+/g, "_")` turns
    // each run into one `_`, and a trailing run becomes a trailing `_`.
    // Match the regex exactly: emit a `_` for the final gap too.
    if in_gap {
        out.push('_');
    }
    Ok(out)
}

/// Suffix the env keys of a routing write for a non-default persona, so
/// `PHANTOMBOT_PRIMARY_MODEL` becomes `PHANTOMBOT_PRIMARY_MODEL_LENA`.
pub fn suffix_env_keys(
    env: &BTreeMap<String, String>,
    env_suffix: Option<&str>,
) -> BTreeMap<String, String> {
    let Some(suffix) = env_suffix else {
        return env.clone();
    };
    env.iter()
        .map(|(k, v)| (format!("{k}_{suffix}"), v.clone()))
        .collect()
}

/// The host fields the harness write-target resolver needs.
pub struct HarnessWriteHost<'a> {
    pub config_path: &'a Path,
    pub personas_dir: &'a Path,
    pub default_persona: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessWriteTarget {
    pub path: PathBuf,
    pub scope: PersonaWriteScope,
    pub persona: String,
    pub env_suffix: Option<String>,
}

/// Where the harness wizard writes for `persona`. A non-default persona is
/// always written in PERSONA scope (materialising its config.toml), because
/// routing written globally would leak into every other persona. The default
/// persona keeps the historical global-file fallback until it has a file.
pub fn resolve_harness_write_target(
    host: &HarnessWriteHost<'_>,
    persona: Option<&str>,
) -> io::Result<HarnessWriteTarget> {
    let name = persona.unwrap_or(host.default_persona);
    let is_default = persona.is_none() || persona == Some(host.default_persona);
    let (path, scope) = if is_default {
        let resolved = resolve_persona_write_target(host.config_path, host.personas_dir, name)?;
        (resolved.path, resolved.scope)
    } else {
        (
            persona_config_path(host.personas_dir, name),
            PersonaWriteScope::Persona,
        )
    };
    let env_suffix = if is_default {
        None
    } else {
        Some(persona_env_suffix(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?)
    };
    Ok(HarnessWriteTarget {
        path,
        scope,
        persona: name.to_string(),
        env_suffix,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn table(src: &str) -> Table {
        src.parse::<Table>().unwrap()
    }

    #[test]
    fn persona_config_path_joins_persona_and_file() {
        assert_eq!(
            persona_config_path(Path::new("/p"), "lena"),
            PathBuf::from("/p/lena/config.toml")
        );
    }

    #[test]
    fn merge_toml_recurses_tables_and_replaces_arrays_and_scalars() {
        let base = table("a = 1\nb = [1, 2]\n[c]\nx = 1\ny = 2\n");
        let over = table("a = 3\nb = [9]\n[c]\ny = 5\n[d]\nz = true\n");
        let merged = merge_toml(&base, &over);
        assert_eq!(merged["a"].as_integer(), Some(3));
        assert_eq!(merged["b"].as_array().unwrap().len(), 1);
        assert_eq!(merged["c"].as_table().unwrap()["x"].as_integer(), Some(1));
        assert_eq!(merged["c"].as_table().unwrap()["y"].as_integer(), Some(5));
        assert_eq!(merged["d"].as_table().unwrap()["z"].as_bool(), Some(true));
        // Neither input mutated.
        assert_eq!(base["c"].as_table().unwrap()["y"].as_integer(), Some(2));
        assert_eq!(over["c"].as_table().unwrap().len(), 1);
    }

    #[test]
    fn strip_host_only_keys_drops_host_keys_and_keeps_the_rest() {
        let t = table("default_persona = 'x'\nvoice = 'a'\nharnesses = [1]\nmemory_db = '/m'\n");
        let out = strip_host_only_keys(t);
        assert!(!out.contains_key("default_persona"));
        assert!(!out.contains_key("memory_db"));
        assert!(out.contains_key("voice"));
        assert!(out.contains_key("harnesses"));
    }

    #[test]
    fn resolve_persona_write_target_uses_persona_file_only_when_non_empty() {
        let dir = tmp();
        let personas = dir.path().join("personas");
        let global = dir.path().join("config.toml");
        std::fs::create_dir_all(personas.join("lena")).unwrap();

        // Missing persona file -> global.
        let r = resolve_persona_write_target(&global, &personas, "lena").unwrap();
        assert_eq!(r.scope, PersonaWriteScope::Global);
        assert_eq!(r.path, global);

        // Empty persona file -> still global.
        std::fs::write(personas.join("lena").join("config.toml"), "").unwrap();
        let r = resolve_persona_write_target(&global, &personas, "lena").unwrap();
        assert_eq!(r.scope, PersonaWriteScope::Global);

        // Non-empty persona file -> persona.
        std::fs::write(
            personas.join("lena").join("config.toml"),
            "[voice]\nmodel = 'v'\n",
        )
        .unwrap();
        let r = resolve_persona_write_target(&global, &personas, "lena").unwrap();
        assert_eq!(r.scope, PersonaWriteScope::Persona);
        assert_eq!(r.path, personas.join("lena").join("config.toml"));
    }

    #[test]
    fn seed_missing_fills_tables_without_overwriting_existing_values() {
        let existing = table("[channels.telegram]\ntoken = 'mine'\n[voice]\nmodel = 'kept'\n");
        let seed = table(
            "[channels.telegram]\n\
             token = 'theirs'\n\
             allowed_user_ids = [1]\n\
             [voice]\n\
             model = 'other'\n\
             speed = 2\n\
             [harnesses]\n\
             chain = ['native']\n",
        );
        let (merged, added) = seed_missing(&existing, &seed);
        assert_eq!(
            added,
            vec![
                "channels".to_string(),
                "harnesses".to_string(),
                "voice".to_string()
            ]
        );
        let tg = merged["channels"].as_table().unwrap()["telegram"]
            .as_table()
            .unwrap();
        assert_eq!(tg["token"].as_str(), Some("mine"));
        assert_eq!(tg["allowed_user_ids"].as_array().unwrap().len(), 1);
        let voice = merged["voice"].as_table().unwrap();
        assert_eq!(voice["model"].as_str(), Some("kept"));
        assert_eq!(voice["speed"].as_integer(), Some(2));
        assert_eq!(
            merged["harnesses"].as_table().unwrap()["chain"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn seed_missing_leaves_present_arrays_untouched_and_reports_no_gain() {
        let existing = table("harnesses = ['host']\n");
        let seed = table("harnesses = ['seed']\n");
        let (merged, added) = seed_missing(&existing, &seed);
        assert!(added.is_empty());
        assert_eq!(
            merged["harnesses"].as_array().unwrap()[0].as_str(),
            Some("host")
        );
    }

    #[test]
    fn migrate_skips_when_global_has_no_persona_scoped_keys() {
        let dir = tmp();
        let personas = dir.path().join("personas");
        let global = table("default_persona = 'omar'\nupdate_channel = 'preview'\n");
        let r = migrate_persona_config(MigratePersonaConfigInput {
            personas_dir: &personas,
            persona: "lena",
            global_toml: &global,
            is_default: false,
        })
        .unwrap();
        assert_eq!(
            r,
            MigratePersonaConfigResult::NotMigrated {
                reason: MigrateSkipReason::NothingToCopy
            }
        );
        assert!(!personas.join("lena").join("config.toml").exists());
    }

    #[test]
    fn migrate_seeds_persona_file_and_is_idempotent() {
        let dir = tmp();
        let personas = dir.path().join("personas");
        let global = table(
            "default_persona = 'omar'\n\
             update_channel = 'preview'\n\
             chattiness = 2\n\
             [voice]\n\
             model = 'v1'\n",
        );
        let r = migrate_persona_config(MigratePersonaConfigInput {
            personas_dir: &personas,
            persona: "lena",
            global_toml: &global,
            is_default: false,
        })
        .unwrap();
        match r {
            MigratePersonaConfigResult::Migrated { keys, path } => {
                assert_eq!(keys, vec!["chattiness".to_string(), "voice".to_string()]);
                assert_eq!(path, personas.join("lena").join("config.toml"));
            }
            other => panic!("expected migrated, got {other:?}"),
        }
        let written =
            table(&std::fs::read_to_string(personas.join("lena").join("config.toml")).unwrap());
        assert_eq!(written["chattiness"].as_integer(), Some(2));
        assert!(!written.contains_key("default_persona"));
        assert!(!written.contains_key("update_channel"));

        let again = migrate_persona_config(MigratePersonaConfigInput {
            personas_dir: &personas,
            persona: "lena",
            global_toml: &global,
            is_default: false,
        })
        .unwrap();
        assert_eq!(
            again,
            MigratePersonaConfigResult::NotMigrated {
                reason: MigrateSkipReason::Exists
            }
        );
    }

    #[test]
    fn migrate_translates_telegram_legacy_table_for_non_default_persona() {
        let dir = tmp();
        let personas = dir.path().join("personas");
        let global = table(
            "[channels.telegram]\n\
             token = 'host-token'\n\
             [channels.telegram.personas.lena]\n\
             token = 'lena-token'\n\
             [channels.telegram.personas.kai]\n\
             token = 'kai-token'\n",
        );
        migrate_persona_config(MigratePersonaConfigInput {
            personas_dir: &personas,
            persona: "lena",
            global_toml: &global,
            is_default: false,
        })
        .unwrap();
        let written =
            table(&std::fs::read_to_string(personas.join("lena").join("config.toml")).unwrap());
        let tg = written["channels"].as_table().unwrap()["telegram"]
            .as_table()
            .unwrap();
        assert_eq!(tg["token"].as_str(), Some("lena-token"));
        assert!(!tg.contains_key("personas"));
    }

    #[test]
    fn migrate_non_default_persona_without_own_bot_drops_telegram() {
        let dir = tmp();
        let personas = dir.path().join("personas");
        let global = table("[channels.telegram]\ntoken = 'host-token'\n[voice]\nmodel = 'v'\n");
        migrate_persona_config(MigratePersonaConfigInput {
            personas_dir: &personas,
            persona: "kai",
            global_toml: &global,
            is_default: false,
        })
        .unwrap();
        let written =
            table(&std::fs::read_to_string(personas.join("kai").join("config.toml")).unwrap());
        assert!(!written.contains_key("channels"));
        assert!(written.contains_key("voice"));
    }

    #[test]
    fn migrate_default_persona_keeps_host_telegram_or_translates_own_entry() {
        // Host account present: kept verbatim minus personas.
        let dir = tmp();
        let personas = dir.path().join("personas");
        let global = table(
            "[channels.telegram]\n\
             token = 'host-token'\n\
             [channels.telegram.personas.lena]\n\
             token = 'lena-token'\n",
        );
        migrate_persona_config(MigratePersonaConfigInput {
            personas_dir: &personas,
            persona: "omar",
            global_toml: &global,
            is_default: true,
        })
        .unwrap();
        let written =
            table(&std::fs::read_to_string(personas.join("omar").join("config.toml")).unwrap());
        let tg = written["channels"].as_table().unwrap()["telegram"]
            .as_table()
            .unwrap();
        assert_eq!(tg["token"].as_str(), Some("host-token"));
        assert!(!tg.contains_key("personas"));

        // Host account empty, own legacy entry present: translated.
        let dir2 = tmp();
        let personas2 = dir2.path().join("personas");
        let global2 = table("[channels.telegram.personas.omar]\ntoken = 'omar-legacy'\n");
        migrate_persona_config(MigratePersonaConfigInput {
            personas_dir: &personas2,
            persona: "omar",
            global_toml: &global2,
            is_default: true,
        })
        .unwrap();
        let written2 =
            table(&std::fs::read_to_string(personas2.join("omar").join("config.toml")).unwrap());
        let tg2 = written2["channels"].as_table().unwrap()["telegram"]
            .as_table()
            .unwrap();
        assert_eq!(tg2["token"].as_str(), Some("omar-legacy"));

        // Neither: channels is dropped entirely.
        let dir3 = tmp();
        let personas3 = dir3.path().join("personas");
        let global3 = table("[channels.telegram.personas.lena]\ntoken = 'lena-token'\n");
        migrate_persona_config(MigratePersonaConfigInput {
            personas_dir: &personas3,
            persona: "omar",
            global_toml: &global3,
            is_default: true,
        })
        .unwrap();
        assert!(!personas3.join("omar").join("config.toml").exists());
    }

    #[test]
    fn migrate_translates_harnesses_personas_chain_to_own_chain() {
        let dir = tmp();
        let personas = dir.path().join("personas");
        let global = table(
            "[harnesses]\n\
             chain = ['claude']\n\
             [harnesses.personas.lena]\n\
             chain = ['native', 'claude']\n",
        );
        migrate_persona_config(MigratePersonaConfigInput {
            personas_dir: &personas,
            persona: "lena",
            global_toml: &global,
            is_default: false,
        })
        .unwrap();
        let written =
            table(&std::fs::read_to_string(personas.join("lena").join("config.toml")).unwrap());
        let h = written["harnesses"].as_table().unwrap();
        assert!(!h.contains_key("personas"));
        let chain = h["chain"].as_array().unwrap();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].as_str(), Some("native"));
    }

    #[test]
    fn migrate_keeps_existing_persona_values_and_only_fills_missing() {
        let dir = tmp();
        let personas = dir.path().join("personas");
        std::fs::create_dir_all(personas.join("lena")).unwrap();
        std::fs::write(
            personas.join("lena").join("config.toml"),
            "[voice]\nmodel = 'hand'\n",
        )
        .unwrap();
        let global = table("[voice]\nmodel = 'global'\n[chattiness]\nlevel = 3\n");
        migrate_persona_config(MigratePersonaConfigInput {
            personas_dir: &personas,
            persona: "lena",
            global_toml: &global,
            is_default: false,
        })
        .unwrap();
        let written =
            table(&std::fs::read_to_string(personas.join("lena").join("config.toml")).unwrap());
        assert_eq!(
            written["voice"].as_table().unwrap()["model"].as_str(),
            Some("hand")
        );
        assert!(written.contains_key("chattiness"));
    }

    #[test]
    fn persona_env_suffix_uppercases_and_collapses_runs() {
        assert_eq!(persona_env_suffix("lena").unwrap(), "LENA");
        assert_eq!(persona_env_suffix("a-b c").unwrap(), "A_B_C");
        assert_eq!(persona_env_suffix("Ro--b").unwrap(), "RO_B");
        assert!(persona_env_suffix("").is_err());
    }

    #[test]
    fn suffix_env_keys_suffixes_only_for_non_default_personas() {
        let env = BTreeMap::from([("PHANTOMBOT_PRIMARY_MODEL".to_string(), "m".to_string())]);
        assert_eq!(suffix_env_keys(&env, None), env);
        let suffixed = suffix_env_keys(&env, Some("LENA"));
        assert_eq!(
            suffixed
                .get("PHANTOMBOT_PRIMARY_MODEL_LENA")
                .map(String::as_str),
            Some("m")
        );
        assert_eq!(suffixed.len(), 1);
    }

    #[test]
    fn resolve_harness_write_target_forces_persona_scope_for_non_default() {
        let dir = tmp();
        let personas = dir.path().join("personas");
        let global = dir.path().join("config.toml");
        let host = HarnessWriteHost {
            config_path: &global,
            personas_dir: &personas,
            default_persona: "omar",
        };

        // Non-default: always persona file + env suffix, even without a file.
        let t = resolve_harness_write_target(&host, Some("lena")).unwrap();
        assert_eq!(t.scope, PersonaWriteScope::Persona);
        assert_eq!(t.path, personas.join("lena").join("config.toml"));
        assert_eq!(t.persona, "lena");
        assert_eq!(t.env_suffix.as_deref(), Some("LENA"));

        // Default persona with no persona file: global fallback, no suffix.
        let t = resolve_harness_write_target(&host, None).unwrap();
        assert_eq!(t.scope, PersonaWriteScope::Global);
        assert_eq!(t.path, global);
        assert_eq!(t.persona, "omar");
        assert_eq!(t.env_suffix, None);

        // Default persona with a non-empty persona file: persona scope.
        std::fs::create_dir_all(personas.join("omar")).unwrap();
        std::fs::write(
            personas.join("omar").join("config.toml"),
            "[voice]\nmodel = 'v'\n",
        )
        .unwrap();
        let t = resolve_harness_write_target(&host, Some("omar")).unwrap();
        assert_eq!(t.scope, PersonaWriteScope::Persona);
        assert_eq!(t.path, personas.join("omar").join("config.toml"));
        assert_eq!(t.env_suffix, None);
    }

    #[test]
    fn set_in_creates_intermediate_tables_and_replaces_non_tables() {
        let mut t = Table::new();
        set_in(
            &mut t,
            &["harnesses", "pi", "routing", "primary_model"],
            Value::String("m".into()),
        );
        assert_eq!(
            get_in(&t, &["harnesses", "pi", "routing", "primary_model"]).and_then(Value::as_str),
            Some("m")
        );
        // A scalar intermediate is replaced by a fresh table.
        let mut t = table("a = 1\n");
        set_in(&mut t, &["a", "b"], Value::String("x".into()));
        assert_eq!(get_in(&t, &["a", "b"]).and_then(Value::as_str), Some("x"));
    }

    #[test]
    fn get_in_and_get_in_mut_return_none_for_missing_segments() {
        let mut t = table("[harnesses.pi.routing]\nprimary_model = 'm'\nuse_local_config = true\n");
        assert!(get_in(&t, &["harnesses", "claude", "model"]).is_none());
        assert!(get_in(&t, &["harnesses", "pi", "routing", "primary_model", "x"]).is_none());
        let routing = get_in_mut(&mut t, &["harnesses", "pi", "routing"])
            .and_then(Value::as_table_mut)
            .unwrap();
        assert_eq!(
            routing.remove("use_local_config"),
            Some(Value::Boolean(true))
        );
        assert!(get_in(&t, &["harnesses", "pi", "routing", "use_local_config"]).is_none());
        assert!(get_in_mut(&mut t, &["nope", "x"]).is_none());
    }

    #[test]
    fn update_config_toml_reads_mutates_and_writes() {
        let dir = tmp();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "a = 1\n").unwrap();
        update_config_toml(&path, |t| {
            set_in(
                t,
                &["harnesses", "claude", "model"],
                Value::String("opus".into()),
            );
        })
        .unwrap();
        let after = read_config_toml(&path).unwrap();
        assert_eq!(after["a"].as_integer(), Some(1));
        assert_eq!(
            get_in(&after, &["harnesses", "claude", "model"]).and_then(Value::as_str),
            Some("opus")
        );
        // A missing file reads as {} and is created by the write.
        let fresh = dir.path().join("sub").join("config.toml");
        update_config_toml(&fresh, |t| {
            set_in(t, &["x"], Value::Integer(2));
        })
        .unwrap();
        assert_eq!(read_config_toml(&fresh).unwrap()["x"].as_integer(), Some(2));
    }
}
