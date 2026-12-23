//! Port of `src/lib/personaComplete.ts` — "is a persona FINISHED", the single
//! predicate the TUI's launch gate and `phantombot doctor` share.
//!
//! Three requirements, and deliberately no more:
//!
//!   1. the persona's OWN brain (a chain recorded FOR it, with at least one
//!      binary on disk — inheriting the host chain is not a recorded choice),
//!   2. an identity (`identity.json`, the vault key derives from it),
//!   3. a memory database that opens.
//!
//! Channels are deliberately NOT part of it: a cli-only phantom is a finished
//! phantom.

use std::path::Path;

use crate::config::harness_availability::{resolve_harness_availability, HarnessAvailability};
use crate::config::native_key_copy::persona_dir;
use crate::config::persona_config::{persona_config_path, read_config_toml};
use crate::config::Config;
use crate::vault::identity::IDENTITY_FILE;

/// Wizard steps, in the order the wizard asks them (`WIZARD_STEPS`).
pub const WIZARD_STEPS: &[&str] = &["name", "identity", "tone", "done"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardStep {
    Name,
    Identity,
    Tone,
    Done,
}

impl WizardStep {
    pub fn as_str(&self) -> &'static str {
        match self {
            WizardStep::Name => "name",
            WizardStep::Identity => "identity",
            WizardStep::Tone => "tone",
            WizardStep::Done => "done",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequirementId {
    Brain,
    Identity,
    Memory,
}

impl RequirementId {
    pub fn as_str(&self) -> &'static str {
        match self {
            RequirementId::Brain => "brain",
            RequirementId::Identity => "identity",
            RequirementId::Memory => "memory",
        }
    }
}

/// One requirement, with the wizard step that satisfies it and a one-line
/// human detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonaRequirement {
    pub step: WizardStep,
    pub id: RequirementId,
    pub ok: bool,
    pub detail: String,
}

/// `personaCompleteness` result: the three requirements plus the resume step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonaCompleteness {
    pub persona: String,
    pub complete: bool,
    pub requirements: Vec<PersonaRequirement>,
    /// The wizard step to resume at: the first unsatisfied requirement's step,
    /// or `Done` when everything passes.
    pub resume_at: WizardStep,
}

/// Test seams (`PersonaCompletenessDeps` in TS). Every field is optional and
/// falls back to the production reader.
/// Test seam for the harness binary probe.
pub type HarnessResolver<'a> = &'a dyn Fn(&Config, &str) -> Option<HarnessAvailability>;
/// Test seam: the persona's OWN harness chain.
pub type LocalChainReader<'a> = &'a dyn Fn() -> Option<Vec<String>>;
/// Test seam: a path predicate (exists / opens).
pub type PathPredicate<'a> = &'a dyn Fn(&Path) -> bool;

#[derive(Default)]
pub struct PersonaCompletenessDeps<'a> {
    /// Harness binary probe; defaults to `resolve_harness_availability`.
    pub resolve_harness: Option<HarnessResolver<'a>>,
    /// The persona's OWN chain; `None` (or an absent seam) falls back to
    /// `default_local_chain`.
    pub local_chain: Option<LocalChainReader<'a>>,
    /// Does this path exist?
    pub exists: Option<PathPredicate<'a>>,
    /// Can the memory database be opened? Returns false on failure rather than
    /// throwing, so a corrupt DB stays a reportable state.
    pub memory_opens: Option<PathPredicate<'a>>,
}

/// `getIn(root, path)`: walk nested tables, `None` when any segment is absent
/// or an intermediate value is not an object.
fn get_in<'a>(root: &'a toml::Value, path: &[&str]) -> Option<&'a toml::Value> {
    let mut cur = root;
    for key in path {
        match cur {
            toml::Value::Table(t) => cur = t.get(*key)?,
            _ => return None,
        }
    }
    Some(cur)
}

