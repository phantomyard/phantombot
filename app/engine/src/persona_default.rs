//! Shared "adopt this persona as default if the current default is broken"
//! helper (`src/lib/personaDefault.ts`). Used by every code path that creates,
//! imports, or restores a persona, and by the ACP server's startup: without
//! this a fresh box keeps `default_persona = "phantom"` (the built-in fallback)
//! and fails with "persona 'phantom' not found" because the directory was
//! never created.
//!
//! Doesn't override a working default — additive create/import/restore
//! operations stay non-destructive. Usability is [`default_persona_defect`]
//! (a persona `markers` file must exist), not `existsSync`, because a create
//! that died after `mkdir` leaves a husk behind (#505).

use std::fs;
use std::path::Path;

use serde_json::json;
use toml::{Table, Value as TomlValue};

use crate::config::persona_config::{read_config_toml, write_config_toml};
use crate::config::Config;
use crate::state;

/// Marker files that mean "a phantom lives here". Any ONE of them is enough.
/// Deliberately a union, not an intersection: `identity.json` is created
/// LAZILY on first vault open, so a persona created seconds ago legitimately
/// has none and must not be judged broken.
pub const PERSONA_MARKERS: [&str; 10] = [
    "identity.json",
    "config.toml",
    "vault.sqlite",
    "mcp.json",
    "IDENTITY.md",
    "SOUL.md",
    "MEMORY.md",
    "BOOT.md",
    "memory",
    "kb",
];

/// `personaDir(config, name)`.
fn persona_dir(config: &Config, name: &str) -> std::path::PathBuf {
    config.personas_dir.join(name)
}

/// `listPersonaDirs(config)`: persona subdirectory names, sorted as JS
/// `Array.prototype.sort` orders strings (UTF-16 code units); `[]` when the
/// dir is missing or unreadable.
pub fn list_persona_dirs(config: &Config) -> Vec<String> {
    if !config.personas_dir.exists() {
        return Vec::new();
    }
    let read = match fs::read_dir(&config.personas_dir) {
        Ok(r) => r,
        Err(e) => {
            crate::log::warn(
                "personaDefault: failed to read personas dir",
                &[
                    ("personasDir", json!(config.personas_dir.to_string_lossy())),
                    ("error", json!(e.to_string())),
                ],
            );
            return Vec::new();
        }
    };
    let mut names: Vec<String> = Vec::new();
    for entry in read.flatten() {
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    names
}

/// `defaultPersonaDefect(config, name)`: `None` when usable, or the short
/// reason it is not.
pub fn default_persona_defect(config: &Config, name: &str) -> Option<&'static str> {
    let dir = persona_dir(config, name);
    if !dir.exists() {
        return Some("no persona dir on disk");
    }
    if !PERSONA_MARKERS.iter().any(|f| dir.join(f).exists()) {
        return Some("persona dir is empty (no identity, config, vault or memory)");
    }
    None
}

/// `canonicalPersonaName`: resolve a persona key to the exact directory
/// spelling on disk; `None` for missing or ambiguous (case-insensitive)
/// names.
pub fn canonical_persona_name(config: &Config, name: &str) -> Option<String> {
    let existing = list_persona_dirs(config);
    if existing.iter().any(|c| c == name) {
        return Some(name.to_string());
    }
    let lower = name.to_lowercase();
    let matches: Vec<&String> = existing
        .iter()
        .filter(|candidate| candidate.to_lowercase() == lower)
        .collect();
    if matches.len() == 1 {
        Some(matches[0].clone())
    } else {
        None
    }
}

/// `writeDefaultPersona(name)`: set — or clear with `None` — the
/// `state.default_persona` field (the ONE writer; every change lands in
/// `state-audit.log` with its old→new delta).
pub fn write_default_persona_in(name: Option<&str>, state_path: &Path) -> Result<(), String> {
    let mut state = state::load_state_in(state_path)?;
    state.default_persona = name.map(str::to_string);
    state::save_state_in(state_path, &state)?;
    Ok(())
}

/// `writeDefaultPersona` against `statePath()`.
pub fn write_default_persona(name: Option<&str>) -> Result<(), String> {
    write_default_persona_in(name, &state::state_path())
}

