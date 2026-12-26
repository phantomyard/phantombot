//! Autostart reconciler (src/lib/autostartReconcile.ts).
//!
//! The reconciler runs UNPROMPTED on every TUI and daemon start and rewrites
//! the user's config.toml, so the planner is total and pure and its safety
//! invariants are fuzzed directly:
//!
//! 1. Never adds an `autostart_personas` slot — a repair cannot make a
//!    persona boot.
//! 2. Never writes an `[autostart_modes]` record for a missing persona.
//! 3. Never invents `boot` without a probe that witnessed it.
//! 4. Never leaves a served, existing persona unlabelled.
//! 5. Idempotent: re-planning the applied result is a no-op.

use std::collections::{BTreeMap, BTreeSet};

use crate::config::Config;
use crate::log;

/// `AutostartMode` in the TS module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AutostartMode {
    Login,
    Boot,
}

impl AutostartMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AutostartMode::Login => "login",
            AutostartMode::Boot => "boot",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "login" => Some(AutostartMode::Login),
            "boot" => Some(AutostartMode::Boot),
            _ => None,
        }
    }
}

/// `DefaultPersonaSource` in personaDefault.ts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultPersonaSource {
    Env,
    State,
    Config,
    Builtin,
}

impl DefaultPersonaSource {
    pub fn parse(s: &str) -> Self {
        match s {
            "env" => DefaultPersonaSource::Env,
            "state" => DefaultPersonaSource::State,
            "config" => DefaultPersonaSource::Config,
            _ => DefaultPersonaSource::Builtin,
        }
    }
}

/// Every fact the planner is allowed to know. No I/O below this line.
#[derive(Debug, Clone, PartialEq)]
pub struct AutostartFacts {
    /// Persona directories that actually exist. Empty means "could not read".
    pub personas_on_disk: Vec<String>,
    /// The resolved host default persona, if any.
    pub default_persona: Option<String>,
    /// Where the default came from. `Builtin` is the bare fallback name on a
    /// host that configured nothing — never treated as served and never
    /// backfilled a mode record.
    pub default_provenance: DefaultPersonaSource,
    /// `autostart_personas` exactly as configured, order preserved.
    pub autostart_personas: Vec<String>,
    /// `[autostart_modes]` exactly as configured.
    pub autostart_modes: BTreeMap<String, AutostartMode>,
    /// Per-persona boot probe. `Some(true/false)` is a provenance-carrying
    /// answer; `None` means "this platform cannot tell a Boot choice from an
    /// installer default" — Linux, and any probe that threw. None NEVER
    /// overrides a record.
    pub boot_probe: BTreeMap<String, Option<bool>>,
}

/// One `[autostart_modes]` write. `to: None` means "delete this record".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeChange {
    pub persona: String,
    pub from: Option<AutostartMode>,
    pub to: Option<AutostartMode>,
    pub reason: String,
}

/// The `autostart_personas` rewrite, set only when the list needs changing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartPersonasChange {
    pub from: Vec<String>,
    pub to: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AutostartPlan {
    /// True when the recorded default names no persona that exists on disk.
    pub heal_default_persona: bool,
    pub autostart_personas: Option<AutostartPersonasChange>,
    pub modes: Vec<ModeChange>,
    /// Nothing to do — the common case on a healthy host.
    pub empty: bool,
}

/// Which personas the daemon serves, given a set of facts.
fn served_from(facts: &AutostartFacts, list: &[String]) -> Vec<String> {
    let mut served: Vec<String> = Vec::new();
    // A "builtin" default is a fallback name, not a choice.
    if facts.default_provenance != DefaultPersonaSource::Builtin {
        if let Some(default) = &facts.default_persona {
            served.push(default.clone());
        }
    }
    for name in list {
        if !served.contains(name) {
            served.push(name.clone());
        }
    }
    served
}

