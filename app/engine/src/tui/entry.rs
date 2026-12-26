//! The TUI launch contract (`src/tui/index.tsx` — the open-screen half).
//!
//! `resolveOpeningScreen` decides what a bare `phantombot` opens on: chat with
//! the default phantom, the Configure screen (identity there, brain missing),
//! or the New Persona wizard. `resolveLaunchOpening` wraps it in the launch
//! chain — the persona the entrypoint already resolved, the unknown-persona
//! refusal, and what happens to `--prompt` given where the app opens
//! (`seedForOpening`).
//!
//! Terminal hygiene (`enterFullScreen`, the stdin tap, signal exit) is the
//! render half of the same file and stays out of this module: this is the half
//! that carries the launch contract, testable without a terminal.
//!
//! The host is injected ([`OpeningHost`]) so every tier can be exercised on a
//! fake host; [`SystemLaunchHost`] is the production adapter over the real
//! config loader, persona list, provenance, autostart reconcile and
//! completeness checks.

use serde_json::json;

use crate::autostart_reconcile::{
    current_platform, reconcile_autostart as reconcile_autostart_with, AutostartIo,
    DefaultPersonaSource, ReconcileOptions,
};
use crate::config::Config;
use crate::persona_complete::{
    persona_completeness, PersonaCompleteness, PersonaCompletenessDeps, RequirementId, WizardStep,
};
use crate::tui::gate::{
    launch_opening_target, resolve_launch_persona, LaunchFlags, LaunchPersona, LaunchTarget,
};

/// What a launch opens on (`OpeningScreen`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpeningScreen {
    Chat,
    Configure,
    Wizard,
}

/// `resolveOpeningScreen`'s answer: the screen, the persona it is for, and
/// (wizard only) the step to resume at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opening {
    pub screen: OpeningScreen,
    pub persona: Option<String>,
    /// Set when the wizard resumes at an unsatisfied requirement's step.
    pub wizard_start_at: Option<WizardStep>,
}

/// What happens to a `--prompt` given where the app opens (`seedForOpening`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seed {
    pub prompt: Option<String>,
    pub notice: Option<String>,
}

/// The notice a dropped `--prompt` carries: the opening screen is not a READY
/// chat, so the prompt is dropped and the screen says so.
pub const PROMPT_DROPPED_NOTICE: &str =
    "--prompt was not sent: finish setting up this phantom, then ask again.";

/// What a launch resolved to: a refusal, or the screen it opens and its seed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchOpening {
    Refusal(String),
    Open {
        opening: Opening,
        /// `Some(Configure)` when the opening screen is Configure, so the
        /// App can land there directly (`startScreen` in the TS).
        start_screen: Option<OpeningScreen>,
        seed: Seed,
    },
}

/// The host state `resolveOpeningScreen` reads and repairs.
///
/// Every method mirrors one call the TS makes on `host` / `loadConfig()` /
/// `hostSnapshot()`; `&mut self` because legacy adoption and the autostart
/// reconcile mutate the host's resolved default persona.
pub trait OpeningHost {
    /// `loadConfig()`'s `defaultPersona` — the host layer's resolved default
    /// (the loader's built-in fallback is `phantom`, never empty on a real
    /// host).
    fn host_default_persona(&mut self) -> String;
    /// `hostSnapshot().personas` — every persona name on disk.
    fn persona_names(&mut self) -> Vec<String>;
    /// `defaultPersonaProvenance(host)`: `"env"` | `"state"` | `"config"` |
    /// `"builtin"`.
    fn default_persona_provenance(&mut self) -> Result<&'static str, String>;
    /// `adoptLegacyDefaultPersona(host, persona)` — writes the default and
    /// mutates the host layer.
    fn adopt_legacy_default_persona(&mut self, persona: &str) -> Result<(), String>;
    /// `reconcileAutostart(host)`.
    fn reconcile_autostart(&mut self) -> Result<(), String>;
    /// `configLayerDefaultPersona(host)`: the operator-set `default_persona`
    /// in `config.toml`, regardless of what env/state resolved on top.
    fn config_layer_default_persona(&mut self) -> Option<String>;
    /// `healDefaultPersonaIfBroken(host, undefined, preferred)`.
    fn heal_default_persona_if_broken(
        &mut self,
        preferred: Option<String>,
    ) -> Result<Option<String>, String>;
    /// `personaCompleteness(loadConfigForPersona(persona), persona)`.
    fn persona_completeness(&mut self, persona: &str) -> Result<PersonaCompleteness, String>;
    /// `log.warn(message, { error })`.
    fn warn(&mut self, message: &str, error: &str);
}

