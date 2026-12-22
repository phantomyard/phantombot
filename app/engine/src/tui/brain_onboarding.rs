//! The first-run wizard's Brain steps (`src/tui/brainOnboarding.ts`), R8.
//!
//! Runs AFTER the wizard has created the persona (the writes need a persona to
//! target) but is presented as the wizard's continuation — the last questions
//! before the app lands somewhere real:
//!
//! 1. Primary brain — Native (default, always offered) / Claude / Codex / Pi
//!    host configuration / Skip. Host harnesses are detected live and offered
//!    ONLY when installed; nothing is installed from here.
//! 2. Skip → land in CONFIGURE, Brain row red `required`.
//! 3. Native → provider → key → model slots, configured here.
//! 4. Fallback brain — `(none)` allowed (a single-harness chain is valid).
//! 5. Test now / Skip: a REAL one-shot turn through the primary. Pass → chain
//!    saved, land in CHAT. Fail → nothing saved, land in Configure with Brain
//!    still red `required` and the actual error on screen. Skip test → chain
//!    saved, land in Configure — unverified, so no chat yet.
//!
//! Every cancel (esc) at every question lands in CONFIGURE with the config
//! untouched. Everything from the first native question onward WRITES as it
//! goes (model slots, API key, Pi auth store), so a snapshot is taken first
//! and a declined apply / failed test / cancel puts the previous brain back.

use std::collections::BTreeMap;

use serde_json::Value;

use super::brain_flow::{
    brain_menu_id, configure_native, offered_brains, BrainDeps, BrainQuestions, ChoiceOption,
    ChooseInput,
};
use super::brain_test::{BrainTestRequest, BrainTestResult};

const SKIP_NOTICE: &str = "no brain yet — Configure's Brain row (marked required) finishes setup";

const PRIMARY_DESCRIPTION: &str =
    "The primary brain answers every turn first — it is the model the phantom thinks with. The fallback, asked next, only steps in when the primary fails.";

const FALLBACK_DESCRIPTION: &str =
    "Used when the primary errors, hangs, or returns an empty reply. Leave it as (none) if you don't want a safety net — everything still works, there is just nothing to fall back to.";

/// Short harness names for notices and the test screen (menus use the long
/// labels from `brain_flow::HARNESS_LABELS`).
pub fn short_harness_label(id: &str) -> &str {
    match id {
        "native" => "Native",
        "pi-host" => "Pi (host configuration)",
        "codex" => "Codex",
        "claude" => "Claude",
        other => other,
    }
}

/// Per-harness hint under each menu row.
pub fn onboarding_hint(id: &str) -> String {
    if id == "native" {
        return "built in — provider + model routing configured here (recommended)".to_string();
    }
    let label = if id == "pi-host" {
        "pi"
    } else {
        short_harness_label(id)
    };
    format!("uses this host's {label} configuration — nothing to set up")
}

// ---------------------------------------------------------------------------
// Write snapshot / rollback (#539 review)
// ---------------------------------------------------------------------------

/// One Pi routing slot the interview may write, and its vault secret name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrainWriteSlot {
    /// `None` = the single-Pi `[harnesses.pi]` table.
    pub instance_id: Option<String>,
    pub secret_name: String,
}

/// The slots the interview can touch. Secret names resolved at wire time.
pub const BRAIN_WRITE_SLOT_IDS: [Option<&str>; 3] = [None, Some("pi-primary"), Some("pi-fallback")];

/// What one secret looked like before the interview: the persona's own vault
/// row and what this process saw in the environment — two independent facts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretPrior {
    pub vault: Option<String>,
    pub env: Option<String>,
}

/// The native engine's `models.json` image. Wrapped: a bare `None` cannot say
/// whether the file did not exist or was simply not captured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsJsonImage {
    pub text: Option<String>,
}

/// Everything the interview is about to write, captured before it starts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BrainWriteSnapshot {
    /// Key `""` = the single-Pi table.
    pub routing: BTreeMap<String, Option<Value>>,
    pub secrets: BTreeMap<String, SecretPrior>,
    pub auth: Option<String>,
    /// `None` = the caller wired no models.json store (older fixtures).
    pub models_json: Option<ModelsJsonImage>,
}

pub trait BrainSnapshotStores {
    fn snapshot_routing(&mut self, instance_id: Option<&str>) -> Option<Value>;
    /// Persona vault row only — NEVER an ambient fallback.
    fn read_vault_secret(&mut self, name: &str) -> Option<String>;
    fn snapshot_auth(&mut self) -> Option<String>;
    /// `None` = no models.json store wired; `Some(None)` = wired, no file;
    /// `Some(Some(text))` = the file text.
    fn snapshot_models_json(&mut self) -> Option<Option<String>> {
        None
    }
}

pub trait BrainRestoreStores {
    /// Returns `false` when the store reported failure.
    fn restore_routing(&mut self, table: Option<Value>, instance_id: Option<&str>) -> bool;
    fn set_vault_secret(&mut self, name: &str, value: &str) -> bool;
    fn unset_vault_secret(&mut self, name: &str) -> bool;
    fn restore_auth(&mut self, auth: Option<&str>) -> bool;
    /// `text == None` ⇒ remove the file. Implementers that cannot restore
    /// models.json return `false`: captured-but-unrestorable is an honest
    /// failure, never a false "brain unchanged".
    fn restore_models_json(&mut self, text: Option<&str>) -> bool;
}

/// Capture every store the brain interview is about to write.
pub fn snapshot_brain_writes(
    slots: &[BrainWriteSlot],
    stores: &mut dyn BrainSnapshotStores,
) -> BrainWriteSnapshot {
    let mut routing = BTreeMap::new();
    let mut secrets = BTreeMap::new();
    for slot in slots {
        let key = slot.instance_id.clone().unwrap_or_default();
        routing.insert(key, stores.snapshot_routing(slot.instance_id.as_deref()));
        let vault = stores.read_vault_secret(&slot.secret_name);
        let env = std::env::var(&slot.secret_name).ok();
        secrets.insert(slot.secret_name.clone(), SecretPrior { vault, env });
    }
    let auth = stores.snapshot_auth();
    let models_json = stores
        .snapshot_models_json()
        .map(|text| ModelsJsonImage { text });
    BrainWriteSnapshot {
        routing,
        secrets,
        auth,
        models_json,
    }
}