/// `adoptAsDefaultIfMissing` at an explicit state path: if the current
/// default is usable, no-op; else if its case-variant is usable, write that
/// and return false (case-normalized); else adopt `name` and return true.
pub fn adopt_as_default_if_missing_in(
    config: &Config,
    name: &str,
    out: &mut dyn FnMut(&str),
    state_path: &Path,
) -> Result<bool, String> {
    let default = config.default_persona.clone();
    let canonical = canonical_persona_name(config, &default);
    if canonical.as_deref() == Some(default.as_str())
        && default_persona_defect(config, &default).is_none()
    {
        return Ok(false);
    }
    if let Some(canonical) = canonical.as_deref() {
        if canonical != default && default_persona_defect(config, canonical).is_none() {
            write_default_persona_in(Some(canonical), state_path)?;
            crate::log::warn(
                "persona default case-normalized",
                &[
                    ("from", json!(default)),
                    ("to", json!(canonical)),
                    ("reason", json!("case mismatch against persona dir")),
                ],
            );
            out(&format!(
                "\nnormalized default_persona: '{default}' \u{2192} '{canonical}' \
                 (the persona dir on disk is spelled '{canonical}')\n"
            ));
            return Ok(false);
        }
    }
    write_default_persona_in(Some(name), state_path)?;
    let defect = default_persona_defect(config, &default).unwrap_or("null");
    out(&format!(
        "\nadopted '{name}' as default_persona (previous default '{default}': {defect})\n"
    ));
    Ok(true)
}

/// `adoptAsDefaultIfMissing` against `statePath()`.
pub fn adopt_as_default_if_missing(
    config: &Config,
    name: &str,
    out: &mut dyn FnMut(&str),
) -> Result<bool, String> {
    adopt_as_default_if_missing_in(config, name, out, &state::state_path())
}

/// `healDefaultPersonaIfBroken`: if the resolved default is usable, return it;
/// otherwise pick a replacement (usable case-match, then `preferred`, then
/// the first usable candidate, then a husk case-match, then the first on
/// disk), write it to `state.json`, and return the healed name. `None` when
/// the personas dir has no entries at all.
pub fn heal_default_persona_if_broken_in(
    config: &Config,
    out: &mut dyn FnMut(&str),
    preferred: Option<&str>,
    state_path: &Path,
) -> Result<Option<String>, String> {
    let default = config.default_persona.clone();
    let canonical = canonical_persona_name(config, &default);
    let defect = match &canonical {
        Some(c) => default_persona_defect(config, c),
        None => default_persona_defect(config, &default),
    };
    if canonical.as_deref() == Some(default.as_str()) && defect.is_none() {
        return Ok(Some(default));
    }

    let existing = list_persona_dirs(config);
    if existing.is_empty() {
        return Ok(None);
    }

    let broken_name = default.to_lowercase();
    let others: Vec<String> = existing
        .iter()
        .filter(|n| **n != default)
        .cloned()
        .collect();
    let usable = |n: &str| default_persona_defect(config, n).is_none();
    let case_match: Option<String> = match &canonical {
        Some(c) if *c != default => Some(c.clone()),
        _ => others
            .iter()
            .find(|n| n.to_lowercase() == broken_name)
            .cloned(),
    };
    let mut healed: Option<String> = None;
    if let Some(c) = &case_match {
        if usable(c) {
            healed = Some(c.clone());
        }
    }
    if healed.is_none() {
        if let Some(p) = preferred {
            if p != default && usable(p) {
                healed = Some(p.to_string());
            }
        }
    }
    if healed.is_none() {
        healed = others.iter().find(|n| usable(n)).cloned();
    }
    if healed.is_none() {
        healed = case_match.clone();
    }
    if healed.is_none() {
        healed = others.first().or_else(|| existing.first()).cloned();
    }
    let healed = match healed {
        Some(h) => h,
        None => return Ok(None),
    };
    if healed == default {
        return Ok(Some(default));
    }

    let mut state = state::load_state_in(state_path)?;
    state.default_persona = Some(healed.clone());
    state::save_state_in(state_path, &state)?;

    let reason = if canonical.is_some() && defect.is_none() {
        json!("case mismatch against persona dir")
    } else {
        json!(defect)
    };
    crate::log::warn(
        "persona healed",
        &[
            ("from", json!(default)),
            ("to", json!(healed)),
            ("reason", reason),
        ],
    );
    let reason_text = if canonical.is_some() && defect.is_none() {
        "case mismatch against persona dir".to_string()
    } else {
        format!("previous default: {}", defect.unwrap_or("null"))
    };
    out(&format!(
        "healed default_persona: '{default}' \u{2192} '{healed}' ({reason_text})\n"
    ));
    Ok(Some(healed))
}