fn requirement_ok(completeness: &PersonaCompleteness, id: RequirementId) -> bool {
    completeness
        .requirements
        .iter()
        .find(|r| r.id == id)
        .map(|r| r.ok)
        .unwrap_or(false)
}

fn wizard_opening() -> Opening {
    Opening {
        screen: OpeningScreen::Wizard,
        persona: None,
        wizard_start_at: None,
    }
}

/// `resolveOpeningScreen(requested?)`: decide what the app opens on.
///
/// Three tiers, exactly as in the TS:
///
/// 0. Legacy migration first: a host with personas on disk but NO default
///    persona configured anywhere adopts the pre-#509 fallback choice
///    (resolved default, else `personas[0]`) as an explicit `default_persona`.
/// 1. No personas, no default persona, or a default whose identity is missing
///    → the New Persona wizard (resumed at the identity question when a
///    persona exists).
/// 2. A default persona with identity but no brain of its own → Configure.
/// 3. Identity + brain present → chat with the default persona.
///
/// A named `requested` persona that does not exist on disk is the wizard —
/// never a broken-default heal (that is only the configured default's case).
pub fn resolve_opening_screen(
    requested: Option<&str>,
    host: &mut dyn OpeningHost,
) -> Result<Opening, String> {
    let default_persona = host.host_default_persona();
    let personas = host.persona_names();
    if personas.is_empty() || default_persona.is_empty() {
        return Ok(wizard_opening());
    }
    // Legacy installs: gated on provenance "builtin": an explicitly-configured
    // or healed default — even a broken one — is never touched here.
    if host.default_persona_provenance().as_deref() == Ok("builtin") {
        let legacy_fallback = personas
            .iter()
            .find(|p| **p == default_persona)
            .cloned()
            .unwrap_or_else(|| personas[0].clone());
        // Best-effort: an unwritable config.toml must degrade to the
        // pre-migration screen, never abort TUI launch on the hosts this
        // migration exists to rescue.
        if let Err(err) = host.adopt_legacy_default_persona(&legacy_fallback) {
            host.warn(
                "legacy install: default-persona adoption failed; continuing unmigrated",
                &err,
            );
        }
    }
    // Generalised legacy contract for autostart: reconcile the recorded
    // autostart config against what the host actually does. Best-effort for
    // the same reason as the adoption above.
    if let Err(err) = host.reconcile_autostart() {
        host.warn(
            "legacy install: autostart reconcile failed; continuing with recorded config",
            &err,
        );
    }
    // Both repairs above may have moved the host's resolved default.
    let default_persona = host.host_default_persona();
    let wanted = requested
        .map(str::to_string)
        .unwrap_or_else(|| default_persona.clone());
    let mut target = personas.iter().find(|p| **p == wanted).cloned();
    if target.is_none() && requested.is_some() {
        return Ok(wizard_opening());
    }
    if target.is_none() {
        // Broken default — e.g. a stale state.json entry pointing at a persona
        // that no longer exists. The heal path owns broken defaults: heal ONCE
        // (preferring the operator-explicit config.toml choice), then proceed
        // as if that default had always been set. Nothing to heal → wizard.
        let layer_default = host.config_layer_default_persona();
        let healed = host.heal_default_persona_if_broken(layer_default)?;
        let Some(healed) = healed else {
            return Ok(wizard_opening());
        };
        target = personas.iter().find(|p| **p == healed).cloned();
        if target.is_none() {
            return Ok(wizard_opening());
        }
    }
    let persona = target.expect("target is Some above");
    let completeness = host.persona_completeness(&persona)?;
    // Identity is the one wizard-fixable gap. A memory-DB failure is a repair
    // case, not a setup flow (the wizard cannot fix it), so it falls through
    // to the tiers below and surfaces as the not-ready badge.
    if !requirement_ok(&completeness, RequirementId::Identity) {
        return Ok(Opening {
            screen: OpeningScreen::Wizard,
            persona: Some(persona),
            wizard_start_at: Some(completeness.resume_at),
        });
    }
    if !requirement_ok(&completeness, RequirementId::Brain) {
        return Ok(Opening {
            screen: OpeningScreen::Configure,
            persona: Some(persona),
            wizard_start_at: None,
        });
    }
    Ok(Opening {
        screen: OpeningScreen::Chat,
        persona: Some(persona),
        wizard_start_at: None,
    })
}

/// What happens to `--prompt` given where the app opens (issue #575).
///
/// Only a READY chat takes it. A fresh install (wizard) or a phantom with no
/// brain (Configure) has nothing that could run the turn, and holding the
/// prompt across a setup flow would fire it minutes later, after the user has
/// stopped expecting it — so it is dropped, and the opening screen says so.
pub fn seed_for_opening(prompt: Option<&str>, screen: OpeningScreen) -> Seed {
    let Some(prompt) = prompt else {
        return Seed::default();
    };
    if screen == OpeningScreen::Chat {
        return Seed {
            prompt: Some(prompt.to_string()),
            notice: None,
        };
    }
    Seed {
        prompt: None,
        notice: Some(PROMPT_DROPPED_NOTICE.to_string()),
    }
}