/// Put a `snapshot_brain_writes` result back. Returns `true` only if EVERY
/// store came back. Every store is attempted even when an earlier one fails:
/// a secret with no vault row before the interview is UNSET (never set to the
/// ambient value), and the process env is then put back as it was.
pub fn restore_brain_writes(
    snapshot: &BrainWriteSnapshot,
    stores: &mut dyn BrainRestoreStores,
) -> bool {
    let mut ok = true;
    for (key, table) in &snapshot.routing {
        let instance_id = if key.is_empty() {
            None
        } else {
            Some(key.as_str())
        };
        if !stores.restore_routing(table.clone(), instance_id) {
            ok = false;
        }
    }
    for (name, prior) in &snapshot.secrets {
        let restored = match &prior.vault {
            Some(value) => stores.set_vault_secret(name, value),
            None => stores.unset_vault_secret(name),
        };
        if !restored {
            ok = false;
        }
        match &prior.env {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    if !stores.restore_auth(snapshot.auth.as_deref()) {
        ok = false;
    }
    if let Some(image) = &snapshot.models_json {
        if !stores.restore_models_json(image.text.as_deref()) {
            ok = false;
        }
    }
    ok
}

// ---------------------------------------------------------------------------
// Questions + deps seams
// ---------------------------------------------------------------------------

/// What a one-shot harness probe answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub ok: bool,
    pub detail: String,
}

/// The wizard's question screens: the shared `BrainQuestions` plus the live
/// model-test screen.
pub trait BrainOnboardingQuestions: BrainQuestions {
    /// Is a live test screen wired?
    fn has_test_brain(&self) -> bool {
        false
    }

    /// The live model test screen (`BrainTestScreen`). `None` = no screen
    /// wired: the flow uses `note()` + `deps.probe` instead.
    fn test_brain(
        &mut self,
        request: &BrainTestRequest,
        probe: &mut dyn FnMut() -> ProbeOutcome,
    ) -> Option<BrainTestResult> {
        let _ = (request, probe);
        None
    }
}

/// The write/IO half of the onboarding flow. `BrainDeps` already carries the
/// routing/secret/auth writes and the data half; this adds what only the
/// wizard does.
pub trait BrainOnboardingDeps: BrainDeps {
    /// Live harness detection — re-run every time the flow starts.
    fn availability(&mut self) -> BTreeMap<String, Option<String>>;
    /// One real turn through the named harness. The truth, not a `which`.
    fn probe(&mut self, harness: &str) -> ProbeOutcome;
    fn maybe_prompt_restart(&mut self) {}
    /// Capture every store the interview is about to write. `None` = no
    /// snapshot wired (older fixtures): the flow then reports "brain partly
    /// saved" instead of claiming the brain is unchanged.
    fn snapshot_writes(&mut self) -> Option<BrainWriteSnapshot> {
        None
    }
    fn restore_writes(&mut self, snapshot: &BrainWriteSnapshot) -> bool {
        let _ = snapshot;
        false
    }
}

// ---------------------------------------------------------------------------
// Result
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Landing {
    /// "chat" — brain configured AND verified by a real turn.
    Chat,
    /// "configure" — anything else.
    Configure,
}

impl Landing {
    pub fn as_str(&self) -> &'static str {
        match self {
            Landing::Chat => "chat",
            Landing::Configure => "configure",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrainOnboardingResult {
    pub landing: Landing,
    pub notice: String,
    /// Set when the live test failed — the wrapper offers a restart.
    pub retry: bool,
    /// Probe error detail, when retry is set.
    pub detail: Option<String>,
}

fn configure_with(notice: &str) -> BrainOnboardingResult {
    BrainOnboardingResult {
        landing: Landing::Configure,
        notice: notice.to_string(),
        retry: false,
        detail: None,
    }
}

/// Roll the interview's writes back and report honestly. When there is no
/// snapshot (a test fixture without the dep) or the restore failed, the notice
/// says the choices were kept rather than lying about it.
fn discard(
    snapshot: Option<&BrainWriteSnapshot>,
    deps: &mut dyn BrainOnboardingDeps,
    reason: &str,
    retry: bool,
    detail: Option<String>,
) -> BrainOnboardingResult {
    let mut restored = false;
    if let Some(snapshot) = snapshot {
        restored = deps.restore_writes(snapshot);
    }
    let notice = if restored {
        format!("brain unchanged — {reason}")
    } else {
        format!("brain partly saved — {reason}")
    };
    BrainOnboardingResult {
        landing: Landing::Configure,
        notice,
        retry,
        detail,
    }
}

// ---------------------------------------------------------------------------
// The flow
// ---------------------------------------------------------------------------

/// Run the Brain steps.
///
/// A failed live test is different from a cancel: the wrapper loops the whole
/// flow back to the top so the user can fix the key/model and retest, instead
/// of being dumped in Configure (when no test screen is wired it asks first).
pub fn run_brain_onboarding(
    q: &mut dyn BrainOnboardingQuestions,
    deps: &mut dyn BrainOnboardingDeps,
) -> BrainOnboardingResult {
    loop {
        let result = run_once(q, deps);
        if !result.retry {
            return result;
        }
        if !q.has_test_brain() {
            let detail_line = result
                .detail
                .as_deref()
                .unwrap_or("")
                .split('\n')
                .next()
                .unwrap_or("");
            let again = q.choose(ChooseInput {
                title: "Brain test failed".to_string(),
                description: Some(format!(
                    "Nothing was saved. {detail_line}\nRun the brain setup again from the top to fix it — nothing was written, so you lose nothing by retrying."
                )),
                options: vec![
                    ChoiceOption {
                        value: "restart".to_string(),
                        label: "Start over (recommended)".to_string(),
                        hint: Some(
                            "run the brain setup from the top, then retest".to_string(),
                        ),
                    },
                    ChoiceOption {
                        value: "configure".to_string(),
                        label: "Back to Configure".to_string(),
                        hint: Some(
                            "leave it for now; Brain stays marked required".to_string(),
                        ),
                    },
                ],
                initial: Some("restart".to_string()),
            });
            if again.as_deref() != Some("restart") {
                return BrainOnboardingResult {
                    landing: Landing::Configure,
                    notice: result.notice,
                    retry: false,
                    detail: None,
                };
            }
        }
    }
}

fn run_once(
    q: &mut dyn BrainOnboardingQuestions,
    deps: &mut dyn BrainOnboardingDeps,
) -> BrainOnboardingResult {
    // Detected LIVE on every run: a harness installed or removed since last
    // time appears (or disappears) here, never from a cached path.
    let availability = deps.availability();
    let offered = offered_brains(&availability);
    let persona = deps.data().persona.clone().unwrap_or_default();

    // Step 1: primary. Native is the default and always offered — it is built
    // in, so there is nothing to install. Host harnesses only when found.
    let mut primary_options: Vec<ChoiceOption> = offered
        .iter()
        .map(|id| ChoiceOption {
            value: id.clone(),
            label: short_harness_label(id).to_string(),
            hint: Some(onboarding_hint(id)),
        })
        .collect();
    primary_options.push(ChoiceOption {
        value: "skip".to_string(),
        label: "Skip — set up later".to_string(),
        hint: Some("lands in Configure with Brain marked required".to_string()),
    });
    let primary = match q.choose(ChooseInput {
        title: format!("Primary brain for {persona}"),
        description: Some(PRIMARY_DESCRIPTION.to_string()),
        options: primary_options,
        initial: Some("native".to_string()),
    }) {
        Some(p) if p != "skip" => p,
        _ => return configure_with(SKIP_NOTICE),
    };

    // Step 4: fallback — (none) is a first-class answer. Native remains
    // available behind native because each occurrence becomes an independent
    // named instance.
    let mut fallback_options = vec![ChoiceOption {
        value: String::new(),
        label: "(none)".to_string(),
        hint: Some("no fallback if the primary fails".to_string()),
    }];
    for id in &offered {
        if id != &primary || id == "native" {
            fallback_options.push(ChoiceOption {
                value: id.clone(),
                label: short_harness_label(id).to_string(),
                hint: Some(onboarding_hint(id)),
            });
        }
    }
    let fallback = match q.choose(ChooseInput {
        title: "Fallback brain (optional)".to_string(),
        description: Some(FALLBACK_DESCRIPTION.to_string()),
        options: fallback_options,
        initial: Some(String::new()),
    }) {
        Some(f) => f,
        None => return configure_with("brain unchanged — finish it in Configure"),
    };

    let both_native = primary == "native" && fallback == "native";

    // Everything below this line WRITES as it goes: each model slot, the API
    // key and Pi's auth store are persisted the moment they are answered. A
    // models.json capture is part of the snapshot too (#694).
    let snapshot = deps.snapshot_writes();

    if primary == "native" {
        let cancelled = configure_native(
            q,
            deps,
            "primary",
            if both_native {
                Some("pi-primary")
            } else {
                None
            },
        );
        if cancelled {
            return discard(
                snapshot.as_ref(),
                deps,
                "finish it in Configure",
                false,
                None,
            );
        }
    }
    if fallback == "native" {
        let cancelled = configure_native(
            q,
            deps,
            "fallback",
            if both_native {
                Some("pi-fallback")
            } else {
                None
            },
        );
        if cancelled {
            return discard(
                snapshot.as_ref(),
                deps,
                "finish it in Configure",
                false,
                None,
            );
        }
    }

    let chain: Vec<String> = if both_native {
        vec!["pi-primary".to_string(), "pi-fallback".to_string()]
    } else if fallback.is_empty() {
        vec![primary.clone()]
    } else {
        vec![primary.clone(), fallback.clone()]
    };

    // Step 6: prove it. Test now / Skip.
    let primary_label = short_harness_label(&primary).to_string();
    let test_pick = match q.choose(ChooseInput {
        title: "Test the brain?".to_string(),
        description: Some(format!(
            "Sends one short prompt through {primary_label} — the same path a real conversation takes. A bad key, dead model or missing binary surfaces here, in seconds."
        )),
        options: vec![
            ChoiceOption {
                value: "test".to_string(),
                label: "Test now (recommended)".to_string(),
                hint: Some("one real turn; on success you land in chat".to_string()),
            },
            ChoiceOption {
                value: "skip".to_string(),
                label: "Skip — verify later".to_string(),
                hint: Some(
                    "saves the chain untested; lands in Configure".to_string(),
                ),
            },
        ],
        initial: Some("test".to_string()),
    }) {
        Some(p) => p,
        None => return discard(snapshot.as_ref(), deps, "finish it in Configure", false, None),
    };

    if test_pick == "test" {
        if q.has_test_brain() {
            let menu_id = brain_menu_id(Some(chain[0].as_str())).unwrap_or_default();
            let request =
                BrainTestRequest::new(persona.clone(), short_harness_label(&menu_id).to_string());
            let first = chain[0].clone();
            let mut probe = || deps.probe(&first);
            if let Some(result) = q.test_brain(&request, &mut probe) {
                return match result {
                    BrainTestResult::Success { apply, .. } => {
                        if apply {
                            deps.apply_chain(&chain);
                            deps.maybe_prompt_restart();
                            BrainOnboardingResult {
                                landing: Landing::Chat,
                                notice: format!("brain verified: {}", chain.join(" → ")),
                                retry: false,
                                detail: None,
                            }
                        } else {
                            // "No, discard and keep previous" — the chain was
                            // never applied, and now neither is anything the
                            // interview wrote.
                            discard(
                                snapshot.as_ref(),
                                deps,
                                &format!("verified {}, discarded on request", chain.join(" → ")),
                                false,
                                None,
                            )
                        }
                    }
                    BrainTestResult::Failure { retry, detail } => {
                        let first_line = detail.lines().next().unwrap_or("").to_string();
                        discard(
                            snapshot.as_ref(),
                            deps,
                            &format!("test failed: {first_line}"),
                            retry,
                            Some(detail),
                        )
                    }
                };
            }
        }

        q.note(
            &format!("Testing {primary_label}"),
            "sending one short prompt — up to a minute on a cold start",
        );
        let result = deps.probe(&chain[0]);
        if !result.ok {
            let first_line = result.detail.lines().next().unwrap_or("").to_string();
            let rolled_back = discard(
                snapshot.as_ref(),
                deps,
                &format!("test failed: {first_line}"),
                true,
                Some(result.detail.clone()),
            );
            let verdict = if rolled_back.notice.starts_with("brain unchanged") {
                "The previous brain was put back"
            } else {
                "Your choices were kept"
            };
            q.note(
                "Brain test failed",
                &format!(
                    "{}\n\n{verdict} — retry or finish in Configure.",
                    result.detail
                ),
            );
            return rolled_back;
        }
        q.note("Brain test passed", &format!("reply: {}", result.detail));
        deps.apply_chain(&chain);
        deps.maybe_prompt_restart();
        return BrainOnboardingResult {
            landing: Landing::Chat,
            notice: format!("brain verified: {}", chain.join(" → ")),
            retry: false,
            detail: None,
        };
    }

    // Skipped the test: the choices were real, so they're saved — but an
    // unverified brain doesn't earn chat. Configure is the honest landing.
    deps.apply_chain(&chain);
    deps.maybe_prompt_restart();
    BrainOnboardingResult {
        landing: Landing::Configure,
        notice: format!("brain saved (untested): {}", chain.join(" → ")),
        retry: false,
        detail: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::pi_models::PiModel;
    use crate::config::pi_routing::RoutingChoices;
    use crate::config::provider_key_probe::{KeyProbeResult, KeyProbeStatus};
    use crate::tui::brain_flow::{
        BrainDepsData, BrainRouting, ClearProviderEntryResult, ProviderEntryInput,
        ProviderEntryWrite, SearchInput, SetSecretResult, ValueInput, NONE,
    };
    use crate::turn::pi_auth_store::PiAuthWriteResult;
    use std::collections::VecDeque;
    use std::path::PathBuf;

    const KEY_ENV: &str = "PB_RS_TEST_ONBOARDING_KEY";

    fn models() -> Vec<PiModel> {
        vec![
            PiModel {
                provider: "openrouter".to_string(),
                model: "gpt-5.2".to_string(),
                supports_images: false,
            },
            PiModel {
                provider: "openrouter".to_string(),
                model: "gpt-5.2-vision".to_string(),
                supports_images: true,
            },
            PiModel {
                provider: "openrouter".to_string(),
                model: "gpt-5.2-coder".to_string(),
                supports_images: false,
            },
        ]
    }

    fn availability(pairs: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.map(|s| s.to_string())))
            .collect()
    }

    fn default_availability() -> BTreeMap<String, Option<String>> {
        availability(&[
            ("native", Some("/usr/bin/phantombot")),
            ("pi-host", Some("/usr/bin/pi")),
            ("claude", Some("/usr/bin/claude")),
            ("codex", None),
        ])
    }

    fn resolve_answer(answer: Option<String>, initial: Option<&str>) -> Option<String> {
        match answer {
            Some(a) if a == "CURRENT" => Some(initial.unwrap_or("").to_string()),
            other => other,
        }
    }

    struct TestQuestions {
        chooses: Vec<ChooseInput>,
        searches: Vec<SearchInput>,
        values: Vec<ValueInput>,
        notes: Vec<(String, String)>,
        choose_answers: VecDeque<Option<String>>,
        search_answers: VecDeque<Option<String>>,
        value_answers: VecDeque<Option<String>>,
        test_brain_result: Option<BrainTestResult>,
        test_brain_requests: Vec<BrainTestRequest>,
        test_brain_probes: Vec<ProbeOutcome>,
    }

    impl TestQuestions {
        fn new() -> Self {
            TestQuestions {
                chooses: Vec::new(),
                searches: Vec::new(),
                values: Vec::new(),
                notes: Vec::new(),
                choose_answers: VecDeque::new(),
                search_answers: VecDeque::new(),
                value_answers: VecDeque::new(),
                test_brain_result: None,
                test_brain_requests: Vec::new(),
                test_brain_probes: Vec::new(),
            }
        }

        fn with_choose(&mut self, answers: &[Option<&str>]) -> &mut Self {
            self.choose_answers = answers.iter().map(|a| a.map(|s| s.to_string())).collect();
            self
        }

        fn with_search(&mut self, answers: &[Option<&str>]) -> &mut Self {
            self.search_answers = answers.iter().map(|a| a.map(|s| s.to_string())).collect();
            self
        }

        fn with_value(&mut self, answers: &[Option<&str>]) -> &mut Self {
            self.value_answers = answers.iter().map(|a| a.map(|s| s.to_string())).collect();
            self
        }

        fn with_test_brain(&mut self, result: BrainTestResult) -> &mut Self {
            self.test_brain_result = Some(result);
            self
        }
    }

    impl BrainQuestions for TestQuestions {
        fn choose(&mut self, input: ChooseInput) -> Option<String> {
            let answer = self.choose_answers.pop_front().flatten();
            let initial = input.initial.clone();
            self.chooses.push(input);
            resolve_answer(answer, initial.as_deref())
        }

        fn search(&mut self, input: SearchInput) -> Option<String> {
            let answer = self.search_answers.pop_front().flatten();
            let initial = input.initial.clone();
            self.searches.push(input);
            resolve_answer(answer, initial.as_deref())
        }

        fn value(&mut self, input: ValueInput) -> Option<String> {
            let answer = self.value_answers.pop_front().flatten();
            self.values.push(input);
            resolve_answer(answer, Some(""))
        }

        fn note(&mut self, title: &str, body: &str) {
            self.notes.push((title.to_string(), body.to_string()));
        }
    }

    impl BrainOnboardingQuestions for TestQuestions {
        fn has_test_brain(&self) -> bool {
            self.test_brain_result.is_some()
        }

        fn test_brain(
            &mut self,
            request: &BrainTestRequest,
            probe: &mut dyn FnMut() -> ProbeOutcome,
        ) -> Option<BrainTestResult> {
            self.test_brain_requests.push(request.clone());
            self.test_brain_probes.push(probe());
            self.test_brain_result.clone()
        }
    }

    /// A stateful stand-in for the three stores the interview writes as it
    /// goes — config.toml routing, the vault secret, and Pi's auth.json —
    /// wired through the PRODUCTION snapshot/restore functions.
    struct TestDeps {
        data: BrainDepsData,
        models: Vec<PiModel>,
        availability_map: BTreeMap<String, Option<String>>,
        probe_outcomes: VecDeque<ProbeOutcome>,
        probe_calls: Vec<String>,
        restart_prompted: usize,
        chains: Vec<Vec<String>>,
        routings: Vec<(RoutingChoices, Option<String>)>,
        secrets: Vec<String>,
        auth_writes: Vec<(String, String)>,
        world_routing: Option<Value>,
        world_secret: Option<String>,
        world_auth: Option<String>,
        snapshot_enabled: bool,
        restore_enabled: bool,
    }

    impl TestDeps {
        fn new() -> Self {
            TestDeps {
                data: BrainDepsData {
                    persona: Some("batman".to_string()),
                    chain: Vec::new(),
                    availability: default_availability(),
                    routing: BrainRouting::default(),
                    stored_key: None,
                    pi_instances: BTreeMap::new(),
                    target_path: "/tmp/personas/batman/config.toml".to_string(),
                    persona_scope: true,
                },
                models: models(),
                availability_map: default_availability(),
                probe_outcomes: VecDeque::from([ProbeOutcome {
                    ok: true,
                    detail: "ready".to_string(),
                }]),
                probe_calls: Vec::new(),
                restart_prompted: 0,
                chains: Vec::new(),
                routings: Vec::new(),
                secrets: Vec::new(),
                auth_writes: Vec::new(),
                world_routing: None,
                world_secret: None,
                world_auth: None,
                snapshot_enabled: false,
                restore_enabled: false,
            }
        }

        fn world(routing: Option<Value>, secret: Option<&str>, auth: Option<&str>) -> Self {
            let mut deps = TestDeps::new();
            deps.world_routing = routing.clone();
            deps.world_secret = secret.map(|s| s.to_string());
            deps.world_auth = auth.map(|s| s.to_string());
            deps.snapshot_enabled = true;
            deps.restore_enabled = true;
            deps.data.routing = BrainRouting {
                provider: routing
                    .as_ref()
                    .and_then(|r| r.get("provider"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                primary_model: routing
                    .as_ref()
                    .and_then(|r| r.get("primaryModel"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                image_model: routing
                    .as_ref()
                    .and_then(|r| r.get("imageModel"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                coding_model: routing
                    .as_ref()
                    .and_then(|r| r.get("codingModel"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                base_url: None,
            };
            deps.data.stored_key = secret.map(|s| s.to_string());
            deps
        }
    }

    impl BrainDeps for TestDeps {
        fn data(&self) -> &BrainDepsData {
            &self.data
        }

        fn list_models(&mut self, _extra_env: Option<(&str, &str)>) -> Vec<PiModel> {
            self.models.clone()
        }

        fn probe_provider_key(
            &mut self,
            _provider_id: &str,
            _key: &str,
            _base_url: Option<&str>,
        ) -> KeyProbeResult {
            KeyProbeResult {
                status: KeyProbeStatus::Verified,
                detail: "ok".to_string(),
            }
        }

        fn fetch_provider_models(
            &mut self,
            _provider_id: &str,
            _key: &str,
            _base_url: Option<&str>,
        ) -> Vec<PiModel> {
            self.models.clone()
        }

        fn write_provider_entry(
            &mut self,
            _provider_id: &str,
            _entry: ProviderEntryInput,
        ) -> ProviderEntryWrite {
            ProviderEntryWrite::Ok {
                path: "/tmp/.pi/agent/models.json".to_string(),
                changed: false,
            }
        }

        fn clear_provider_entry(&mut self, _provider_id: &str) -> ClearProviderEntryResult {
            ClearProviderEntryResult::Ok {
                path: None,
                changed: Some(false),
            }
        }

        fn set_secret(&mut self, value: &str, _instance_id: Option<&str>) -> SetSecretResult {
            self.secrets.push(value.to_string());
            self.world_secret = Some(value.to_string());
            SetSecretResult {
                ok: true,
                persona: Some("batman".to_string()),
                error: None,
            }
        }

        fn unset_secret(&mut self, _instance_id: Option<&str>) {
            self.secrets.push(NONE.to_string());
            self.world_secret = None;
        }

        fn write_auth(&mut self, provider: &str, value: &str) -> PiAuthWriteResult {
            self.auth_writes
                .push((provider.to_string(), value.to_string()));
            self.world_auth = Some(format!("{provider}:{value}"));
            PiAuthWriteResult {
                ok: true,
                path: PathBuf::from("/tmp/auth.json"),
                skipped: None,
                reason: None,
            }
        }

        fn apply_chain(&mut self, chain: &[String]) {
            self.chains.push(chain.to_vec());
        }

        fn apply_routing(&mut self, choices: RoutingChoices, instance_id: Option<&str>) {
            self.world_routing = Some(serde_json::json!({
                "provider": choices.provider,
                "primaryModel": choices.primary_model,
                "imageModel": choices.image_model,
                "codingModel": choices.coding_model,
            }));
            self.routings
                .push((choices, instance_id.map(|s| s.to_string())));
        }
    }

    struct WorldSnapshotStores<'a> {
        routing: &'a Option<Value>,
        secret: &'a Option<String>,
        auth: &'a Option<String>,
    }

    impl BrainSnapshotStores for WorldSnapshotStores<'_> {
        fn snapshot_routing(&mut self, _instance_id: Option<&str>) -> Option<Value> {
            self.routing.clone()
        }

        fn read_vault_secret(&mut self, name: &str) -> Option<String> {
            if name == KEY_ENV {
                self.secret.clone()
            } else {
                None
            }
        }

        fn snapshot_auth(&mut self) -> Option<String> {
            self.auth.clone()
        }
    }

    struct WorldRestoreStores<'a> {
        routing: &'a mut Option<Value>,
        secret: &'a mut Option<String>,
        auth: &'a mut Option<String>,
    }

    impl BrainRestoreStores for WorldRestoreStores<'_> {
        fn restore_routing(&mut self, table: Option<Value>, _instance_id: Option<&str>) -> bool {
            *self.routing = table;
            true
        }

        fn set_vault_secret(&mut self, _name: &str, value: &str) -> bool {
            *self.secret = Some(value.to_string());
            true
        }

        fn unset_vault_secret(&mut self, _name: &str) -> bool {
            *self.secret = None;
            true
        }

        fn restore_auth(&mut self, auth: Option<&str>) -> bool {
            *self.auth = auth.map(|s| s.to_string());
            true
        }

        fn restore_models_json(&mut self, _text: Option<&str>) -> bool {
            true
        }
    }

    impl BrainOnboardingDeps for TestDeps {
        fn availability(&mut self) -> BTreeMap<String, Option<String>> {
            self.availability_map.clone()
        }

        fn probe(&mut self, harness: &str) -> ProbeOutcome {
            self.probe_calls.push(harness.to_string());
            if self.probe_outcomes.len() > 1 {
                self.probe_outcomes.pop_front().unwrap()
            } else {
                self.probe_outcomes
                    .front()
                    .cloned()
                    .unwrap_or(ProbeOutcome {
                        ok: true,
                        detail: "ready".to_string(),
                    })
            }
        }

        fn maybe_prompt_restart(&mut self) {
            self.restart_prompted += 1;
        }

        fn snapshot_writes(&mut self) -> Option<BrainWriteSnapshot> {
            if !self.snapshot_enabled {
                return None;
            }
            let slots = [BrainWriteSlot {
                instance_id: None,
                secret_name: KEY_ENV.to_string(),
            }];
            let mut stores = WorldSnapshotStores {
                routing: &self.world_routing,
                secret: &self.world_secret,
                auth: &self.world_auth,
            };
            Some(snapshot_brain_writes(&slots, &mut stores))
        }

        fn restore_writes(&mut self, snapshot: &BrainWriteSnapshot) -> bool {
            if !self.restore_enabled {
                return false;
            }
            let mut stores = WorldRestoreStores {
                routing: &mut self.world_routing,
                secret: &mut self.world_secret,
                auth: &mut self.world_auth,
            };
            restore_brain_writes(snapshot, &mut stores)
        }
    }

    /// Apply the full "configure native here" interview answers: primary
    /// native, no fallback, openrouter, key, three slots, then `tail` (the
    /// test question's answer).
    fn configure_answers(q: &mut TestQuestions, tail: Option<&str>) {
        q.with_choose(&[Some("native"), Some(""), tail]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2-coder"),
        ]);
        q.with_value(&[Some("sk-new-key")]);
    }

    fn prior_routing() -> Value {
        serde_json::json!({
            "provider": "groq",
            "primaryModel": "llama-4",
            "imageModel": null,
            "codingModel": null,
        })
    }

    #[test]
    fn skip_lands_in_configure_and_writes_nothing() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("skip")]);
        let mut deps = TestDeps::new();
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert_eq!(r.landing, Landing::Configure);
        assert_eq!(r.notice, SKIP_NOTICE);
        assert!(deps.chains.is_empty());
    }

    #[test]
    fn esc_on_the_primary_question_cancels_to_configure_untouched() {
        let mut q = TestQuestions::new();
        q.with_choose(&[None]);
        let mut deps = TestDeps::new();
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert_eq!(r.landing, Landing::Configure);
        assert!(deps.chains.is_empty());
    }

    #[test]
    fn a_failed_probe_writes_nothing_and_offers_a_restart() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("claude"), Some(""), Some("test"), Some("configure")]);
        let mut deps = TestDeps::new();
        deps.probe_outcomes = VecDeque::from([ProbeOutcome {
            ok: false,
            detail: "401 unauthorized".to_string(),
        }]);
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert_eq!(r.landing, Landing::Configure);
        assert!(r.notice.contains("401"));
        assert!(deps.chains.is_empty());
    }

    #[test]
    fn a_failed_probe_then_start_over_reruns_the_flow_and_a_passing_retest_lands_in_chat() {
        let attempt: [Option<&str>; 3] = [Some("claude"), Some(""), Some("test")];
        let mut answers = Vec::new();
        answers.extend_from_slice(&attempt);
        answers.push(Some("restart"));
        answers.extend_from_slice(&attempt);
        let mut q = TestQuestions::new();
        q.with_choose(&answers);
        let mut deps = TestDeps::new();
        deps.probe_outcomes = VecDeque::from([
            ProbeOutcome {
                ok: false,
                detail: "401 unauthorized".to_string(),
            },
            ProbeOutcome {
                ok: true,
                detail: "ready".to_string(),
            },
        ]);
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert_eq!(r.landing, Landing::Chat);
        assert_eq!(deps.chains, vec![vec!["claude".to_string()]]);
        assert_eq!(deps.probe_calls.len(), 2);
    }

    #[test]
    fn a_passing_probe_saves_the_chain_and_lands_in_chat() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("claude"), Some("pi-host"), Some("test")]);
        let mut deps = TestDeps::new();
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert_eq!(r.landing, Landing::Chat);
        assert!(r.notice.contains("claude → pi-host"));
        assert_eq!(
            deps.chains,
            vec![vec!["claude".to_string(), "pi-host".to_string()]]
        );
    }

    #[test]
    fn skipping_the_test_saves_the_chain_but_lands_in_configure() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("pi-host"), Some(""), Some("skip")]);
        let mut deps = TestDeps::new();
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert_eq!(r.landing, Landing::Configure);
        assert_eq!(deps.chains, vec![vec!["pi-host".to_string()]]);
        assert!(r.notice.contains("untested"));
    }

    #[test]
    fn native_is_default_and_always_offered_a_missing_host_harness_is_not() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("skip")]);
        let mut deps = TestDeps::new();
        deps.availability_map = availability(&[
            ("native", Some("/usr/bin/phantombot")),
            ("pi-host", None),
            ("claude", None),
            ("codex", None),
        ]);
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert_eq!(r.landing, Landing::Configure);
        let menu = &q.chooses[0];
        let values: Vec<&str> = menu.options.iter().map(|o| o.value.as_str()).collect();
        assert_eq!(values, vec!["native", "skip"]);
        assert_eq!(menu.initial.as_deref(), Some("native"));
        assert!(!q
            .chooses
            .iter()
            .any(|m| m.title.to_lowercase().contains("install")));
    }

    #[test]
    fn native_configures_here_and_is_saved() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some(""), Some("skip")]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2-coder"),
        ]);
        q.with_value(&[Some("sk-key")]);
        let mut deps = TestDeps::new();
        deps.availability_map = availability(&[
            ("native", Some("/usr/bin/phantombot")),
            ("pi-host", None),
            ("claude", None),
            ("codex", None),
        ]);
        deps.models = models();
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert_eq!(deps.chains, vec![vec!["native".to_string()]]);
        assert!(r.notice.contains("brain saved (untested): native"));
    }

    #[test]
    fn native_primary_and_native_fallback_become_named_instances() {
        let slot = [
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2-coder"),
        ];
        let mut searches: Vec<Option<&str>> = slot.to_vec();
        searches.extend_from_slice(&slot);
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("native"), Some("skip")]);
        q.with_search(&searches);
        q.with_value(&[Some("sk-key"), Some("sk-key")]);
        let mut deps = TestDeps::new();
        deps.models = models();
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert!(r.notice.contains("pi-primary → pi-fallback"));
        assert_eq!(
            deps.chains,
            vec![vec!["pi-primary".to_string(), "pi-fallback".to_string()]]
        );
        let ids: Vec<Option<&str>> = deps.routings.iter().map(|(_, id)| id.as_deref()).collect();
        assert_eq!(ids, vec![Some("pi-primary"), Some("pi-fallback")]);
        let second = &deps.routings[1].0;
        assert_eq!(second.provider.as_deref(), Some("openrouter"));
        assert_eq!(second.primary_model, "gpt-5.2");
        assert_eq!(second.image_model.as_deref(), Some("gpt-5.2-vision"));
        assert_eq!(second.coding_model.as_deref(), Some("gpt-5.2-coder"));
    }

    #[test]
    fn maybe_prompt_restart_is_called_on_test_pass() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("claude"), Some(""), Some("test")]);
        let mut deps = TestDeps::new();
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert_eq!(r.landing, Landing::Chat);
        assert_eq!(deps.chains, vec![vec!["claude".to_string()]]);
        assert_eq!(deps.restart_prompted, 1);
    }

    // -- rollback (#539 review) ---------------------------------------------

    #[test]
    fn declining_to_apply_after_a_passing_test_puts_every_store_back() {
        let mut q = TestQuestions::new();
        configure_answers(&mut q, Some("test"));
        q.with_test_brain(BrainTestResult::Success {
            apply: false,
            detail: "ready".to_string(),
        });
        let mut deps = TestDeps::world(
            Some(prior_routing()),
            Some("sk-old-key"),
            Some("groq:sk-old-key"),
        );
        std::env::remove_var(KEY_ENV);
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert_eq!(
            deps.world_routing.as_ref().map(|r| r["provider"].clone()),
            Some(serde_json::json!("groq"))
        );
        assert_eq!(deps.world_secret.as_deref(), Some("sk-old-key"));
        assert_eq!(deps.world_auth.as_deref(), Some("groq:sk-old-key"));
        assert!(deps.chains.is_empty());
        assert_eq!(r.landing, Landing::Configure);
        assert!(r.notice.starts_with("brain unchanged"));
    }

    #[test]
    fn a_failed_test_rolls_back_too() {
        let mut q = TestQuestions::new();
        configure_answers(&mut q, Some("test"));
        q.with_test_brain(BrainTestResult::Failure {
            retry: false,
            detail: "401 unauthorized".to_string(),
        });
        let mut deps = TestDeps::world(
            Some(prior_routing()),
            Some("sk-old-key"),
            Some("groq:sk-old-key"),
        );
        std::env::remove_var(KEY_ENV);
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert_eq!(
            deps.world_routing.as_ref().map(|r| r["provider"].clone()),
            Some(serde_json::json!("groq"))
        );
        assert_eq!(deps.world_secret.as_deref(), Some("sk-old-key"));
        assert_eq!(deps.world_auth.as_deref(), Some("groq:sk-old-key"));
        assert!(deps.chains.is_empty());
        assert!(r.notice.contains("401"));
    }

    #[test]
    fn applying_keeps_everything_the_interview_wrote() {
        let mut q = TestQuestions::new();
        configure_answers(&mut q, Some("test"));
        q.with_test_brain(BrainTestResult::Success {
            apply: true,
            detail: "ready".to_string(),
        });
        let mut deps = TestDeps::world(
            Some(prior_routing()),
            Some("sk-old-key"),
            Some("groq:sk-old-key"),
        );
        std::env::remove_var(KEY_ENV);
        let r = run_brain_onboarding(&mut q, &mut deps);
        let routing = deps.world_routing.clone().unwrap();
        assert_eq!(
            routing.get("provider").and_then(|v| v.as_str()),
            Some("openrouter")
        );
        assert_eq!(deps.world_secret.as_deref(), Some("sk-new-key"));
        assert_eq!(deps.world_auth.as_deref(), Some("openrouter:sk-new-key"));
        assert_eq!(deps.chains, vec![vec!["native".to_string()]]);
        assert_eq!(r.landing, Landing::Chat);
    }

    #[test]
    fn cancelling_mid_interview_rolls_back_the_slots_already_answered() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("")]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            None,
        ]);
        q.with_value(&[Some("sk-new-key")]);
        let mut deps = TestDeps::world(
            Some(prior_routing()),
            Some("sk-old-key"),
            Some("groq:sk-old-key"),
        );
        std::env::remove_var(KEY_ENV);
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert_eq!(deps.world_secret.as_deref(), Some("sk-old-key"));
        assert_eq!(deps.world_auth.as_deref(), Some("groq:sk-old-key"));
        assert!(r.notice.starts_with("brain unchanged"));
    }

    #[test]
    fn a_failed_restore_says_so_instead_of_claiming_unchanged() {
        let mut q = TestQuestions::new();
        configure_answers(&mut q, Some("test"));
        q.with_test_brain(BrainTestResult::Success {
            apply: false,
            detail: "ready".to_string(),
        });
        let mut deps = TestDeps::world(
            Some(prior_routing()),
            Some("sk-old-key"),
            Some("groq:sk-old-key"),
        );
        deps.restore_enabled = false;
        std::env::remove_var(KEY_ENV);
        let r = run_brain_onboarding(&mut q, &mut deps);
        assert!(r.notice.starts_with("brain partly saved"));
        assert_eq!(r.landing, Landing::Configure);
    }

    const ROLLBACK_KEY: &str = "PB_RS_TEST_ROLLBACK_KEY";

    // -- snapshot / restore on their own ---------------------------------------

    fn snapshot_with(
        vault: Option<&str>,
        env: Option<&str>,
        auth: Option<&str>,
    ) -> BrainWriteSnapshot {
        struct Stores<'a> {
            vault: Option<&'a str>,
            auth: Option<&'a str>,
        }
        impl BrainSnapshotStores for Stores<'_> {
            fn snapshot_routing(&mut self, _instance_id: Option<&str>) -> Option<Value> {
                None
            }
            fn read_vault_secret(&mut self, _name: &str) -> Option<String> {
                self.vault.map(|s| s.to_string())
            }
            fn snapshot_auth(&mut self) -> Option<String> {
                self.auth.map(|s| s.to_string())
            }
        }
        match env {
            Some(v) => std::env::set_var(ROLLBACK_KEY, v),
            None => std::env::remove_var(ROLLBACK_KEY),
        }
        let slots = [BrainWriteSlot {
            instance_id: None,
            secret_name: ROLLBACK_KEY.to_string(),
        }];
        let mut stores = Stores { vault, auth };
        snapshot_brain_writes(&slots, &mut stores)
    }

    struct Recorder {
        calls: Vec<String>,
        unset_result: bool,
        set_result: bool,
        auth_result: bool,
        restore_routing_result_for: Option<(&'static str, bool)>,
        models_json_result: bool,
    }

    impl Recorder {
        fn new() -> Self {
            Recorder {
                calls: Vec::new(),
                unset_result: true,
                set_result: true,
                auth_result: true,
                restore_routing_result_for: None,
                models_json_result: true,
            }
        }
    }

    impl BrainRestoreStores for Recorder {
        fn restore_routing(&mut self, _table: Option<Value>, instance_id: Option<&str>) -> bool {
            let key = instance_id.unwrap_or("");
            self.calls.push(format!("routing:{key}"));
            match self.restore_routing_result_for {
                Some((name, result)) if name == key => result,
                _ => true,
            }
        }
        fn set_vault_secret(&mut self, name: &str, value: &str) -> bool {
            self.calls.push(format!("set:{name}={value}"));
            self.set_result
        }
        fn unset_vault_secret(&mut self, name: &str) -> bool {
            self.calls.push(format!("unset:{name}"));
            self.unset_result
        }
        fn restore_auth(&mut self, _auth: Option<&str>) -> bool {
            self.calls.push("auth".to_string());
            self.auth_result
        }
        fn restore_models_json(&mut self, text: Option<&str>) -> bool {
            self.calls
                .push(format!("models:{}", text.unwrap_or("<none>")));
            self.models_json_result
        }
    }

    #[test]
    fn absent_vault_row_with_ambient_fallback_restore_unsets_and_keeps_the_env() {
        let saved = std::env::var(ROLLBACK_KEY).ok();
        let snap = snapshot_with(None, Some("sk-host-wide"), None);
        std::env::set_var(ROLLBACK_KEY, "sk-wizard");
        let mut rec = Recorder::new();
        assert!(restore_brain_writes(&snap, &mut rec));
        assert!(rec.calls.contains(&format!("unset:{ROLLBACK_KEY}")));
        assert!(!rec.calls.iter().any(|c| c.starts_with("set:")));
        assert_eq!(std::env::var(ROLLBACK_KEY).as_deref(), Ok("sk-host-wide"));
        match saved {
            Some(v) => std::env::set_var(ROLLBACK_KEY, v),
            None => std::env::remove_var(ROLLBACK_KEY),
        }
    }

    #[test]
    fn an_existing_vault_row_is_written_back_verbatim() {
        let snap = snapshot_with(Some("sk-old"), None, None);
        let mut rec = Recorder::new();
        assert!(restore_brain_writes(&snap, &mut rec));
        assert!(rec.calls.contains(&format!("set:{ROLLBACK_KEY}=sk-old")));
    }

    #[test]
    fn a_failed_unset_makes_the_rollback_report_failure() {
        let mut snap = BrainWriteSnapshot::default();
        snap.secrets.insert(
            ROLLBACK_KEY.to_string(),
            SecretPrior {
                vault: None,
                env: None,
            },
        );
        let mut rec = Recorder::new();
        rec.unset_result = false;
        assert!(!restore_brain_writes(&snap, &mut rec));
    }

    #[test]
    fn a_failing_routing_restore_still_attempts_every_other_store() {
        let mut snap = BrainWriteSnapshot::default();
        snap.routing.insert(
            "".to_string(),
            Some(serde_json::json!({"provider": "groq"})),
        );
        snap.routing.insert("pi-primary".to_string(), None);
        snap.secrets.insert(
            ROLLBACK_KEY.to_string(),
            SecretPrior {
                vault: Some("sk-old".to_string()),
                env: None,
            },
        );
        snap.auth = Some("{}".to_string());
        let mut rec = Recorder::new();
        rec.restore_routing_result_for = Some(("", false));
        assert!(!restore_brain_writes(&snap, &mut rec));
        // Every store was attempted even though the first one failed.
        assert!(rec.calls.contains(&"routing:pi-primary".to_string()));
        assert!(rec.calls.contains(&format!("set:{ROLLBACK_KEY}=sk-old")));
        assert!(rec.calls.contains(&"auth".to_string()));
    }

    #[test]
    fn models_json_image_is_captured_and_restored() {
        struct Stores;
        impl BrainSnapshotStores for Stores {
            fn snapshot_routing(&mut self, _instance_id: Option<&str>) -> Option<Value> {
                None
            }
            fn read_vault_secret(&mut self, _name: &str) -> Option<String> {
                None
            }
            fn snapshot_auth(&mut self) -> Option<String> {
                None
            }
            fn snapshot_models_json(&mut self) -> Option<Option<String>> {
                Some(None) // wired, no models.json before
            }
        }
        let slots = [BrainWriteSlot {
            instance_id: None,
            secret_name: ROLLBACK_KEY.to_string(),
        }];
        let mut stores = Stores;
        let snap = snapshot_brain_writes(&slots, &mut stores);
        assert_eq!(snap.models_json, Some(ModelsJsonImage { text: None }));
        let mut rec = Recorder::new();
        assert!(restore_brain_writes(&snap, &mut rec));
        assert!(rec.calls.contains(&"models:<none>".to_string()));
    }

    #[test]
    fn an_existing_models_json_document_is_restored_verbatim() {
        let mut snap = BrainWriteSnapshot::default();
        let doc = "{\"providers\":{\"ollama\":{\"baseUrl\":\"http://x/v1\"}}}\n".to_string();
        snap.models_json = Some(ModelsJsonImage {
            text: Some(doc.clone()),
        });
        let mut rec = Recorder::new();
        assert!(restore_brain_writes(&snap, &mut rec));
        assert!(rec.calls.contains(&format!("models:{doc}")));
    }

    #[test]
    fn a_failed_models_json_restore_makes_the_rollback_report_failure() {
        let snap = BrainWriteSnapshot {
            models_json: Some(ModelsJsonImage { text: None }),
            ..Default::default()
        };
        let mut rec = Recorder::new();
        rec.models_json_result = false;
        assert!(!restore_brain_writes(&snap, &mut rec));
    }

    #[test]
    fn a_fixture_that_never_captured_models_json_is_unaffected() {
        let snap = BrainWriteSnapshot::default();
        assert!(snap.models_json.is_none());
        let mut rec = Recorder::new();
        assert!(restore_brain_writes(&snap, &mut rec));
        assert!(!rec.calls.iter().any(|c| c.starts_with("models:")));
    }
}