/// `healDefaultPersonaIfBroken` against `statePath()`.
pub fn heal_default_persona_if_broken(
    config: &Config,
    out: &mut dyn FnMut(&str),
    preferred: Option<&str>,
) -> Result<Option<String>, String> {
    heal_default_persona_if_broken_in(config, out, preferred, &state::state_path())
}

/// `configLayerDefaultPersona`: the raw `config.toml` `default_persona` when
/// the operator set one, regardless of what env/state resolved on top.
pub fn config_layer_default_persona(config: &Config) -> Option<String> {
    let toml = read_config_toml(&config.config_path).ok()?;
    match toml.get("default_persona") {
        Some(TomlValue::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// `defaultPersonaProvenance`: which layer produced `config.defaultPersona`
/// (`env` > `state.json` > `config.toml` > `builtin`).
pub fn default_persona_provenance_in(
    config: &Config,
    state_path: &Path,
) -> Result<&'static str, String> {
    if std::env::var("PHANTOMBOT_DEFAULT_PERSONA")
        .map(|v| !crate::js::trim(&v).is_empty())
        .unwrap_or(false)
    {
        return Ok("env");
    }
    let state = state::load_state_in(state_path)?;
    if state
        .default_persona
        .as_deref()
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Ok("state");
    }
    if config_layer_default_persona(config).is_some_and(|v| !v.is_empty()) {
        return Ok("config");
    }
    Ok("builtin")
}

/// `defaultPersonaProvenance` against `statePath()`.
pub fn default_persona_provenance(config: &Config) -> Result<&'static str, String> {
    default_persona_provenance_in(config, &state::state_path())
}

/// `adoptLegacyDefaultPersona`: write `default_persona` into `config.toml`
/// (the operator-visible layer) and mutate `config.default_persona`.
pub fn adopt_legacy_default_persona(config: &mut Config, persona: &str) -> Result<(), String> {
    let mut toml = read_config_toml(&config.config_path).map_err(|e| e.to_string())?;
    toml.insert(
        "default_persona".to_string(),
        TomlValue::String(persona.to_string()),
    );
    write_config_toml(&config.config_path, &toml).map_err(|e| e.to_string())?;
    config.default_persona = persona.to_string();
    crate::log::warn(
        "legacy install: adopted default_persona",
        &[
            ("persona", json!(persona)),
            (
                "reason",
                json!(
                    "no default_persona configured anywhere (pre-upgrade fallback made explicit)"
                ),
            ),
        ],
    );
    Ok(())
}

/// `writeAutostartPersonas`: write the host-global `autostart_personas` list
/// (on-disk order preserved, new names appended; empty removes the key) and
/// mutate `config.autostart_personas`.
pub fn write_autostart_personas(
    config: &mut Config,
    picked: &[String],
) -> Result<Vec<String>, String> {
    let current = config.autostart_personas.clone().unwrap_or_default();
    let mut chosen: Vec<String> = current
        .iter()
        .filter(|n| picked.contains(n))
        .cloned()
        .collect();
    for p in picked {
        if !current.contains(p) {
            chosen.push(p.clone());
        }
    }
    let mut toml = read_config_toml(&config.config_path).map_err(|e| e.to_string())?;
    if chosen.is_empty() {
        toml.remove("autostart_personas");
    } else {
        toml.insert(
            "autostart_personas".to_string(),
            TomlValue::Array(
                chosen
                    .iter()
                    .map(|s| TomlValue::String(s.clone()))
                    .collect(),
            ),
        );
    }
    write_config_toml(&config.config_path, &toml).map_err(|e| e.to_string())?;
    config.autostart_personas = Some(chosen.clone());
    Ok(chosen)
}