/// What the ENTRYPOINT already decided, carried to the TUI rather than worked
/// out again there (`LaunchContext`).
///
/// `persona` is the resolution the entrypoint used to pick the vault it
/// decrypted; `env_persona` is `PHANTOMBOT_PERSONA` as it stood BEFORE that
/// decryption. Both exist because the resolution and its inputs are separated
/// by a mutation of the environment: loading a persona's vault injects its
/// secrets into the same environment `PHANTOMBOT_PERSONA` is read from, so
/// "resolve the chain again downstream" is not the same question the
/// entrypoint asked. `persona` is absent only when the bootstrap threw before
/// resolving — which is also before it could load any vault, so `env_persona`
/// is still pristine in exactly the case the fallback is used.
#[derive(Debug, Clone, Default)]
pub struct LaunchContext<'a> {
    pub persona: Option<LaunchPersona>,
    pub env_persona: Option<&'a str>,
}

/// `resolveLaunchOpening(launch, host, context)`: the persona, its refusal or
/// its opening screen, and the prompt seed.
pub fn resolve_launch_opening(
    launch: &LaunchFlags,
    context: &LaunchContext<'_>,
    host: &mut dyn OpeningHost,
) -> Result<LaunchOpening, String> {
    // The entrypoint's own resolution, made BEFORE it decrypted a vault into
    // the environment — carried here, not repeated. The fallback resolves the
    // same chain against `context.env_persona` and is reached only when the
    // bootstrap threw before resolving, i.e. before any vault was opened.
    let persona = match &context.persona {
        Some(persona) => persona.clone(),
        None => {
            let default_persona = host.host_default_persona();
            resolve_launch_persona(launch, context.env_persona, &default_persona)
        }
    };
    let personas = host.persona_names();
    let target = launch_opening_target(persona, &personas);
    let requested = match target {
        LaunchTarget::Refusal(reason) => return Ok(LaunchOpening::Refusal(reason)),
        LaunchTarget::Open { requested, .. } => requested,
    };
    let opening = resolve_opening_screen(requested.as_deref(), host)?;
    let start_screen = if opening.screen == OpeningScreen::Configure {
        Some(OpeningScreen::Configure)
    } else {
        None
    };
    let seed = seed_for_opening(launch.prompt.as_deref(), opening.screen);
    Ok(LaunchOpening::Open {
        opening,
        start_screen,
        seed,
    })
}

// ---------------------------------------------------------------------------
// Production host
// ---------------------------------------------------------------------------

/// The production [`OpeningHost`]: the real config loader, the real
/// `hostSnapshot()` persona list, and the real repairs the launch may make.
pub struct SystemLaunchHost {
    config: Config,
    persona_names: Vec<String>,
}

impl SystemLaunchHost {
    /// Load the host the way `startTui` does: `loadConfig()` for the host
    /// config layer and `hostSnapshot()` for the persona list.
    pub fn load() -> Result<Self, String> {
        let config = crate::config::load(None).map_err(|e| e.to_string())?;
        let snapshot = crate::tui::snapshot::host_snapshot().map_err(|e| e.to_string())?;
        Ok(Self::with_config(config, &snapshot))
    }

    /// The host around an already-taken `hostSnapshot()`: the config is loaded
    /// here and the persona list comes from the snapshot, so the launch reads
    /// the host once instead of snapshotting it a second time.
    pub fn from_snapshot(snapshot: &crate::tui::snapshot::HostSnapshot) -> Result<Self, String> {
        let config = crate::config::load(None).map_err(|e| e.to_string())?;
        Ok(Self::with_config(config, snapshot))
    }

    fn with_config(config: Config, snapshot: &crate::tui::snapshot::HostSnapshot) -> Self {
        Self {
            config,
            persona_names: snapshot.personas.iter().map(|p| p.name.clone()).collect(),
        }
    }

    /// The configured default persona, before any launch repair moves it.
    pub fn default_persona(&self) -> &str {
        &self.config.default_persona
    }

    /// The persona names this host loaded, as `resolve_launch_opening` sees
    /// them.
    pub fn persona_names(&self) -> &[String] {
        &self.persona_names
    }
}

/// The production [`AutostartIo`]: the same persona/config helpers the TS
/// `reconcileAutostart` imports from `personaDefault.ts` and `autostartBoot.ts`.
struct SystemAutostartIo;

impl AutostartIo for SystemAutostartIo {
    fn list_persona_dirs(&self, config: &Config) -> Vec<String> {
        crate::persona_default::list_persona_dirs(config)
    }