/// `defaultLocalChain(config, persona)`: the harness chain recorded FOR this
/// persona, in order of precedence:
///
///   1. the persona's own config file (`<persona>/config.toml`),
///   2. a persona entry in the host file (`[harnesses.personas.<name>]`).
///
/// The bare host chain is deliberately NOT consulted: inheriting it is not a
/// recorded choice.
pub fn default_local_chain(config: &Config, persona: &str) -> Option<Vec<String>> {
    let path = persona_config_path(&config.personas_dir, persona);
    if let Ok(table) = read_config_toml(&path) {
        let root = toml::Value::Table(table);
        if let Some(toml::Value::Array(chain)) = get_in(&root, &["harnesses", "chain"]) {
            if !chain.is_empty() {
                return Some(
                    chain
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect(),
                );
            }
        }
    }
    // `config` is the persona's EFFECTIVE config, so its personas table
    // already carries the host file's `[harnesses.personas.<name>]` entry.
    config
        .harnesses
        .personas
        .as_ref()
        .and_then(|p| p.get(persona))
        .filter(|chain| !chain.is_empty())
        .cloned()
}

fn default_memory_opens(db_path: &Path) -> bool {
    crate::memory::store::open(db_path).is_ok()
}

/// `personaCompleteness(config, persona, deps)`: evaluate the three
/// requirements. `config` must already be the persona's EFFECTIVE config
/// (`loadConfigForPersona(name)`), never the default layer.
pub fn persona_completeness(
    config: &Config,
    persona: &str,
    deps: &PersonaCompletenessDeps<'_>,
) -> PersonaCompleteness {
    let path_string = |p: &Path| p.to_string_lossy().into_owned();
    let exists = |p: &Path| match deps.exists {
        Some(f) => f(p),
        None => p.exists(),
    };
    let resolve_harness = |id: &str| match deps.resolve_harness {
        Some(f) => f(config, id),
        None => {
            resolve_harness_availability(config, id, &std::env::var("PATH").unwrap_or_default())
        }
    };
    let memory_opens = |p: &Path| match deps.memory_opens {
        Some(f) => f(p),
        None => default_memory_opens(p),
    };

    // `(await deps.localChain?.()) ?? (await defaultLocalChain(...))`: an
    // injected reader returning `None` falls back to the real reader.
    let local_chain: Option<Vec<String>> = deps
        .local_chain
        .and_then(|f| f())
        .or_else(|| default_local_chain(config, persona));
    let dir = persona_dir(&config.personas_dir, persona);

    let mut requirements: Vec<PersonaRequirement> = Vec::with_capacity(3);

    // 1. Brain: the persona must have recorded its own chain, and at least one
    //    harness on it must actually resolve.
    let chain = local_chain.clone().unwrap_or_default();
    let mut brain_detail = "no brain configured — set one under Configure → Brain".to_string();
    let mut brain_ok = false;
    if local_chain.is_some() {
        for id in &chain {
            let resolved = resolve_harness(id)
                .and_then(|a| a.resolved)
                .filter(|r| !r.is_empty());
            if let Some(resolved) = resolved {
                brain_ok = true;
                brain_detail = format!("{id} → {resolved}");
                break;
            }
            brain_detail = format!("{}: none found on PATH", chain.join(" → "));
        }
    }
    requirements.push(PersonaRequirement {
        step: WizardStep::Done,
        id: RequirementId::Brain,
        ok: brain_ok,
        detail: brain_detail,
    });

    // 2. Identity: the vault key derives from this file.
    let identity_path = dir.join(IDENTITY_FILE);
    let identity_ok = exists(&identity_path);
    let identity_detail = if identity_ok {
        path_string(&identity_path)
    } else {
        format!("missing {}", path_string(&identity_path))
    };
    requirements.push(PersonaRequirement {
        step: WizardStep::Identity,
        id: RequirementId::Identity,
        ok: identity_ok,
        detail: identity_detail,
    });

    // 3. Memory database.
    let db_path = &config.memory_db_path;
    let db_ok = memory_opens(db_path);
    let db_detail = if db_ok {
        path_string(db_path)
    } else {
        format!("cannot open {}", path_string(db_path))
    };
    requirements.push(PersonaRequirement {
        step: WizardStep::Done,
        id: RequirementId::Memory,
        ok: db_ok,
        detail: db_detail,
    });

    let first_bad = requirements.iter().find(|r| !r.ok);
    PersonaCompleteness {
        persona: persona.to_string(),
        complete: first_bad.is_none(),
        resume_at: first_bad.map(|r| r.step).unwrap_or(WizardStep::Done),
        requirements,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::harness_availability::StateKey;
    use crate::config::{ClaudeHarness, Harnesses, PiHarness};
    use std::path::PathBuf;

    fn found() -> Option<HarnessAvailability> {
        Some(HarnessAvailability {
            id: "claude".into(),
            bin: "claude".into(),
            resolved: Some("/usr/bin/claude".into()),
            source: None,
            state_key: StateKey::Id,
        })
    }

    fn missing() -> Option<HarnessAvailability> {
        Some(HarnessAvailability {
            id: "claude".into(),
            bin: "claude".into(),
            resolved: None,
            source: None,
            state_key: StateKey::Id,
        })
    }

    fn make_config(personas_dir: PathBuf, memory_db: PathBuf, chain: Vec<String>) -> Config {
        Config {
            default_persona: "robbie".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 300_000,
            harness_hard_timeout_ms: 3_600_000,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 30_000,
            personas_dir,
            memory_db_path: memory_db,
            config_path: PathBuf::from("/dev/null"),
            harnesses: Harnesses {
                chain,
                personas: None,
                own_bins: None,
                instances: None,
                claude: ClaudeHarness {
                    bin: "claude".into(),
                    model: "m".into(),
                    fallback_model: "fm".into(),
                },
                pi: PiHarness::default(),
                codex: None,
            },
            channels: serde_json::Value::Null,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: serde_json::Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: serde_json::Value::Null,
            jev: None,
            p2p: None,
        }
    }

    /// A persona dir under a temp root, with or without `identity.json`.
    fn persona_on_disk(with_identity: bool) -> (tempfile::TempDir, Config) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("robbie");
        std::fs::create_dir_all(&dir).unwrap();
        if with_identity {
            std::fs::write(dir.join(IDENTITY_FILE), "{}").unwrap();
        }
        let config = make_config(
            root.path().to_path_buf(),
            root.path().join("memory.sqlite"),
            vec!["claude".into(), "pi".into()],
        );
        (root, config)
    }

    fn own_brain(chain: &[&str]) -> impl Fn() -> Option<Vec<String>> {
        let chain: Vec<String> = chain.iter().map(|s| s.to_string()).collect();
        move || Some(chain.clone())
    }

    fn no_brain() -> Option<Vec<String>> {
        None
    }

    #[test]
    fn a_phantom_with_a_brain_an_identity_and_a_memory_db_is_complete() {
        let (_root, config) = persona_on_disk(true);
        let brain = own_brain(&["claude", "pi"]);
        let deps = PersonaCompletenessDeps {
            resolve_harness: Some(&|_, _| found()),
            local_chain: Some(&brain),
            memory_opens: Some(&|_| true),
            ..Default::default()
        };
        let r = persona_completeness(&config, "robbie", &deps);
        assert!(r.complete);
        assert_eq!(r.resume_at, WizardStep::Done);
    }

    #[test]
    fn a_phantom_with_no_brain_of_its_own_is_not_ready() {
        let (_root, config) = persona_on_disk(true);
        let deps = PersonaCompletenessDeps {
            resolve_harness: Some(&|_, _| found()),
            local_chain: Some(&no_brain),
            memory_opens: Some(&|_| true),
            ..Default::default()
        };
        let r = persona_completeness(&config, "robbie", &deps);
        assert!(!r.complete);
        assert_eq!(r.resume_at, WizardStep::Done);
        let brain = r
            .requirements
            .iter()
            .find(|x| x.id == RequirementId::Brain)
            .unwrap();
        assert!(brain.detail.contains("no brain configured"));
    }

    #[test]
    fn the_default_path_reads_a_host_file_personas_table_record_as_the_brain() {
        let (_root, mut config) = persona_on_disk(true);
        config.harnesses.personas = Some(
            [("robbie".to_string(), vec!["pi".to_string()])]
                .into_iter()
                .collect(),
        );
        let deps = PersonaCompletenessDeps {
            resolve_harness: Some(&|_, _| {
                Some(HarnessAvailability {
                    id: "pi".into(),
                    bin: "pi".into(),
                    resolved: Some("/usr/bin/pi".into()),
                    source: None,
                    state_key: StateKey::Id,
                })
            }),
            memory_opens: Some(&|_| true),
            ..Default::default()
        };
        let r = persona_completeness(&config, "robbie", &deps);
        assert!(r.complete);
        assert!(
            r.requirements
                .iter()
                .find(|x| x.id == RequirementId::Brain)
                .unwrap()
                .ok
        );
    }

    #[test]
    fn the_default_path_still_ignores_the_bare_host_chain() {
        let (_root, mut config) = persona_on_disk(true);
        config.harnesses.personas = Some(
            [("someoneelse".to_string(), vec!["pi".to_string()])]
                .into_iter()
                .collect(),
        );
        let deps = PersonaCompletenessDeps {
            resolve_harness: Some(&|_, _| found()),
            memory_opens: Some(&|_| true),
            ..Default::default()
        };
        let r = persona_completeness(&config, "robbie", &deps);
        assert!(
            !r.requirements
                .iter()
                .find(|x| x.id == RequirementId::Brain)
                .unwrap()
                .ok
        );
    }

    #[test]
    fn the_default_path_reads_the_persona_own_config_file_chain() {
        let (_root, config) = persona_on_disk(true);
        let pdir = config.personas_dir.join("robbie");
        std::fs::write(pdir.join("config.toml"), "[harnesses]\nchain = [\"pi\"]\n").unwrap();
        let deps = PersonaCompletenessDeps {
            resolve_harness: Some(&|_, _| {
                Some(HarnessAvailability {
                    id: "pi".into(),
                    bin: "pi".into(),
                    resolved: Some("/usr/bin/pi".into()),
                    source: None,
                    state_key: StateKey::Id,
                })
            }),
            memory_opens: Some(&|_| true),
            ..Default::default()
        };
        assert_eq!(
            default_local_chain(&config, "robbie"),
            Some(vec!["pi".to_string()])
        );
        let r = persona_completeness(&config, "robbie", &deps);
        assert!(r.complete);
    }

    #[test]
    fn an_empty_chain_in_the_persona_file_falls_through() {
        let (_root, mut config) = persona_on_disk(true);
        let pdir = config.personas_dir.join("robbie");
        std::fs::write(pdir.join("config.toml"), "[harnesses]\nchain = []\n").unwrap();
        config.harnesses.personas = Some(
            [("robbie".to_string(), vec!["pi".to_string()])]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            default_local_chain(&config, "robbie"),
            Some(vec!["pi".to_string()])
        );
    }

    #[test]
    fn a_chain_whose_binaries_are_all_absent_is_not_a_brain() {
        let (_root, config) = persona_on_disk(true);
        let brain = own_brain(&["claude", "pi"]);
        let deps = PersonaCompletenessDeps {
            resolve_harness: Some(&|_, _| missing()),
            local_chain: Some(&brain),
            memory_opens: Some(&|_| true),
            ..Default::default()
        };
        let r = persona_completeness(&config, "robbie", &deps);
        assert!(!r.complete);
        assert_eq!(r.resume_at, WizardStep::Done);
        let brain = r
            .requirements
            .iter()
            .find(|x| x.id == RequirementId::Brain)
            .unwrap();
        assert!(!brain.ok);
        assert_eq!(brain.detail, "claude → pi: none found on PATH");
    }

    #[test]
    fn a_missing_identity_json_is_incomplete() {
        let (_root, config) = persona_on_disk(false);
        let brain = own_brain(&["claude", "pi"]);
        let deps = PersonaCompletenessDeps {
            resolve_harness: Some(&|_, _| found()),
            local_chain: Some(&brain),
            memory_opens: Some(&|_| true),
            ..Default::default()
        };
        let r = persona_completeness(&config, "robbie", &deps);
        assert!(!r.complete);
        let identity = r
            .requirements
            .iter()
            .find(|x| x.id == RequirementId::Identity)
            .unwrap();
        assert!(!identity.ok);
        assert!(identity.detail.starts_with("missing "));
        assert_eq!(r.resume_at, WizardStep::Identity);
    }

    #[test]
    fn a_memory_db_that_will_not_open_is_incomplete_and_not_resumed() {
        let (_root, config) = persona_on_disk(true);
        let brain = own_brain(&["claude", "pi"]);
        let deps = PersonaCompletenessDeps {
            resolve_harness: Some(&|_, _| found()),
            local_chain: Some(&brain),
            memory_opens: Some(&|_| false),
            ..Default::default()
        };
        let r = persona_completeness(&config, "robbie", &deps);
        assert!(!r.complete);
        assert_eq!(r.resume_at, WizardStep::Done);
        let memory = r
            .requirements
            .iter()
            .find(|x| x.id == RequirementId::Memory)
            .unwrap();
        assert!(memory.detail.starts_with("cannot open "));
    }

    #[test]
    fn the_default_memory_opener_opens_a_real_db_and_reports_a_corrupt_one() {
        let (_root, config) = persona_on_disk(true);
        let brain = own_brain(&["claude", "pi"]);
        let deps = PersonaCompletenessDeps {
            resolve_harness: Some(&|_, _| found()),
            local_chain: Some(&brain),
            ..Default::default()
        };
        let r = persona_completeness(&config, "robbie", &deps);
        assert!(r.complete, "a fresh memory.sqlite opens");

        std::fs::write(&config.memory_db_path, b"not a sqlite file at all").unwrap();
        let r = persona_completeness(&config, "robbie", &deps);
        assert!(!r.complete);
        assert_eq!(r.resume_at, WizardStep::Done);
        assert!(r
            .requirements
            .iter()
            .find(|x| x.id == RequirementId::Memory)
            .unwrap()
            .detail
            .starts_with("cannot open "));
    }

    #[test]
    fn channels_are_not_part_of_completeness() {
        let (_root, config) = persona_on_disk(true);
        let brain = own_brain(&["claude", "pi"]);
        let deps = PersonaCompletenessDeps {
            resolve_harness: Some(&|_, _| found()),
            local_chain: Some(&brain),
            memory_opens: Some(&|_| true),
            ..Default::default()
        };
        let r = persona_completeness(&config, "robbie", &deps);
        assert!(r.complete);
        let ids: Vec<&str> = r.requirements.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(ids, vec!["brain", "identity", "memory"]);
    }

    #[test]
    fn resume_at_names_identity_when_identity_is_the_gap() {
        let (_root, config) = persona_on_disk(false);
        let brain = own_brain(&["claude", "pi"]);
        let deps = PersonaCompletenessDeps {
            resolve_harness: Some(&|_, _| found()),
            local_chain: Some(&brain),
            memory_opens: Some(&|_| true),
            ..Default::default()
        };
        let r = persona_completeness(&config, "robbie", &deps);
        assert_eq!(r.resume_at, WizardStep::Identity);
        assert_ne!(r.resume_at, WizardStep::Name);
    }

    #[test]
    fn wizard_steps_keep_their_order() {
        assert_eq!(WIZARD_STEPS, &["name", "identity", "tone", "done"]);
        for (step, name) in [
            (WizardStep::Name, "name"),
            (WizardStep::Identity, "identity"),
            (WizardStep::Tone, "tone"),
            (WizardStep::Done, "done"),
        ] {
            assert_eq!(step.as_str(), name);
            assert!(WIZARD_STEPS.contains(&name));
        }
    }
}