/// Compute the config writes that would make autostart match reality.
///
/// Pure. Total. Idempotent by construction.
pub fn plan_autostart_reconcile(facts: &AutostartFacts) -> AutostartPlan {
    let mut plan = AutostartPlan {
        heal_default_persona: false,
        autostart_personas: None,
        modes: Vec::new(),
        empty: true,
    };

    // GUARD: an empty persona list is ambiguous — a genuinely empty install
    // and an unreadable personas dir look identical from here, and the
    // destructive reading of the second is "delete every autostart record".
    if facts.personas_on_disk.is_empty() {
        return plan;
    }

    let exists = |name: &str| facts.personas_on_disk.iter().any(|n| n == name);

    // ── default_persona ──────────────────────────────────────────────────
    // Only flagged, never chosen here.
    if facts.default_provenance != DefaultPersonaSource::Env
        && facts.default_provenance != DefaultPersonaSource::Builtin
    {
        if let Some(default) = &facts.default_persona {
            if !exists(default) {
                plan.heal_default_persona = true;
                plan.empty = false;
            }
        }
    }

    // ── autostart_personas ───────────────────────────────────────────────
    // Prune names with no persona directory, and de-duplicate. Both are pure
    // subtraction: nothing is ever ADDED to this list.
    let mut pruned_list: Vec<String> = Vec::new();
    for name in &facts.autostart_personas {
        if !exists(name) {
            continue;
        }
        if pruned_list.contains(name) {
            continue;
        }
        pruned_list.push(name.clone());
    }
    let list_changed = pruned_list.len() != facts.autostart_personas.len()
        || pruned_list
            .iter()
            .zip(facts.autostart_personas.iter())
            .any(|(a, b)| a != b);
    if list_changed {
        let dropped: Vec<&String> = facts
            .autostart_personas
            .iter()
            .filter(|n| !pruned_list.contains(n))
            .collect();
        let reason = if !dropped.is_empty() {
            let mut seen: BTreeSet<&str> = BTreeSet::new();
            let mut uniq: Vec<&str> = Vec::new();
            for n in &dropped {
                if seen.insert(n.as_str()) {
                    uniq.push(n.as_str());
                }
            }
            format!(
                "autostart_personas named personas that do not exist: {}",
                uniq.join(", ")
            )
        } else {
            "autostart_personas contained duplicate entries".to_string()
        };
        plan.autostart_personas = Some(AutostartPersonasChange {
            from: facts.autostart_personas.clone(),
            to: pruned_list.clone(),
            reason,
        });
        plan.empty = false;
    }

    // ── [autostart_modes] ────────────────────────────────────────────────
    // Served is computed from the PRUNED list: a record must never be
    // backfilled for a persona this same plan is about to remove.
    let served: Vec<String> = served_from(facts, &pruned_list)
        .into_iter()
        .filter(|n| exists(n))
        .collect();

    for (persona, mode) in &facts.autostart_modes {
        if !exists(persona) {
            plan.modes.push(ModeChange {
                persona: persona.clone(),
                from: Some(*mode),
                to: None,
                reason: "no persona directory — stale mode record".to_string(),
            });
            continue;
        }
        let probe = facts.boot_probe.get(persona).copied().flatten();
        let Some(probe) = probe else { continue };
        let observed = if probe {
            AutostartMode::Boot
        } else {
            AutostartMode::Login
        };
        if observed != *mode {
            plan.modes.push(ModeChange {
                persona: persona.clone(),
                from: Some(*mode),
                to: Some(observed),
                reason: if observed == AutostartMode::Boot {
                    "platform starts this persona without a login, but the record said login"
                        .to_string()
                } else {
                    "recorded boot, but no boot-level job exists for this persona".to_string()
                },
            });
        }
    }

    // Backfill: every SERVED persona needs a record, or the selector renders
    // it Off. Per-persona, not all-or-nothing.
    for persona in &served {
        if facts.autostart_modes.contains_key(persona) {
            continue;
        }
        let probe = facts.boot_probe.get(persona).copied().flatten();
        let (to, reason) = if probe == Some(true) {
            (
                AutostartMode::Boot,
                "served with no mode record; platform starts it without a login",
            )
        } else {
            (
                AutostartMode::Login,
                "served with no mode record; login is the conservative label",
            )
        };
        plan.modes.push(ModeChange {
            persona: persona.clone(),
            from: None,
            to: Some(to),
            reason: reason.to_string(),
        });
    }

    if !plan.modes.is_empty() {
        plan.empty = false;
    }
    plan
}

/// Human-readable one-liner per write, for the log and for `doctor`.
pub fn describe_autostart_plan(plan: &AutostartPlan) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    if plan.heal_default_persona {
        lines.push("default_persona: names a persona that does not exist — healing".to_string());
    }
    if let Some(change) = &plan.autostart_personas {
        lines.push(format!(
            "autostart_personas: [{}] -> [{}] ({})",
            change.from.join(", "),
            change.to.join(", "),
            change.reason
        ));
    }
    for m in &plan.modes {
        lines.push(format!(
            "autostart_modes.{}: {} -> {} ({})",
            m.persona,
            m.from.map(|x| x.as_str()).unwrap_or("(none)"),
            m.to.map(|x| x.as_str()).unwrap_or("(removed)"),
            m.reason
        ));
    }
    lines
}

/// The host I/O the collector and applier need. Injected so the port stays
/// self-contained and testable; the TS module imports the same functions
/// from `personaDefault.ts` / `autostartBoot.ts`.
pub trait AutostartIo {
    fn list_persona_dirs(&self, config: &Config) -> Vec<String>;
    fn default_persona_provenance(&self, config: &Config) -> DefaultPersonaSource;
    fn probe_boot(&self, persona: &str) -> Option<bool>;
    /// Heal a broken default persona. Returns the healed name, if any.
    fn heal_default_persona(&mut self, config: &mut Config) -> Option<String>;
    fn write_autostart_personas(
        &mut self,
        config: &mut Config,
        picked: &[String],
    ) -> Result<(), String>;
    fn write_autostart_mode(
        &mut self,
        config: &mut Config,
        persona: &str,
        mode: Option<AutostartMode>,
    ) -> Result<(), String>;
}