    fn default_persona_provenance(&self, config: &Config) -> DefaultPersonaSource {
        DefaultPersonaSource::parse(
            crate::persona_default::default_persona_provenance(config).unwrap_or("builtin"),
        )
    }

    fn probe_boot(&self, persona: &str) -> Option<bool> {
        if current_platform() == "linux" {
            // Linux: boot is record-expressed only, nothing to probe.
            return None;
        }
        let mut paths = crate::services::autostart_boot::BootStatePaths::default();
        Some(crate::services::autostart_boot::probe_boot_state(
            persona, &mut paths,
        ))
    }

    fn heal_default_persona(&mut self, config: &mut Config) -> Option<String> {
        let preferred = crate::persona_default::config_layer_default_persona(config);
        match crate::persona_default::heal_default_persona_if_broken(
            config,
            &mut |_| {},
            preferred.as_deref(),
        ) {
            Ok(healed) => healed,
            Err(err) => {
                crate::log::warn(
                    "autostart reconcile: default_persona heal failed",
                    &[("error", json!(err))],
                );
                None
            }
        }
    }

    fn write_autostart_personas(
        &mut self,
        config: &mut Config,
        picked: &[String],
    ) -> Result<(), String> {
        crate::persona_default::write_autostart_personas(config, picked).map(|_| ())
    }

    fn write_autostart_mode(
        &mut self,
        config: &mut Config,
        persona: &str,
        mode: Option<crate::autostart_reconcile::AutostartMode>,
    ) -> Result<(), String> {
        crate::persona_default::write_autostart_mode(config, persona, mode.map(|m| m.as_str()))
    }
}

impl OpeningHost for SystemLaunchHost {
    fn host_default_persona(&mut self) -> String {
        self.config.default_persona.clone()
    }

    fn persona_names(&mut self) -> Vec<String> {
        self.persona_names.clone()
    }