/// `writeAutostartMode`: write ONE persona's autostart mode into the
/// host-global `[autostart_modes]` table (`None` removes the record; an
/// empty table removes the key) and mutate `config.autostart_modes`.
pub fn write_autostart_mode(
    config: &mut Config,
    persona: &str,
    mode: Option<&str>,
) -> Result<(), String> {
    let mut toml = read_config_toml(&config.config_path).map_err(|e| e.to_string())?;
    let mut table: Table = match toml.get("autostart_modes") {
        Some(TomlValue::Table(t)) => t.clone(),
        _ => Table::new(),
    };
    match mode {
        Some(m) => {
            table.insert(persona.to_string(), TomlValue::String(m.to_string()));
        }
        None => {
            table.remove(persona);
        }
    }
    if table.is_empty() {
        toml.remove("autostart_modes");
    } else {
        toml.insert("autostart_modes".to_string(), TomlValue::Table(table));
    }
    write_config_toml(&config.config_path, &toml).map_err(|e| e.to_string())?;
    let mut modes = config.autostart_modes.clone().unwrap_or_default();
    match mode {
        Some(m) => {
            modes.insert(persona.to_string(), m.to_string());
        }
        None => {
            modes.remove(persona);
        }
    }
    config.autostart_modes = Some(modes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use toml::Value as TomlValue;

    fn make_config(personas_dir: &Path, default_persona: &str) -> Config {
        Config {
            default_persona: default_persona.into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 600_000,
            harness_hard_timeout_ms: 600_000,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 600_000,
            personas_dir: personas_dir.to_path_buf(),
            memory_db_path: personas_dir.join("..").join("memory.sqlite"),
            config_path: personas_dir.join("..").join("config.toml"),
            harnesses: crate::config::Harnesses {
                chain: vec!["claude".into()],
                personas: None,
                own_bins: None,
                instances: None,
                claude: crate::config::ClaudeHarness {
                    bin: "claude".into(),
                    model: "opus".into(),
                    fallback_model: "sonnet".into(),
                },
                pi: crate::config::PiHarness::default(),
                codex: None,
            },
            channels: serde_json::json!({}),
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: serde_json::json!({ "provider": "none" }),
            retrieval: None,
            durable_facts: None,
            voice: serde_json::json!({ "provider": "none" }),
            jev: None,
            p2p: None,
        }
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        personas_dir: PathBuf,
        state_path: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let personas_dir = tmp.path().join("personas");
            fs::create_dir_all(&personas_dir).unwrap();
            let state_path = tmp.path().join("state.json");
            Self {
                _tmp: tmp,
                personas_dir,
                state_path,
            }
        }
        fn config(&self, default_persona: &str) -> Config {
            make_config(&self.personas_dir, default_persona)
        }
        fn make_persona(&self, name: &str) -> PathBuf {
            let dir = self.personas_dir.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("identity.json"), "{}").unwrap();
            dir
        }
        fn state(&self) -> state::State {
            state::load_state_in(&self.state_path).unwrap()
        }
    }

    fn none_out() -> impl FnMut(&str) {
        |_: &str| {}
    }

    #[test]
    fn heal_returns_current_default_when_dir_exists() {
        let f = Fixture::new();
        fs::create_dir_all(f.personas_dir.join("phantom")).unwrap();
        let config = f.config("phantom");
        let healed =
            heal_default_persona_if_broken_in(&config, &mut none_out(), None, &f.state_path)
                .unwrap();
        assert_eq!(healed.as_deref(), Some("phantom"));
    }

    #[test]
    fn heal_returns_none_when_no_personas_exist() {
        let f = Fixture::new();
        let config = f.config("phantom");
        let healed =
            heal_default_persona_if_broken_in(&config, &mut none_out(), None, &f.state_path)
                .unwrap();
        assert_eq!(healed, None);
    }

    #[test]
    fn heal_selects_the_only_persona_and_writes_state() {
        let f = Fixture::new();
        fs::create_dir_all(f.personas_dir.join("kai")).unwrap();
        let config = f.config("ghostfixture");
        let mut out = String::new();
        let healed = heal_default_persona_if_broken_in(
            &config,
            &mut |s| out.push_str(s),
            None,
            &f.state_path,
        )
        .unwrap();
        assert_eq!(healed.as_deref(), Some("kai"));
        assert!(out.contains("ghostfixture' \u{2192} 'kai'"));
        assert_eq!(f.state().default_persona.as_deref(), Some("kai"));
    }

    #[test]
    fn heal_picks_first_alphabetically_without_name_match() {
        let f = Fixture::new();
        fs::create_dir_all(f.personas_dir.join("lena")).unwrap();
        fs::create_dir_all(f.personas_dir.join("kai")).unwrap();
        let config = f.config("ghostfixture");
        let healed =
            heal_default_persona_if_broken_in(&config, &mut none_out(), None, &f.state_path)
                .unwrap();
        assert_eq!(healed.as_deref(), Some("kai"));
    }

    #[test]
    fn heal_prefers_case_insensitive_match_over_first_alphabetical() {
        let f = Fixture::new();
        fs::create_dir_all(f.personas_dir.join("Ghostfixture")).unwrap();
        fs::create_dir_all(f.personas_dir.join("kai")).unwrap();
        let config = f.config("ghostfixture");
        let healed =
            heal_default_persona_if_broken_in(&config, &mut none_out(), None, &f.state_path)
                .unwrap();
        assert_eq!(healed.as_deref(), Some("Ghostfixture"));
    }

    #[test]
    fn heal_noops_when_personas_dir_is_missing() {
        let f = Fixture::new();
        fs::remove_dir_all(&f.personas_dir).unwrap();
        let config = f.config("ghostfixture");
        let healed =
            heal_default_persona_if_broken_in(&config, &mut none_out(), None, &f.state_path)
                .unwrap();
        assert_eq!(healed, None);
    }

    #[test]
    fn adopt_noops_when_default_already_exists() {
        let f = Fixture::new();
        f.make_persona("phantom");
        let config = f.config("phantom");
        let changed =
            adopt_as_default_if_missing_in(&config, "kai", &mut none_out(), &f.state_path).unwrap();
        assert!(!changed);
    }

    #[test]
    fn adopt_takes_the_given_name_when_default_missing() {
        let f = Fixture::new();
        fs::create_dir_all(f.personas_dir.join("kai")).unwrap();
        let config = f.config("ghostfixture");
        let mut out = String::new();
        let changed =
            adopt_as_default_if_missing_in(&config, "kai", &mut |s| out.push_str(s), &f.state_path)
                .unwrap();
        assert!(changed);
        assert!(out.contains("adopted 'kai'"));
        assert_eq!(f.state().default_persona.as_deref(), Some("kai"));
    }

    #[test]
    fn adopt_repairs_casing_without_taking_the_new_persona() {
        let f = Fixture::new();
        f.make_persona("Ghostfixture");
        f.make_persona("kai");
        let config = f.config("ghostfixture");
        let mut out = String::new();
        let changed =
            adopt_as_default_if_missing_in(&config, "kai", &mut |s| out.push_str(s), &f.state_path)
                .unwrap();
        assert!(!changed);
        assert!(out.contains("normalized default_persona"));
        assert_eq!(f.state().default_persona.as_deref(), Some("Ghostfixture"));
    }

    #[test]
    fn canonical_resolves_exact_and_unique_case_insensitive() {
        let f = Fixture::new();
        f.make_persona("Ghostfixture");
        let config = f.config("phantom");
        assert_eq!(
            canonical_persona_name(&config, "Ghostfixture").as_deref(),
            Some("Ghostfixture")
        );
        assert_eq!(
            canonical_persona_name(&config, "ghostfixture").as_deref(),
            Some("Ghostfixture")
        );
    }

    #[test]
    fn canonical_returns_none_for_missing_and_ambiguous_and_files() {
        let f = Fixture::new();
        f.make_persona("Kai");
        f.make_persona("KAI");
        let config = f.config("phantom");
        assert_eq!(canonical_persona_name(&config, "missing"), None);
        assert_eq!(canonical_persona_name(&config, "kai"), None);
        let f2 = Fixture::new();
        fs::write(f2.personas_dir.join("kai"), "not a persona").unwrap();
        assert_eq!(canonical_persona_name(&f2.config("phantom"), "kai"), None);
    }

    #[test]
    fn defect_detects_missing_and_empty_dirs_and_accepts_any_marker() {
        let f = Fixture::new();
        let config = f.config("phantom");
        assert_eq!(
            default_persona_defect(&config, "ghost"),
            Some("no persona dir on disk")
        );
        fs::create_dir_all(f.personas_dir.join("husk")).unwrap();
        let defect = default_persona_defect(&config, "husk").unwrap();
        assert!(defect.contains("empty"));
        let fresh = f.personas_dir.join("fresh");
        fs::create_dir_all(&fresh).unwrap();
        fs::write(fresh.join("config.toml"), "").unwrap();
        assert_eq!(default_persona_defect(&config, "fresh"), None);
    }

    #[test]
    fn heal_heals_away_from_an_empty_default_dir() {
        let f = Fixture::new();
        fs::create_dir_all(f.personas_dir.join("husk")).unwrap();
        f.make_persona("real");
        let config = f.config("husk");
        let mut out = String::new();
        let healed = heal_default_persona_if_broken_in(
            &config,
            &mut |s| out.push_str(s),
            None,
            &f.state_path,
        )
        .unwrap();
        assert_eq!(healed.as_deref(), Some("real"));
        assert_eq!(f.state().default_persona.as_deref(), Some("real"));
        assert!(out.contains("empty"));
    }

    #[test]
    fn heal_prefers_a_populated_candidate_over_an_earlier_husk() {
        let f = Fixture::new();
        fs::create_dir_all(f.personas_dir.join("husk")).unwrap();
        fs::create_dir_all(f.personas_dir.join("ahusk")).unwrap();
        f.make_persona("zreal");
        let config = f.config("husk");
        let healed =
            heal_default_persona_if_broken_in(&config, &mut none_out(), None, &f.state_path)
                .unwrap();
        assert_eq!(healed.as_deref(), Some("zreal"));
    }

    #[test]
    fn heal_case_only_match_must_be_usable_to_win() {
        let f = Fixture::new();
        fs::create_dir_all(f.personas_dir.join("kai")).unwrap();
        fs::create_dir_all(f.personas_dir.join("Kai")).unwrap();
        f.make_persona("real");
        let config = f.config("kai");
        let healed =
            heal_default_persona_if_broken_in(&config, &mut none_out(), None, &f.state_path)
                .unwrap();
        assert_eq!(healed.as_deref(), Some("real"));
        assert_eq!(f.state().default_persona.as_deref(), Some("real"));
    }

    #[test]
    fn heal_usable_case_match_wins_over_unrelated_persona() {
        let f = Fixture::new();
        fs::create_dir_all(f.personas_dir.join("kai")).unwrap();
        f.make_persona("Kai");
        f.make_persona("areal");
        let config = f.config("kai");
        let healed =
            heal_default_persona_if_broken_in(&config, &mut none_out(), None, &f.state_path)
                .unwrap();
        assert_eq!(healed.as_deref(), Some("Kai"));
    }

    #[test]
    fn heal_falls_back_to_case_match_when_every_candidate_is_a_husk() {
        let f = Fixture::new();
        fs::create_dir_all(f.personas_dir.join("kai")).unwrap();
        fs::create_dir_all(f.personas_dir.join("Kai")).unwrap();
        fs::create_dir_all(f.personas_dir.join("ahusk")).unwrap();
        let config = f.config("kai");
        let healed =
            heal_default_persona_if_broken_in(&config, &mut none_out(), None, &f.state_path)
                .unwrap();
        assert_eq!(healed.as_deref(), Some("Kai"));
    }

    #[test]
    fn heal_leaves_a_populated_default_alone() {
        let f = Fixture::new();
        f.make_persona("phantom");
        f.make_persona("kai");
        let config = f.config("phantom");
        let healed =
            heal_default_persona_if_broken_in(&config, &mut none_out(), None, &f.state_path)
                .unwrap();
        assert_eq!(healed.as_deref(), Some("phantom"));
        assert!(f.state().default_persona.is_none());
    }

    #[test]
    fn provenance_reports_state_then_config_then_builtin() {
        let f = Fixture::new();
        let config = f.config("phantom");
        let toml_path = config.config_path.clone();
        fs::write(&toml_path, "default_persona = \"fromtoml\"\n").unwrap();
        fs::write(&f.state_path, "{\"default_persona\":\"fromstate\"}").unwrap();
        assert_eq!(
            default_persona_provenance_in(&config, &f.state_path).unwrap(),
            "state"
        );
        fs::remove_file(&f.state_path).unwrap();
        assert_eq!(
            default_persona_provenance_in(&config, &f.state_path).unwrap(),
            "config"
        );
        fs::remove_file(&toml_path).unwrap();
        assert_eq!(
            default_persona_provenance_in(&config, &f.state_path).unwrap(),
            "builtin"
        );
    }

    #[test]
    fn empty_config_layer_default_persona_reports_builtin() {
        let f = Fixture::new();
        let config = f.config("phantom");
        fs::write(config.config_path.clone(), "default_persona = \"\"\n").unwrap();
        assert_eq!(
            default_persona_provenance_in(&config, &f.state_path).unwrap(),
            "builtin"
        );
    }

    #[test]
    fn adopt_legacy_writes_toml_and_mutates_the_in_memory_default() {
        let f = Fixture::new();
        let mut config = f.config("phantom");
        let toml_path = config.config_path.clone();
        fs::write(
            &toml_path,
            "update_channel = \"preview\"\nautostart_personas = [\"lena\"]\n\n[harnesses]\nchain = [\"pi\"]\n",
        )
        .unwrap();
        adopt_legacy_default_persona(&mut config, "lena").unwrap();
        assert_eq!(config.default_persona, "lena");
        let toml = fs::read_to_string(&toml_path).unwrap();
        assert!(toml.contains("default_persona = \"lena\""));
        assert!(toml.contains("update_channel = \"preview\""));
        assert!(toml.contains("[harnesses]"));
        assert_eq!(
            default_persona_provenance_in(&config, &f.state_path).unwrap(),
            "config"
        );
    }

    #[test]
    fn write_default_persona_clears_the_field_on_null() {
        let f = Fixture::new();
        write_default_persona_in(Some("kai"), &f.state_path).unwrap();
        assert_eq!(f.state().default_persona.as_deref(), Some("kai"));
        write_default_persona_in(None, &f.state_path).unwrap();
        assert!(f.state().default_persona.is_none());
    }

    #[test]
    fn autostart_personas_preserves_order_and_removes_when_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let personas_dir = tmp.path().join("personas");
        fs::create_dir_all(&personas_dir).unwrap();
        let mut config = make_config(&personas_dir, "phantom");
        let toml_path = config.config_path.clone();
        fs::write(&toml_path, "autostart_personas = [\"lena\", \"kai\"]\n").unwrap();
        let chosen =
            write_autostart_personas(&mut config, &["kai".to_string(), "new".to_string()]).unwrap();
        assert_eq!(chosen, vec!["kai".to_string(), "new".to_string()]);
        assert_eq!(
            config.autostart_personas,
            Some(vec!["kai".to_string(), "new".to_string()])
        );
        let toml = read_config_toml(&toml_path).unwrap();
        assert_eq!(
            toml.get("autostart_personas"),
            Some(&TomlValue::Array(vec![
                TomlValue::String("kai".into()),
                TomlValue::String("new".into()),
            ]))
        );
        write_autostart_personas(&mut config, &[]).unwrap();
        assert_eq!(config.autostart_personas, Some(Vec::new()));
        assert!(read_config_toml(&toml_path)
            .unwrap()
            .get("autostart_personas")
            .is_none());
    }

    #[test]
    fn autostart_mode_writes_and_clears_the_table() {
        let tmp = tempfile::tempdir().unwrap();
        let personas_dir = tmp.path().join("personas");
        fs::create_dir_all(&personas_dir).unwrap();
        let mut config = make_config(&personas_dir, "phantom");
        let toml_path = config.config_path.clone();
        write_autostart_mode(&mut config, "kai", Some("boot")).unwrap();
        assert_eq!(
            config.autostart_modes,
            Some(std::collections::BTreeMap::from([(
                "kai".to_string(),
                "boot".to_string()
            )]))
        );
        let toml = read_config_toml(&toml_path).unwrap();
        assert_eq!(
            toml.get("autostart_modes")
                .and_then(|v| v.get("kai"))
                .and_then(|v| v.as_str()),
            Some("boot")
        );
        write_autostart_mode(&mut config, "kai", None).unwrap();
        assert_eq!(
            config.autostart_modes,
            Some(std::collections::BTreeMap::new())
        );
        assert!(read_config_toml(&toml_path)
            .unwrap()
            .get("autostart_modes")
            .is_none());
    }
}