/// Test seam: per-persona boot probe. None result = no signal.
pub type BootProbeFn<'a> = &'a dyn Fn(&str) -> Option<bool>;

/// Options for `collect_autostart_facts` / `reconcile_autostart`.
#[derive(Default)]
pub struct ReconcileOptions<'a> {
    pub boot_probe: Option<BootProbeFn<'a>>,
    pub platform: Option<&'a str>,
    /// Plan and report only — used by `doctor`, which never repairs.
    pub dry_run: bool,
}

/// `currentPlatform()` in platform.ts ("linux" | "darwin" | "windows" |
/// "unsupported").
pub fn current_platform() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "unsupported"
    }
}

fn platform_name<'a>(opts: &'a ReconcileOptions<'_>) -> &'a str {
    match opts.platform {
        Some(p) => p,
        None => current_platform(),
    }
}

/// Gather the facts for the running host.
pub fn collect_autostart_facts(
    config: &Config,
    opts: &ReconcileOptions<'_>,
    io: &dyn AutostartIo,
) -> AutostartFacts {
    let platform = platform_name(opts);
    let personas_on_disk = io.list_persona_dirs(config);

    let autostart_personas = config.autostart_personas.clone().unwrap_or_default();
    let autostart_modes: BTreeMap<String, AutostartMode> = config
        .autostart_modes
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| AutostartMode::parse(&v).map(|m| (k, m)))
        .collect();

    // Probe every persona a rule could consult: those already recorded, those
    // on the list, and the default.
    let mut interesting: BTreeSet<String> = BTreeSet::new();
    interesting.extend(autostart_modes.keys().cloned());
    interesting.extend(autostart_personas.iter().cloned());
    if !config.default_persona.is_empty() {
        interesting.insert(config.default_persona.clone());
    }

    let mut boot_probe: BTreeMap<String, Option<bool>> = BTreeMap::new();
    for persona in &interesting {
        if !personas_on_disk.contains(persona) {
            continue; // never probe a ghost
        }
        // Checked BEFORE the test seam on purpose: this is the #509
        // doctrine, not a default, so an injected probe must not smuggle a
        // `boot` inference onto Linux.
        let probe = if platform == "linux" {
            None
        } else if let Some(seam) = opts.boot_probe {
            seam(persona)
        } else {
            io.probe_boot(persona)
        };
        boot_probe.insert(persona.clone(), probe);
    }

    AutostartFacts {
        personas_on_disk,
        default_persona: if config.default_persona.is_empty() {
            None
        } else {
            Some(config.default_persona.clone())
        },
        default_provenance: io.default_persona_provenance(config),
        autostart_personas,
        autostart_modes,
        boot_probe,
    }
}