    fn default_persona_provenance(&mut self) -> Result<&'static str, String> {
        crate::persona_default::default_persona_provenance(&self.config)
    }

    fn adopt_legacy_default_persona(&mut self, persona: &str) -> Result<(), String> {
        crate::persona_default::adopt_legacy_default_persona(&mut self.config, persona)
    }

    fn reconcile_autostart(&mut self) -> Result<(), String> {
        let mut io = SystemAutostartIo;
        reconcile_autostart_with(&mut self.config, &ReconcileOptions::default(), &mut io);
        Ok(())
    }

    fn config_layer_default_persona(&mut self) -> Option<String> {
        crate::persona_default::config_layer_default_persona(&self.config)
    }

    fn heal_default_persona_if_broken(
        &mut self,
        preferred: Option<String>,
    ) -> Result<Option<String>, String> {
        crate::persona_default::heal_default_persona_if_broken(
            &self.config,
            &mut |_| {},
            preferred.as_deref(),
        )
    }

    fn persona_completeness(&mut self, persona: &str) -> Result<PersonaCompleteness, String> {
        let config = crate::config::load_for_persona(persona).map_err(|e| e.to_string())?;
        Ok(persona_completeness(
            &config,
            persona,
            &PersonaCompletenessDeps::default(),
        ))
    }

    fn warn(&mut self, message: &str, error: &str) {
        crate::log::warn(message, &[("error", json!(error))]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona_complete::PersonaRequirement;
    use crate::tui::gate::LaunchPersonaSource;

    fn completeness(
        persona: &str,
        identity_ok: bool,
        brain_ok: bool,
        resume_at: WizardStep,
    ) -> PersonaCompleteness {
        PersonaCompleteness {
            persona: persona.to_string(),
            complete: identity_ok && brain_ok,
            requirements: vec![
                PersonaRequirement {
                    step: WizardStep::Identity,
                    id: RequirementId::Brain,
                    ok: brain_ok,
                    detail: String::new(),
                },
                PersonaRequirement {
                    step: WizardStep::Identity,
                    id: RequirementId::Identity,
                    ok: identity_ok,
                    detail: String::new(),
                },
            ],
            resume_at,
        }
    }

    /// A scripted host: every repair the launch may attempt is recorded and
    /// answered from fixed fields.
    struct FakeHost {
        default_persona: String,
        personas: Vec<String>,
        provenance: Result<&'static str, String>,
        adopt_result: Result<(), String>,
        reconcile_result: Result<(), String>,
        layer_default: Option<String>,
        heal: Result<Option<String>, String>,
        completeness: Vec<(String, PersonaCompleteness)>,
        // recorded calls
        adopted: Vec<String>,
        reconciled: bool,
        healed_preferred: Vec<Option<String>>,
        warnings: Vec<String>,
        host_reads: usize,
    }

    impl FakeHost {
        fn new(default_persona: &str, personas: &[&str]) -> Self {
            FakeHost {
                default_persona: default_persona.to_string(),
                personas: personas.iter().map(|s| s.to_string()).collect(),
                provenance: Ok("config"),
                adopt_result: Ok(()),
                reconcile_result: Ok(()),
                layer_default: None,
                heal: Ok(None),
                completeness: Vec::new(),
                adopted: Vec::new(),
                reconciled: false,
                healed_preferred: Vec::new(),
                warnings: Vec::new(),
                host_reads: 0,
            }
        }

        fn with_completeness(mut self, persona: &str, c: PersonaCompleteness) -> Self {
            self.completeness.push((persona.to_string(), c));
            self
        }

        fn complete_for(&self, persona: &str) -> PersonaCompleteness {
            self.completeness
                .iter()
                .find(|(p, _)| p == persona)
                .map(|(_, c)| c.clone())
                .unwrap_or_else(|| completeness(persona, true, true, WizardStep::Done))
        }
    }

    impl OpeningHost for FakeHost {
        fn host_default_persona(&mut self) -> String {
            self.host_reads += 1;
            self.default_persona.clone()
        }

        fn persona_names(&mut self) -> Vec<String> {
            self.personas.clone()
        }

        fn default_persona_provenance(&mut self) -> Result<&'static str, String> {
            self.provenance.clone()
        }

        fn adopt_legacy_default_persona(&mut self, persona: &str) -> Result<(), String> {
            self.adopted.push(persona.to_string());
            match &self.adopt_result {
                Ok(()) => {
                    self.default_persona = persona.to_string();
                    Ok(())
                }
                Err(err) => Err(err.clone()),
            }
        }

        fn reconcile_autostart(&mut self) -> Result<(), String> {
            self.reconciled = true;
            self.reconcile_result.clone()
        }

        fn config_layer_default_persona(&mut self) -> Option<String> {
            self.layer_default.clone()
        }

        fn heal_default_persona_if_broken(
            &mut self,
            preferred: Option<String>,
        ) -> Result<Option<String>, String> {
            self.healed_preferred.push(preferred);
            self.heal.clone()
        }

        fn persona_completeness(&mut self, persona: &str) -> Result<PersonaCompleteness, String> {
            Ok(self.complete_for(persona))
        }

        fn warn(&mut self, message: &str, _error: &str) {
            self.warnings.push(message.to_string());
        }
    }

    // ── resolve_opening_screen ─────────────────────────────────────────────

    #[test]
    fn no_personas_opens_the_wizard() {
        let mut host = FakeHost::new("phantom", &[]);
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(opened.screen, OpeningScreen::Wizard);
        assert_eq!(opened.persona, None);
        assert_eq!(opened.wizard_start_at, None);
        // The tier-0/1 checks happen before any repair runs.
        assert!(!host.reconciled);
        assert!(host.adopted.is_empty());
    }

    #[test]
    fn empty_default_persona_opens_the_wizard() {
        let mut host = FakeHost::new("", &["omar"]);
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(opened.screen, OpeningScreen::Wizard);
    }

    #[test]
    fn builtin_provenance_adopts_the_legacy_fallback_before_choosing() {
        // No persona named "phantom": the pre-#509 fallback resolved to
        // personas[0], so "omar" is adopted as the explicit default and opened.
        let mut host = FakeHost::new("phantom", &["bob", "omar"]);
        host.provenance = Ok("builtin");
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(host.adopted, vec!["bob".to_string()]);
        assert_eq!(opened.screen, OpeningScreen::Chat);
        assert_eq!(opened.persona.as_deref(), Some("bob"));
        assert!(host.reconciled);
    }

    #[test]
    fn builtin_provenance_keeps_a_default_that_exists() {
        let mut host = FakeHost::new("omar", &["bob", "omar"]);
        host.provenance = Ok("builtin");
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(host.adopted, vec!["omar".to_string()]);
        assert_eq!(opened.persona.as_deref(), Some("omar"));
    }

    #[test]
    fn explicit_provenance_never_adopts() {
        for provenance in ["env", "state", "config"] {
            let mut host = FakeHost::new("omar", &["omar"]);
            host.provenance = Ok(provenance);
            let opened = resolve_opening_screen(None, &mut host).unwrap();
            assert!(host.adopted.is_empty(), "provenance {provenance} adopted");
            assert_eq!(opened.screen, OpeningScreen::Chat);
        }
    }

    #[test]
    fn adoption_failure_is_best_effort() {
        let mut host = FakeHost::new("omar", &["omar"]);
        host.provenance = Ok("builtin");
        host.adopt_result = Err("read-only config.toml".into());
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(
            host.warnings,
            vec!["legacy install: default-persona adoption failed; continuing unmigrated"]
        );
        assert_eq!(opened.screen, OpeningScreen::Chat);
        assert_eq!(opened.persona.as_deref(), Some("omar"));
    }

    #[test]
    fn reconcile_failure_is_best_effort() {
        let mut host = FakeHost::new("omar", &["omar"]);
        host.reconcile_result = Err("config.toml is read-only".into());
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(
            host.warnings,
            vec!["legacy install: autostart reconcile failed; continuing with recorded config"]
        );
        assert_eq!(opened.screen, OpeningScreen::Chat);
    }

    #[test]
    fn reconcile_may_heal_the_default_before_choosing() {
        // The reconcile moves the host's resolved default; the opening follows
        // the host's post-repair state.
        struct HealInReconcile {
            default_persona: String,
            personas: Vec<String>,
        }
        impl OpeningHost for HealInReconcile {
            fn host_default_persona(&mut self) -> String {
                self.default_persona.clone()
            }
            fn persona_names(&mut self) -> Vec<String> {
                self.personas.clone()
            }
            fn default_persona_provenance(&mut self) -> Result<&'static str, String> {
                Ok("config")
            }
            fn adopt_legacy_default_persona(&mut self, _p: &str) -> Result<(), String> {
                Ok(())
            }
            fn reconcile_autostart(&mut self) -> Result<(), String> {
                self.default_persona = "omar".to_string();
                Ok(())
            }
            fn config_layer_default_persona(&mut self) -> Option<String> {
                None
            }
            fn heal_default_persona_if_broken(
                &mut self,
                _preferred: Option<String>,
            ) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn persona_completeness(
                &mut self,
                persona: &str,
            ) -> Result<PersonaCompleteness, String> {
                Ok(completeness(persona, true, true, WizardStep::Done))
            }
            fn warn(&mut self, _m: &str, _e: &str) {}
        }
        let mut host = HealInReconcile {
            default_persona: "ghost".to_string(),
            personas: vec!["omar".to_string()],
        };
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(opened.screen, OpeningScreen::Chat);
        assert_eq!(opened.persona.as_deref(), Some("omar"));
    }

    #[test]
    fn requested_persona_that_exists_opens() {
        let mut host = FakeHost::new("omar", &["bob", "omar"]);
        let opened = resolve_opening_screen(Some("bob"), &mut host).unwrap();
        assert_eq!(opened.screen, OpeningScreen::Chat);
        assert_eq!(opened.persona.as_deref(), Some("bob"));
    }

    #[test]
    fn requested_persona_that_does_not_exist_is_the_wizard() {
        // A request is not the broken-default case: no heal is attempted.
        let mut host = FakeHost::new("omar", &["omar"]);
        let opened = resolve_opening_screen(Some("kia"), &mut host).unwrap();
        assert_eq!(opened.screen, OpeningScreen::Wizard);
        assert_eq!(opened.persona, None);
        assert!(host.healed_preferred.is_empty());
    }

    #[test]
    fn broken_default_heals_once_with_the_config_layer_preference() {
        let mut host = FakeHost::new("ghost", &["omar", "bob"]);
        host.layer_default = Some("bob".into());
        host.heal = Ok(Some("bob".into()));
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(host.healed_preferred, vec![Some("bob".to_string())]);
        assert_eq!(opened.screen, OpeningScreen::Chat);
        assert_eq!(opened.persona.as_deref(), Some("bob"));
    }

    #[test]
    fn broken_default_with_nothing_to_heal_opens_the_wizard() {
        let mut host = FakeHost::new("ghost", &["omar"]);
        host.heal = Ok(None);
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(opened.screen, OpeningScreen::Wizard);
        assert_eq!(opened.persona, None);
    }

    #[test]
    fn healed_name_that_still_does_not_exist_opens_the_wizard() {
        let mut host = FakeHost::new("ghost", &["omar"]);
        host.heal = Ok(Some("still-ghost".into()));
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(opened.screen, OpeningScreen::Wizard);
    }

    #[test]
    fn broken_default_heal_error_propagates() {
        let mut host = FakeHost::new("ghost", &["omar"]);
        host.heal = Err("state.json unwritable".into());
        let err = resolve_opening_screen(None, &mut host).unwrap_err();
        assert_eq!(err, "state.json unwritable");
    }

    #[test]
    fn missing_identity_resumes_the_wizard_at_the_requirement_step() {
        let mut host = FakeHost::new("omar", &["omar"]).with_completeness(
            "omar",
            completeness("omar", false, false, WizardStep::Identity),
        );
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(opened.screen, OpeningScreen::Wizard);
        assert_eq!(opened.persona.as_deref(), Some("omar"));
        assert_eq!(opened.wizard_start_at, Some(WizardStep::Identity));
    }

    #[test]
    fn identity_present_but_no_brain_opens_configure() {
        let mut host = FakeHost::new("omar", &["omar"])
            .with_completeness("omar", completeness("omar", true, false, WizardStep::Tone));
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(opened.screen, OpeningScreen::Configure);
        assert_eq!(opened.persona.as_deref(), Some("omar"));
        assert_eq!(opened.wizard_start_at, None);
    }

    #[test]
    fn identity_and_brain_present_open_chat() {
        let mut host = FakeHost::new("omar", &["omar"]);
        let opened = resolve_opening_screen(None, &mut host).unwrap();
        assert_eq!(opened.screen, OpeningScreen::Chat);
        assert_eq!(opened.persona.as_deref(), Some("omar"));
        assert_eq!(opened.wizard_start_at, None);
    }

    #[test]
    fn missing_requirement_row_is_not_ok() {
        // A completeness result without the identity row cannot vouch for it.
        struct MissingRow;
        impl OpeningHost for MissingRow {
            fn host_default_persona(&mut self) -> String {
                "omar".into()
            }
            fn persona_names(&mut self) -> Vec<String> {
                vec!["omar".into()]
            }
            fn default_persona_provenance(&mut self) -> Result<&'static str, String> {
                Ok("config")
            }
            fn adopt_legacy_default_persona(&mut self, _p: &str) -> Result<(), String> {
                Ok(())
            }
            fn reconcile_autostart(&mut self) -> Result<(), String> {
                Ok(())
            }
            fn config_layer_default_persona(&mut self) -> Option<String> {
                None
            }
            fn heal_default_persona_if_broken(
                &mut self,
                _p: Option<String>,
            ) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn persona_completeness(
                &mut self,
                _persona: &str,
            ) -> Result<PersonaCompleteness, String> {
                Ok(PersonaCompleteness {
                    persona: "omar".into(),
                    complete: false,
                    requirements: vec![],
                    resume_at: WizardStep::Name,
                })
            }
            fn warn(&mut self, _m: &str, _e: &str) {}
        }
        let opened = resolve_opening_screen(None, &mut MissingRow).unwrap();
        assert_eq!(opened.screen, OpeningScreen::Wizard);
        assert_eq!(opened.wizard_start_at, Some(WizardStep::Name));
    }

    // ── seed_for_opening ───────────────────────────────────────────────────

    #[test]
    fn no_prompt_seeds_nothing() {
        for screen in [
            OpeningScreen::Chat,
            OpeningScreen::Configure,
            OpeningScreen::Wizard,
        ] {
            assert_eq!(seed_for_opening(None, screen), Seed::default());
        }
    }

    #[test]
    fn a_ready_chat_takes_the_prompt_verbatim() {
        let seed = seed_for_opening(Some("check the deploy"), OpeningScreen::Chat);
        assert_eq!(seed.prompt.as_deref(), Some("check the deploy"));
        assert_eq!(seed.notice, None);
    }

    #[test]
    fn a_setup_screen_drops_the_prompt_and_says_so() {
        for screen in [OpeningScreen::Configure, OpeningScreen::Wizard] {
            let seed = seed_for_opening(Some("check the deploy"), screen);
            assert_eq!(seed.prompt, None);
            assert_eq!(seed.notice.as_deref(), Some(PROMPT_DROPPED_NOTICE));
        }
    }

    // ── resolve_launch_opening ─────────────────────────────────────────────

    fn launch(prompt: Option<&str>, persona: Option<&str>) -> LaunchFlags {
        LaunchFlags {
            prompt: prompt.map(str::to_string),
            persona: persona.map(str::to_string),
        }
    }

    #[test]
    fn context_persona_is_carried_not_re_resolved() {
        // The entrypoint resolved "bob" before the vault load; the launch flag
        // names "omar" — the carried resolution wins.
        let mut host = FakeHost::new("omar", &["bob", "omar"]);
        let ctx = LaunchContext {
            persona: Some(LaunchPersona {
                name: "bob".into(),
                source: LaunchPersonaSource::Flag,
            }),
            env_persona: Some("elsewhere"),
        };
        let opened = resolve_launch_opening(&launch(None, Some("omar")), &ctx, &mut host).unwrap();
        match opened {
            LaunchOpening::Open { opening, seed, .. } => {
                assert_eq!(opening.persona.as_deref(), Some("bob"));
                assert_eq!(opening.screen, OpeningScreen::Chat);
                assert_eq!(seed, Seed::default());
            }
            LaunchOpening::Refusal(r) => panic!("unexpected refusal: {r}"),
        }
    }

    #[test]
    fn flag_persona_is_used_when_no_context_persona() {
        let mut host = FakeHost::new("omar", &["bob", "omar"]);
        let ctx = LaunchContext::default();
        let opened = resolve_launch_opening(&launch(None, Some("bob")), &ctx, &mut host).unwrap();
        match opened {
            LaunchOpening::Open {
                opening,
                start_screen,
                seed,
            } => {
                assert_eq!(opening.persona.as_deref(), Some("bob"));
                assert_eq!(opening.screen, OpeningScreen::Chat);
                assert_eq!(start_screen, None);
                assert_eq!(seed, Seed::default());
            }
            LaunchOpening::Refusal(r) => panic!("unexpected refusal: {r}"),
        }
    }

    #[test]
    fn env_persona_is_the_fallback_when_no_flag() {
        let mut host = FakeHost::new("omar", &["bob", "omar"]);
        let ctx = LaunchContext {
            persona: None,
            env_persona: Some("bob"),
        };
        let opened = resolve_launch_opening(&launch(None, None), &ctx, &mut host).unwrap();
        match opened {
            LaunchOpening::Open { opening, .. } => {
                assert_eq!(opening.persona.as_deref(), Some("bob"));
            }
            LaunchOpening::Refusal(r) => panic!("unexpected refusal: {r}"),
        }
    }

    #[test]
    fn unknown_flag_persona_is_refused() {
        let mut host = FakeHost::new("omar", &["omar"]);
        let ctx = LaunchContext::default();
        let opened = resolve_launch_opening(&launch(None, Some("kia")), &ctx, &mut host).unwrap();
        match opened {
            LaunchOpening::Refusal(reason) => {
                assert_eq!(reason, "no persona named 'kia' (personas: omar).");
            }
            LaunchOpening::Open { .. } => panic!("expected a refusal"),
        }
    }

    #[test]
    fn unknown_env_persona_is_refused() {
        let mut host = FakeHost::new("omar", &["omar"]);
        let ctx = LaunchContext {
            persona: None,
            env_persona: Some("kia"),
        };
        let opened = resolve_launch_opening(&launch(None, None), &ctx, &mut host).unwrap();
        match opened {
            LaunchOpening::Refusal(reason) => {
                assert!(reason.starts_with("PHANTOMBOT_PERSONA names 'kia'"));
            }
            LaunchOpening::Open { .. } => panic!("expected a refusal"),
        }
    }

    #[test]
    fn default_persona_missing_from_disk_is_not_refused() {
        // A resolved default naming a ghost is the broken-default heal path,
        // never a launch refusal.
        let mut host = FakeHost::new("ghost", &["omar"]);
        host.heal = Ok(Some("omar".into()));
        let ctx = LaunchContext::default();
        let opened = resolve_launch_opening(&launch(None, None), &ctx, &mut host).unwrap();
        match opened {
            LaunchOpening::Open { opening, .. } => {
                assert_eq!(opening.persona.as_deref(), Some("omar"));
                assert_eq!(opening.screen, OpeningScreen::Chat);
            }
            LaunchOpening::Refusal(r) => panic!("unexpected refusal: {r}"),
        }
    }

    #[test]
    fn configure_opening_carries_start_screen_and_drops_the_prompt() {
        let mut host = FakeHost::new("omar", &["omar"])
            .with_completeness("omar", completeness("omar", true, false, WizardStep::Tone));
        let ctx = LaunchContext::default();
        let opened = resolve_launch_opening(&launch(Some("hello"), None), &ctx, &mut host).unwrap();
        match opened {
            LaunchOpening::Open {
                opening,
                start_screen,
                seed,
            } => {
                assert_eq!(opening.screen, OpeningScreen::Configure);
                assert_eq!(start_screen, Some(OpeningScreen::Configure));
                assert_eq!(seed.prompt, None);
                assert_eq!(seed.notice.as_deref(), Some(PROMPT_DROPPED_NOTICE));
            }
            LaunchOpening::Refusal(r) => panic!("unexpected refusal: {r}"),
        }
    }

    #[test]
    fn chat_opening_seeds_the_prompt_and_has_no_start_screen() {
        let mut host = FakeHost::new("omar", &["omar"]);
        let ctx = LaunchContext::default();
        let opened = resolve_launch_opening(&launch(Some("hello"), None), &ctx, &mut host).unwrap();
        match opened {
            LaunchOpening::Open {
                opening,
                start_screen,
                seed,
            } => {
                assert_eq!(opening.screen, OpeningScreen::Chat);
                assert_eq!(start_screen, None);
                assert_eq!(seed.prompt.as_deref(), Some("hello"));
                assert_eq!(seed.notice, None);
            }
            LaunchOpening::Refusal(r) => panic!("unexpected refusal: {r}"),
        }
    }
}