/// Collect, plan, apply. Silent when there is nothing to do, best-effort
/// when there is: a host whose config.toml is read-only is exactly the host
/// this repair exists for, and it must still start.
///
/// Returns the plan that was applied (or attempted).
pub fn reconcile_autostart(
    config: &mut Config,
    opts: &ReconcileOptions<'_>,
    io: &mut dyn AutostartIo,
) -> AutostartPlan {
    let facts = collect_autostart_facts(config, opts, io);
    let plan = plan_autostart_reconcile(&facts);
    if plan.empty || opts.dry_run {
        return plan;
    }

    // Order matters: heal the default FIRST. It is the only change that can
    // alter which personas are served, and every later write is derived from
    // a list this plan already pruned.
    if plan.heal_default_persona {
        if let Some(healed) = io.heal_default_persona(config) {
            config.default_persona = healed;
        }
    }
    if let Some(change) = &plan.autostart_personas {
        let to = change.to.clone();
        if let Err(err) = io.write_autostart_personas(config, &to) {
            log::warn(
                "autostart reconcile: autostart_personas write failed",
                &[("error", serde_json::Value::String(err))],
            );
        }
    }
    for change in &plan.modes {
        if let Err(err) = io.write_autostart_mode(config, &change.persona, change.to) {
            log::warn(
                "autostart reconcile: autostart_modes write failed",
                &[
                    ("persona", serde_json::Value::String(change.persona.clone())),
                    ("error", serde_json::Value::String(err)),
                ],
            );
        }
    }
    let changes: Vec<serde_json::Value> = describe_autostart_plan(&plan)
        .into_iter()
        .map(serde_json::Value::String)
        .collect();
    log::warn(
        "autostart reconcile: repaired autostart config",
        &[("changes", serde_json::Value::Array(changes))],
    );
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn base() -> AutostartFacts {
        AutostartFacts {
            personas_on_disk: vec!["lena".into(), "kai".into(), "jake".into()],
            default_persona: Some("lena".into()),
            default_provenance: DefaultPersonaSource::Config,
            autostart_personas: vec![],
            autostart_modes: BTreeMap::new(),
            boot_probe: BTreeMap::new(),
        }
    }

    fn modes_of(pairs: &[(&str, AutostartMode)]) -> BTreeMap<String, AutostartMode> {
        pairs.iter().map(|(p, m)| (p.to_string(), *m)).collect()
    }

    fn probe_of(pairs: &[(&str, Option<bool>)]) -> BTreeMap<String, Option<bool>> {
        pairs.iter().map(|(p, b)| (p.to_string(), *b)).collect()
    }

    fn apply_to_facts(f: &AutostartFacts, p: &AutostartPlan) -> AutostartFacts {
        let mut modes = f.autostart_modes.clone();
        for m in &p.modes {
            match m.to {
                None => {
                    modes.remove(&m.persona);
                }
                Some(mode) => {
                    modes.insert(m.persona.clone(), mode);
                }
            }
        }
        AutostartFacts {
            default_persona: if p.heal_default_persona {
                f.personas_on_disk.first().cloned()
            } else {
                f.default_persona.clone()
            },
            autostart_personas: p
                .autostart_personas
                .as_ref()
                .map(|c| c.to.clone())
                .unwrap_or_else(|| f.autostart_personas.clone()),
            autostart_modes: modes,
            ..f.clone()
        }
    }

    #[test]
    fn healthy_host_plans_nothing() {
        let mut f = base();
        f.autostart_personas = vec!["lena".into()];
        f.autostart_modes = modes_of(&[("lena", AutostartMode::Login)]);
        let plan = plan_autostart_reconcile(&f);
        assert!(plan.empty);
        assert!(!plan.heal_default_persona);
        assert!(plan.autostart_personas.is_none());
        assert!(plan.modes.is_empty());
    }

    #[test]
    fn entries_naming_missing_personas_are_pruned() {
        let mut f = base();
        f.autostart_personas = vec!["lena".into(), "ghost".into()];
        f.autostart_modes = modes_of(&[("lena", AutostartMode::Login)]);
        let plan = plan_autostart_reconcile(&f);
        let change = plan.autostart_personas.unwrap();
        assert_eq!(change.from, vec!["lena", "ghost"]);
        assert_eq!(change.to, vec!["lena"]);
        assert_eq!(
            change.reason,
            "autostart_personas named personas that do not exist: ghost"
        );
    }

    #[test]
    fn duplicates_collapse_preserving_order() {
        let mut f = base();
        f.autostart_personas = vec!["kai".into(), "lena".into(), "kai".into()];
        f.autostart_modes = modes_of(&[
            ("lena", AutostartMode::Login),
            ("kai", AutostartMode::Login),
        ]);
        let plan = plan_autostart_reconcile(&f);
        let change = plan.autostart_personas.unwrap();
        assert_eq!(change.to, vec!["kai", "lena"]);
        assert_eq!(
            change.reason,
            "autostart_personas contained duplicate entries"
        );
    }

    #[test]
    fn nothing_is_ever_added_to_the_list() {
        let mut f = base();
        f.autostart_personas = vec!["lena".into()];
        f.autostart_modes = modes_of(&[("lena", AutostartMode::Login)]);
        let plan = plan_autostart_reconcile(&f);
        assert!(plan.autostart_personas.is_none());
    }

    #[test]
    fn empty_persona_list_plans_nothing_at_all() {
        let f = AutostartFacts {
            personas_on_disk: vec![],
            autostart_personas: vec!["ghost".into()],
            autostart_modes: modes_of(&[("ghost", AutostartMode::Boot)]),
            boot_probe: probe_of(&[("ghost", Some(false))]),
            ..base()
        };
        let plan = plan_autostart_reconcile(&f);
        assert!(plan.empty);
        assert!(plan.modes.is_empty());
        assert!(plan.autostart_personas.is_none());
        assert!(!plan.heal_default_persona);
    }

    #[test]
    fn broken_default_is_flagged_for_heal() {
        let f = AutostartFacts {
            default_persona: Some("ghost".into()),
            ..base()
        };
        let plan = plan_autostart_reconcile(&f);
        assert!(plan.heal_default_persona);
        assert!(!plan.empty);
    }

    #[test]
    fn env_pinned_default_is_never_healed() {
        let f = AutostartFacts {
            default_persona: Some("ghost".into()),
            default_provenance: DefaultPersonaSource::Env,
            ..base()
        };
        let plan = plan_autostart_reconcile(&f);
        assert!(!plan.heal_default_persona);
    }

    #[test]
    fn builtin_provenance_is_neither_healed_nor_recorded() {
        let f = AutostartFacts {
            default_persona: Some("phantom".into()),
            default_provenance: DefaultPersonaSource::Builtin,
            ..base()
        };
        let plan = plan_autostart_reconcile(&f);
        assert!(!plan.heal_default_persona);
        assert!(plan.modes.is_empty());
        assert!(plan.empty);
    }

    #[test]
    fn builtin_default_that_does_not_exist_is_not_healed_either() {
        let f = AutostartFacts {
            default_persona: Some("phantom".into()),
            default_provenance: DefaultPersonaSource::Builtin,
            personas_on_disk: vec!["lena".into()],
            ..base()
        };
        let plan = plan_autostart_reconcile(&f);
        assert!(!plan.heal_default_persona);
    }

    #[test]
    fn chosen_existing_default_is_served_and_gets_a_record() {
        let plan = plan_autostart_reconcile(&base());
        assert_eq!(
            plan.modes,
            vec![ModeChange {
                persona: "lena".into(),
                from: None,
                to: Some(AutostartMode::Login),
                reason: "served with no mode record; login is the conservative label".into(),
            }]
        );
    }

    #[test]
    fn served_persona_with_no_record_is_backfilled() {
        let mut f = base();
        f.autostart_personas = vec!["kai".into()];
        let plan = plan_autostart_reconcile(&f);
        let personas: Vec<&str> = plan.modes.iter().map(|m| m.persona.as_str()).collect();
        assert_eq!(personas, vec!["lena", "kai"]);
    }

    #[test]
    fn backfill_is_per_persona_not_all_or_nothing() {
        let mut f = base();
        f.autostart_personas = vec!["kai".into(), "jake".into()];
        f.autostart_modes = modes_of(&[("lena", AutostartMode::Login)]);
        let plan = plan_autostart_reconcile(&f);
        let personas: Vec<&str> = plan.modes.iter().map(|m| m.persona.as_str()).collect();
        assert_eq!(personas, vec!["kai", "jake"]);
    }

    #[test]
    fn no_signal_never_overwrites_an_existing_record() {
        let mut f = base();
        f.autostart_modes = modes_of(&[("lena", AutostartMode::Login)]);
        f.boot_probe = probe_of(&[("lena", None)]);
        let plan = plan_autostart_reconcile(&f);
        assert!(plan.empty);
        let mut f2 = f.clone();
        f2.autostart_modes = modes_of(&[("lena", AutostartMode::Boot)]);
        let plan2 = plan_autostart_reconcile(&f2);
        assert!(plan2.empty);
    }

    #[test]
    fn no_signal_backfills_the_conservative_label() {
        let f = AutostartFacts {
            boot_probe: probe_of(&[("lena", None)]),
            ..base()
        };
        let plan = plan_autostart_reconcile(&f);
        assert_eq!(plan.modes.len(), 1);
        assert_eq!(plan.modes[0].to, Some(AutostartMode::Login));
    }

    #[test]
    fn a_probe_corrects_a_stale_record_both_directions() {
        let mut f = base();
        f.autostart_modes = modes_of(&[("lena", AutostartMode::Login)]);
        f.boot_probe = probe_of(&[("lena", Some(true))]);
        let plan = plan_autostart_reconcile(&f);
        assert_eq!(plan.modes.len(), 1);
        assert_eq!(plan.modes[0].from, Some(AutostartMode::Login));
        assert_eq!(plan.modes[0].to, Some(AutostartMode::Boot));
        assert_eq!(
            plan.modes[0].reason,
            "platform starts this persona without a login, but the record said login"
        );

        let mut f2 = f.clone();
        f2.autostart_modes = modes_of(&[("lena", AutostartMode::Boot)]);
        f2.boot_probe = probe_of(&[("lena", Some(false))]);
        let plan2 = plan_autostart_reconcile(&f2);
        assert_eq!(plan2.modes[0].to, Some(AutostartMode::Login));
        assert_eq!(
            plan2.modes[0].reason,
            "recorded boot, but no boot-level job exists for this persona"
        );
    }

    #[test]
    fn records_for_missing_personas_are_removed() {
        let mut f = base();
        f.autostart_modes = modes_of(&[
            ("lena", AutostartMode::Login),
            ("ghost", AutostartMode::Boot),
        ]);
        let plan = plan_autostart_reconcile(&f);
        let ghost = plan.modes.iter().find(|m| m.persona == "ghost").unwrap();
        assert_eq!(ghost.from, Some(AutostartMode::Boot));
        assert_eq!(ghost.to, None);
        assert_eq!(ghost.reason, "no persona directory — stale mode record");
    }

    #[test]
    fn a_plan_never_backfills_for_a_persona_it_is_pruning() {
        let mut f = base();
        f.autostart_personas = vec!["ghost".into()];
        f.autostart_modes = modes_of(&[("lena", AutostartMode::Login)]);
        let plan = plan_autostart_reconcile(&f);
        assert!(plan.modes.iter().all(|m| m.persona != "ghost"));
    }

    #[test]
    fn unserved_existing_persona_keeps_its_record() {
        let mut f = base();
        f.autostart_modes = modes_of(&[("jake", AutostartMode::Boot)]);
        let plan = plan_autostart_reconcile(&f);
        // lena gets backfilled; jake's record is untouched.
        assert_eq!(plan.modes.len(), 1);
        assert_eq!(plan.modes[0].persona, "lena");
    }

    #[test]
    fn describe_lists_each_write() {
        let mut f = base();
        f.autostart_personas = vec!["ghost".into()];
        f.autostart_modes = modes_of(&[("ghost", AutostartMode::Boot)]);
        f.boot_probe = probe_of(&[("lena", Some(true))]);
        let plan = plan_autostart_reconcile(&f);
        let lines = describe_autostart_plan(&plan);
        assert!(lines[0].starts_with("autostart_personas: [ghost] -> []"));
        assert!(lines
            .iter()
            .any(|l| l == "autostart_modes.ghost: boot -> (removed) (no persona directory — stale mode record)"));
        assert!(lines
            .iter()
            .any(|l| l.starts_with("autostart_modes.lena: (none) -> boot")));
    }

    #[test]
    fn describe_covers_the_heal_line() {
        let f = AutostartFacts {
            default_persona: Some("ghost".into()),
            ..base()
        };
        let plan = plan_autostart_reconcile(&f);
        let lines = describe_autostart_plan(&plan);
        assert_eq!(
            lines[0],
            "default_persona: names a persona that does not exist — healing"
        );
    }

    const NAMES: [&str; 6] = ["lena", "kai", "jake", "Phantom", "megan", "matt"];
    const PROVENANCE: [DefaultPersonaSource; 4] = [
        DefaultPersonaSource::Env,
        DefaultPersonaSource::State,
        DefaultPersonaSource::Config,
        DefaultPersonaSource::Builtin,
    ];

    fn lcg(seed: u64) -> impl FnMut() -> f64 {
        let mut s = seed as u32;
        move || {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            (s as f64) / 4294967296.0
        }
    }

    fn random_facts(rand: &mut impl FnMut() -> f64) -> AutostartFacts {
        fn pick(rand: &mut impl FnMut() -> f64, xs: &[usize]) -> usize {
            xs[(rand() * xs.len() as f64) as usize]
        }
        let on_disk: Vec<String> = NAMES
            .iter()
            .filter(|_| rand() < 0.6)
            .map(|s| s.to_string())
            .collect();
        let mut list: Vec<String> = NAMES
            .iter()
            .filter(|_| rand() < 0.4)
            .map(|s| s.to_string())
            .collect();
        if !list.is_empty() && rand() < 0.3 {
            list.push(list[0].clone());
        }
        let mut modes = BTreeMap::new();
        for n in NAMES {
            if rand() < 0.4 {
                let mode = if pick(rand, &[0, 1]) == 0 {
                    AutostartMode::Login
                } else {
                    AutostartMode::Boot
                };
                modes.insert(n.to_string(), mode);
            }
        }
        let mut probe = BTreeMap::new();
        for n in NAMES {
            let r = rand();
            let v = if r < 0.34 {
                None
            } else if r < 0.67 {
                Some(true)
            } else {
                Some(false)
            };
            probe.insert(n.to_string(), v);
        }
        let default_persona = if rand() < 0.9 {
            Some(NAMES[pick(rand, &[0, 1, 2, 3, 4, 5])].to_string())
        } else {
            None
        };
        AutostartFacts {
            personas_on_disk: on_disk,
            default_persona,
            default_provenance: PROVENANCE[pick(rand, &[0, 1, 2, 3])],
            autostart_personas: list,
            autostart_modes: modes,
            boot_probe: probe,
        }
    }

    #[test]
    fn invariants_hold_under_fuzz_and_plan_is_idempotent() {
        for seed in 1u64..=5000 {
            let mut rng = lcg(seed);
            let f = random_facts(&mut rng);
            let plan = plan_autostart_reconcile(&f);
            let after = apply_to_facts(&f, &plan);
            let why = format!("seed {seed}: {f:?}");

            // 1. NEVER adds an autostart slot.
            for n in &after.autostart_personas {
                assert!(f.autostart_personas.contains(n), "{why}");
            }
            // 2. Never writes a record for a persona that does not exist.
            for n in after.autostart_modes.keys() {
                if f.personas_on_disk.is_empty() {
                    continue;
                }
                assert!(f.personas_on_disk.contains(n), "{why}");
            }
            // 3. Never invents `boot` without a probe that witnessed it.
            for m in &plan.modes {
                if m.to != Some(AutostartMode::Boot) {
                    continue;
                }
                assert_eq!(
                    f.boot_probe.get(&m.persona).copied().flatten(),
                    Some(true),
                    "{why}"
                );
            }
            // 4. Never leaves a served, existing persona unlabelled.
            if !f.personas_on_disk.is_empty() {
                let mut served: Vec<String> = Vec::new();
                if after.default_provenance != DefaultPersonaSource::Builtin {
                    if let Some(d) = &after.default_persona {
                        served.push(d.clone());
                    }
                }
                served.extend(after.autostart_personas.iter().cloned());
                for n in served
                    .into_iter()
                    .filter(|n| f.personas_on_disk.contains(n))
                {
                    if plan.heal_default_persona && after.default_persona.as_deref() == Some(&n) {
                        continue;
                    }
                    assert!(after.autostart_modes.contains_key(&n), "{why}");
                }
            }
            // 5. Idempotent.
            let second = plan_autostart_reconcile(&after);
            if plan.heal_default_persona {
                continue;
            }
            assert!(second.empty, "{why}\nsecond plan: {second:?}");
        }
    }

    struct FakeIo {
        personas: Vec<String>,
        provenance: DefaultPersonaSource,
        probe: BTreeMap<String, Option<bool>>,
        healed: Option<String>,
        writes: Vec<String>,
    }

    impl AutostartIo for FakeIo {
        fn list_persona_dirs(&self, _config: &Config) -> Vec<String> {
            self.personas.clone()
        }
        fn default_persona_provenance(&self, _config: &Config) -> DefaultPersonaSource {
            self.provenance
        }
        fn probe_boot(&self, persona: &str) -> Option<bool> {
            self.probe.get(persona).copied().flatten()
        }
        fn heal_default_persona(&mut self, _config: &mut Config) -> Option<String> {
            self.healed.clone()
        }
        fn write_autostart_personas(
            &mut self,
            config: &mut Config,
            picked: &[String],
        ) -> Result<(), String> {
            config.autostart_personas = Some(picked.to_vec());
            self.writes.push(format!("list:{picked:?}"));
            Ok(())
        }
        fn write_autostart_mode(
            &mut self,
            config: &mut Config,
            persona: &str,
            mode: Option<AutostartMode>,
        ) -> Result<(), String> {
            let mut map = config.autostart_modes.clone().unwrap_or_default();
            match mode {
                None => {
                    map.remove(persona);
                }
                Some(m) => {
                    map.insert(persona.to_string(), m.as_str().to_string());
                }
            }
            config.autostart_modes = Some(map);
            self.writes.push(format!("mode:{persona}:{mode:?}"));
            Ok(())
        }
    }

    fn config_with(personas_dir: &str) -> Config {
        Config {
            default_persona: "lena".into(),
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
            personas_dir: std::path::PathBuf::from(personas_dir),
            memory_db_path: std::path::PathBuf::from("/nonexistent/memory.sqlite"),
            config_path: std::path::PathBuf::from("/nonexistent/config.toml"),
            harnesses: crate::config::Harnesses {
                chain: Vec::new(),
                personas: None,
                own_bins: None,
                instances: None,
                claude: crate::config::ClaudeHarness {
                    bin: "claude".into(),
                    model: "m".into(),
                    fallback_model: "fm".into(),
                },
                pi: crate::config::PiHarness::default(),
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

    #[test]
    fn collect_on_linux_reports_no_signal_even_with_a_test_seam() {
        let cfg = config_with("/nonexistent");
        let io = FakeIo {
            personas: vec!["lena".into()],
            provenance: DefaultPersonaSource::Config,
            probe: probe_of(&[("lena", Some(true))]),
            healed: None,
            writes: vec![],
        };
        let seam = |_: &str| Some(true);
        let opts = ReconcileOptions {
            boot_probe: Some(&seam),
            platform: Some("linux"),
            dry_run: false,
        };
        let facts = collect_autostart_facts(&cfg, &opts, &io);
        assert_eq!(facts.boot_probe.get("lena"), Some(&None));
    }

    #[test]
    fn collect_uses_the_seam_off_linux() {
        let cfg = config_with("/nonexistent");
        let io = FakeIo {
            personas: vec!["lena".into()],
            provenance: DefaultPersonaSource::Config,
            probe: probe_of(&[("lena", Some(false))]),
            healed: None,
            writes: vec![],
        };
        let seam = |_: &str| Some(true);
        let opts = ReconcileOptions {
            boot_probe: Some(&seam),
            platform: Some("darwin"),
            dry_run: false,
        };
        let facts = collect_autostart_facts(&cfg, &opts, &io);
        assert_eq!(facts.boot_probe.get("lena"), Some(&Some(true)));
    }

    #[test]
    fn collect_uses_the_io_probe_without_a_seam() {
        let cfg = config_with("/nonexistent");
        let io = FakeIo {
            personas: vec!["lena".into()],
            provenance: DefaultPersonaSource::Config,
            probe: probe_of(&[("lena", Some(true))]),
            healed: None,
            writes: vec![],
        };
        let opts = ReconcileOptions {
            boot_probe: None,
            platform: Some("darwin"),
            dry_run: false,
        };
        let facts = collect_autostart_facts(&cfg, &opts, &io);
        assert_eq!(facts.boot_probe.get("lena"), Some(&Some(true)));
    }

    #[test]
    fn collect_never_probes_a_ghost_and_defaults_provenance() {
        let mut cfg = config_with("/nonexistent");
        cfg.autostart_personas = Some(vec!["ghost".into()]);
        cfg.default_persona = String::new();
        let io = FakeIo {
            personas: vec!["lena".into()],
            provenance: DefaultPersonaSource::Builtin,
            probe: probe_of(&[("ghost", Some(true))]),
            healed: None,
            writes: vec![],
        };
        let opts = ReconcileOptions {
            boot_probe: None,
            platform: Some("darwin"),
            dry_run: false,
        };
        let facts = collect_autostart_facts(&cfg, &opts, &io);
        assert!(facts.boot_probe.is_empty());
        assert_eq!(facts.default_persona, None);
        assert_eq!(facts.default_provenance, DefaultPersonaSource::Builtin);
    }

    #[test]
    fn reconcile_dry_run_writes_nothing() {
        let mut cfg = config_with("/nonexistent");
        cfg.autostart_modes = Some(BTreeMap::new());
        let mut io = FakeIo {
            personas: vec!["lena".into()],
            provenance: DefaultPersonaSource::Config,
            probe: BTreeMap::new(),
            healed: None,
            writes: vec![],
        };
        let opts = ReconcileOptions {
            boot_probe: None,
            platform: Some("linux"),
            dry_run: true,
        };
        let plan = reconcile_autostart(&mut cfg, &opts, &mut io);
        assert!(!plan.empty);
        assert!(io.writes.is_empty());
        assert!(cfg.autostart_modes.as_ref().unwrap().is_empty());
    }

    #[test]
    fn reconcile_applies_heal_first_then_list_then_modes() {
        let mut cfg = config_with("/nonexistent");
        cfg.default_persona = "ghost".into();
        cfg.autostart_personas = Some(vec!["ghost".into()]);
        let mut io = FakeIo {
            personas: vec!["lena".into(), "kai".into()],
            provenance: DefaultPersonaSource::State,
            probe: BTreeMap::new(),
            healed: Some("lena".into()),
            writes: vec![],
        };
        let opts = ReconcileOptions {
            boot_probe: None,
            platform: Some("linux"),
            dry_run: false,
        };
        let plan = reconcile_autostart(&mut cfg, &opts, &mut io);
        assert!(plan.heal_default_persona);
        assert_eq!(cfg.default_persona, "lena");
        assert_eq!(cfg.autostart_personas, Some(vec![]));
        // The heal choice is made AFTER the plan is computed, so lena is
        // recorded on the next start, not this one.
        assert!(cfg.autostart_modes.is_none());
        assert_eq!(io.writes, vec!["list:[]"]);
    }

    #[test]
    fn reconcile_is_silent_on_a_healthy_host() {
        let mut cfg = config_with("/nonexistent");
        cfg.autostart_modes = Some(
            [("lena".to_string(), "login".to_string())]
                .into_iter()
                .collect(),
        );
        let mut io = FakeIo {
            personas: vec!["lena".into()],
            provenance: DefaultPersonaSource::Config,
            probe: BTreeMap::new(),
            healed: None,
            writes: vec![],
        };
        let opts = ReconcileOptions {
            boot_probe: None,
            platform: Some("linux"),
            dry_run: false,
        };
        let plan = reconcile_autostart(&mut cfg, &opts, &mut io);
        assert!(plan.empty);
        assert!(io.writes.is_empty());
    }

    #[test]
    fn reconcile_ignores_write_failures_best_effort() {
        struct FailingIo(FakeIo);
        impl AutostartIo for FailingIo {
            fn list_persona_dirs(&self, c: &Config) -> Vec<String> {
                self.0.list_persona_dirs(c)
            }
            fn default_persona_provenance(&self, c: &Config) -> DefaultPersonaSource {
                self.0.default_persona_provenance(c)
            }
            fn probe_boot(&self, p: &str) -> Option<bool> {
                self.0.probe_boot(p)
            }
            fn heal_default_persona(&mut self, c: &mut Config) -> Option<String> {
                self.0.heal_default_persona(c)
            }
            fn write_autostart_personas(
                &mut self,
                _c: &mut Config,
                _p: &[String],
            ) -> Result<(), String> {
                Err("read-only config.toml".into())
            }
            fn write_autostart_mode(
                &mut self,
                _c: &mut Config,
                _p: &str,
                _m: Option<AutostartMode>,
            ) -> Result<(), String> {
                Err("read-only config.toml".into())
            }
        }
        let mut cfg = config_with("/nonexistent");
        cfg.autostart_personas = Some(vec!["ghost".into()]);
        let mut io = FailingIo(FakeIo {
            personas: vec!["lena".into()],
            provenance: DefaultPersonaSource::Config,
            probe: BTreeMap::new(),
            healed: None,
            writes: vec![],
        });
        let opts = ReconcileOptions {
            boot_probe: None,
            platform: Some("linux"),
            dry_run: false,
        };
        let plan = reconcile_autostart(&mut cfg, &opts, &mut io);
        assert!(!plan.empty);
        assert_eq!(cfg.autostart_personas, Some(vec!["ghost".into()]));
    }
}
