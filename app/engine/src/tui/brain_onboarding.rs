//! The Brain setup, as one flow (`src/tui/brainOnboarding.ts`), R6.
//!
//! The first-run wizard runs it right after creating the persona, and so do
//! Configure's Brain row and `phantombot harness` on a terminal:
//!
//! 1. Primary brain: native (always offered) or a host harness detected live.
//!    Skip lands in Configure with Brain still marked required.
//! 2. Fallback brain, `(none)` allowed.
//! 3. Native → provider, key and model slots ([`configure_native`]).
//! 4. Test now / skip: a REAL one-shot turn through the primary. A pass saves
//!    the chain and earns chat; a skipped test saves it and lands in
//!    Configure; a failure saves nothing.
//!
//! The interview writes as it goes, so every store it can touch is imaged
//! first and put back when the operator cancels, declines or fails the test.
//! Those stores are the routing tables and the persona vault: the native
//! engine reads nothing else, so TypeScript's `auth.json` and `models.json`
//! images have no counterpart here.

use std::collections::BTreeMap;

use toml::Table;

use super::brain_flow::{
    brain_menu_id, configure_native, fallback_question, harness_label, offered_brains, BrainDeps,
    BrainDepsData, BrainQuestions, BrainRouting, ChoiceOption, ChooseInput, PiInstanceDeps,
    SetSecretResult, NONE, PRIMARY_DESCRIPTION,
};
use super::brain_test::{BrainTestRequest, DEFAULT_DESCRIPTION};
use super::decision_model_flow::{TestBrainOutcome, TestBrainRequest, TestProbeResult};
use crate::cli_prompt::{ChoosePrompt, ConfirmPrompt, Prompter, ValuePrompt};
use crate::cli_restart::maybe_prompt_restart;
use crate::config::persona_config::{
    resolve_harness_write_target, HarnessWriteHost, HarnessWriteTarget, PersonaWriteScope,
};
use crate::config::pi_routing::{RoutingChoices, ENV_PI_API_KEY};
use crate::config::{Config, PiRouting};
use crate::decision_model_cli::{
    get_persona_secret, persona_dir, read_persona_vault_secret, set_persona_secret,
};
use crate::embedding_cli::unset_persona_secret;
use crate::harness_cli::{
    apply_harness_chain, apply_routing, detect_availability, restore_pi_routing,
    snapshot_pi_routing,
};
use crate::services::lifecycle::ServiceControl;
use crate::turn::chain::{harness_chain_ids, pi_instance_secret_name};

/// The native slots the interview can write. `None` is `[harnesses.pi]`.
const SLOTS: [Option<&str>; 3] = [None, Some("pi-primary"), Some("pi-fallback")];

const SKIP_NOTICE: &str = "no brain yet — Configure's Brain row (marked required) finishes setup";

fn secret_name(instance: Option<&str>) -> String {
    instance
        .map(pi_instance_secret_name)
        .unwrap_or_else(|| ENV_PI_API_KEY.to_string())
}

/// One vault secret before the interview. The persona's own row and what this
/// process saw in its environment are separate facts: a host-wide export can
/// stand in for a missing row, and must not come back as a persona override.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SecretImage {
    vault: Option<String>,
    env: Option<String>,
}

/// Every store the interview can write, as it was.
#[derive(Clone, PartialEq)]
pub struct BrainWriteSnapshot {
    routing: Vec<Option<Table>>,
    secrets: Vec<SecretImage>,
}

/// What the flow reaches beyond the interview itself ([`BrainDeps`]).
pub trait OnboardingDeps: BrainDeps {
    /// Look for the host's harnesses again, so one installed or removed since
    /// the last run appears (or disappears).
    fn detect(&mut self);
    /// One real turn through the named harness.
    fn probe(&mut self, id: &str) -> TestProbeResult;
    fn snapshot(&mut self) -> Result<BrainWriteSnapshot, String>;
    /// `false` when any store could not be put back.
    fn restore(&mut self, snapshot: &BrainWriteSnapshot) -> bool;
    /// Offer the restart that applies a saved chain to a running daemon.
    fn offer_restart(&mut self, q: &mut dyn BrainQuestions);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrainOnboardingResult {
    /// The brain was verified by a real turn, so the app may open chat.
    /// Everything else lands in Configure.
    pub landing_is_chat: bool,
    /// The notice-bar line for what happened to the config.
    pub notice: String,
}

/// One pass over the questions.
enum Pass {
    Finished(BrainOnboardingResult),
    /// The live test failed and the operator may go again.
    Failed {
        result: BrainOnboardingResult,
        detail: String,
        /// The test screen already asked, and the answer was "again".
        again: bool,
    },
}

fn configure(notice: impl Into<String>) -> BrainOnboardingResult {
    BrainOnboardingResult {
        landing_is_chat: false,
        notice: notice.into(),
    }
}

fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or("")
}

fn short_label(id: &str) -> String {
    match id {
        "native" => "Native",
        "pi-host" => "Pi (host configuration)",
        "codex" => "Codex",
        "claude" => "Claude",
        other => other,
    }
    .to_string()
}

fn onboarding_hint(id: &str) -> String {
    match id {
        "native" => "built in — provider + model routing configured here (recommended)".to_string(),
        "pi-host" => "uses this host's pi configuration — nothing to set up".to_string(),
        id => format!(
            "uses this host's {} configuration — nothing to set up",
            short_label(id)
        ),
    }
}

fn option(value: &str, label: &str, hint: &str) -> ChoiceOption {
    ChoiceOption {
        value: value.to_string(),
        label: label.to_string(),
        hint: Some(hint.to_string()),
    }
}

/// Run the Brain steps. Backing out of any question leaves the config as it
/// was. A failed live test starts over instead, so the key or model can be
/// fixed on the spot.
pub fn run_brain_onboarding(
    q: &mut dyn BrainQuestions,
    deps: &mut dyn OnboardingDeps,
) -> BrainOnboardingResult {
    loop {
        let (result, detail) = match run_once(q, deps) {
            Ok(Pass::Finished(result)) => return result,
            Ok(Pass::Failed { again: true, .. }) => continue,
            Ok(Pass::Failed { result, detail, .. }) => (result, detail),
            Err(error) => return configure(format!("brain setup failed: {error}")),
        };
        let again = q.choose(ChooseInput {
            title: "Brain test failed".to_string(),
            description: Some(format!(
                "Nothing was saved. {}\nRun the brain setup again from the top to fix it — nothing was written, so you lose nothing by retrying.",
                first_line(&detail)
            )),
            options: vec![
                option(
                    "restart",
                    "Start over (recommended)",
                    "run the brain setup from the top, then retest",
                ),
                option(
                    "configure",
                    "Back to Configure",
                    "leave it for now; Brain stays marked required",
                ),
            ],
            initial: Some("restart".to_string()),
        });
        if again.as_deref() != Some("restart") {
            return result;
        }
    }
}

/// Put the interview's writes back and say so honestly.
fn discard(
    deps: &mut dyn OnboardingDeps,
    snapshot: &BrainWriteSnapshot,
    reason: &str,
) -> BrainOnboardingResult {
    let state = if deps.restore(snapshot) {
        "unchanged"
    } else {
        "partly saved"
    };
    configure(format!("brain {state} — {reason}"))
}

fn run_once(q: &mut dyn BrainQuestions, deps: &mut dyn OnboardingDeps) -> Result<Pass, String> {
    let done = |result| Ok(Pass::Finished(result));
    deps.detect();
    let persona = deps.data().persona.clone().unwrap_or_default();
    let offered = offered_brains(&deps.data().availability);

    let mut options: Vec<ChoiceOption> = offered
        .iter()
        .map(|id| option(id, harness_label(id).unwrap_or(id), &onboarding_hint(id)))
        .collect();
    options.push(option(
        "skip",
        "Skip — set up later",
        "lands in Configure with Brain marked required",
    ));
    let primary = q.choose(ChooseInput {
        title: format!("Primary brain for {persona}"),
        description: Some(PRIMARY_DESCRIPTION.to_string()),
        options,
        initial: Some("native".to_string()),
    });
    let Some(primary) = primary.filter(|p| p != "skip") else {
        return done(configure(SKIP_NOTICE));
    };
    let question = fallback_question(&offered, &primary, NONE.to_string(), &onboarding_hint);
    let Some(fallback) = q.choose(question) else {
        return done(configure("brain unchanged — finish it in Configure"));
    };

    // Everything below WRITES as it goes, long before the last question.
    let snapshot = deps.snapshot()?;
    let both_native = primary == "native" && fallback == "native";
    for (role, pick, instance) in [
        ("primary", &primary, "pi-primary"),
        ("fallback", &fallback, "pi-fallback"),
    ] {
        if pick != "native" {
            continue;
        }
        match configure_native(q, deps, role, both_native.then_some(instance)) {
            Ok(false) => {}
            Ok(true) => return done(discard(deps, &snapshot, "finish it in Configure")),
            Err(error) => return done(discard(deps, &snapshot, &format!("setup failed: {error}"))),
        }
    }
    let chain: Vec<String> = if both_native {
        vec!["pi-primary".to_string(), "pi-fallback".to_string()]
    } else {
        [primary.clone(), fallback]
            .into_iter()
            .filter(|id| id != NONE)
            .collect()
    };
    let shown = chain.join(" → ");

    let pick = q.choose(ChooseInput {
        title: "Test the brain?".to_string(),
        description: Some(format!(
            "Sends one short prompt through {} — the same path a real conversation takes. A bad key, dead model or missing binary surfaces here, in seconds.",
            short_label(&primary)
        )),
        options: vec![
            option(
                "test",
                "Test now (recommended)",
                "one real turn; on success you land in chat",
            ),
            option(
                "skip",
                "Skip — verify later",
                "saves the chain untested; lands in Configure",
            ),
        ],
        initial: Some("test".to_string()),
    });
    let Some(pick) = pick else {
        return done(discard(deps, &snapshot, "finish it in Configure"));
    };

    let save = |q: &mut dyn BrainQuestions, deps: &mut dyn OnboardingDeps, verified: bool| {
        if let Err(error) = deps.apply_chain(&chain) {
            return done(discard(deps, &snapshot, &format!("setup failed: {error}")));
        }
        deps.offer_restart(q);
        done(BrainOnboardingResult {
            landing_is_chat: verified,
            notice: if verified {
                format!("brain verified: {shown}")
            } else {
                format!("brain saved (untested): {shown}")
            },
        })
    };
    if pick != "test" {
        return save(q, deps, false);
    }

    let harness = short_label(&brain_menu_id(Some(&chain[0])).unwrap_or_default());
    let request = BrainTestRequest::new(persona, harness);
    let on_screen = q.test_brain(
        TestBrainRequest {
            frame_title: request.title(),
            description: DEFAULT_DESCRIPTION.to_string(),
            persona: request.persona,
            harness: request.harness,
        },
        &mut || deps.probe(&chain[0]),
    );
    match on_screen {
        Some(TestBrainOutcome::Ok { apply: true, .. }) => save(q, deps, true),
        Some(TestBrainOutcome::Ok { .. }) => {
            let reason = format!("verified {shown}, discarded on request");
            done(discard(deps, &snapshot, &reason))
        }
        Some(TestBrainOutcome::Fail { retry, detail }) => {
            let reason = format!("test failed: {}", first_line(&detail));
            let result = discard(deps, &snapshot, &reason);
            if !retry {
                return done(result);
            }
            Ok(Pass::Failed {
                result,
                detail,
                again: true,
            })
        }
        None => {
            q.note(
                &format!("Testing {}", short_label(&primary)),
                "sending one short prompt — up to a minute on a cold start",
            );
            let answer = deps.probe(&chain[0]);
            if answer.ok {
                q.note("Brain test passed", &format!("reply: {}", answer.detail));
                return save(q, deps, true);
            }
            let reason = format!("test failed: {}", first_line(&answer.detail));
            let result = discard(deps, &snapshot, &reason);
            let kept = if result.notice.starts_with("brain unchanged") {
                "The previous brain was put back"
            } else {
                "Your choices were kept"
            };
            q.note(
                "Brain test failed",
                &format!(
                    "{}\n\n{kept} — retry or finish in Configure.",
                    answer.detail
                ),
            );
            Ok(Pass::Failed {
                result,
                detail: answer.detail,
                again: false,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// The live stores
// ---------------------------------------------------------------------------

/// `createBrainOnboardingDeps`: the persona's own config, vault and daemon.
/// Every write goes through the functions the CLI wizard uses.
pub struct LiveBrainDeps<'a> {
    persona: String,
    config: Config,
    target: HarnessWriteTarget,
    data: BrainDepsData,
    service: &'a mut dyn ServiceControl,
}

fn slot_routing(routing: Option<&PiRouting>) -> BrainRouting {
    let r = routing.cloned().unwrap_or_default();
    BrainRouting {
        provider: r.provider,
        primary_model: r.primary_model,
        image_model: r.image_model,
        coding_model: r.coding_model,
        base_url: r.base_url,
    }
}

fn path_env() -> String {
    std::env::var("PATH").unwrap_or_default()
}

impl<'a> LiveBrainDeps<'a> {
    pub fn load(persona: &str, service: &'a mut dyn ServiceControl) -> Result<Self, String> {
        let config = crate::config::load(Some(persona)).map_err(|e| e.to_string())?;
        let target = resolve_harness_write_target(
            &HarnessWriteHost {
                config_path: &config.config_path,
                personas_dir: &config.personas_dir,
                default_persona: &config.default_persona,
            },
            Some(persona),
        )
        .map_err(|e| e.to_string())?;
        let key = |instance| get_persona_secret(&config, persona, &secret_name(instance));
        let slot = |instance| PiInstanceDeps {
            routing: slot_routing(
                config
                    .harnesses
                    .instances
                    .as_ref()
                    .and_then(|all| all.get(instance)?.routing.as_ref()),
            ),
            stored_key: key(Some(instance)),
        };
        let data = BrainDepsData {
            persona: Some(persona.to_string()),
            chain: harness_chain_ids(&config, Some(persona)).to_vec(),
            availability: BTreeMap::new(),
            routing: slot_routing(config.harnesses.pi.routing.as_ref()),
            stored_key: key(None),
            pi_instances: BTreeMap::from([
                ("primary".to_string(), slot("pi-primary")),
                ("fallback".to_string(), slot("pi-fallback")),
            ]),
            target_path: target.path.display().to_string(),
            persona_scope: target.scope == PersonaWriteScope::Persona,
        };
        Ok(LiveBrainDeps {
            persona: persona.to_string(),
            config,
            target,
            data,
            service,
        })
    }

    fn vault_row(&self, name: &str) -> Option<String> {
        read_persona_vault_secret(&persona_dir(&self.config, &self.persona), name)
    }

    fn set_row(&self, name: &str, value: &str) -> SetSecretResult {
        set_persona_secret(&self.config, name, value, Some(&self.persona))
    }

    fn unset_row(&self, name: &str) -> SetSecretResult {
        unset_persona_secret(&self.config, name, &self.persona)
    }
}

impl BrainDeps for LiveBrainDeps<'_> {
    fn data(&self) -> &BrainDepsData {
        &self.data
    }

    fn set_secret(&mut self, value: &str, instance_id: Option<&str>) -> SetSecretResult {
        self.set_row(&secret_name(instance_id), value)
    }

    fn unset_secret(&mut self, instance_id: Option<&str>) -> SetSecretResult {
        self.unset_row(&secret_name(instance_id))
    }

    fn apply_chain(&mut self, chain: &[String]) -> Result<(), String> {
        let chain: Vec<&str> = chain.iter().map(String::as_str).collect();
        apply_harness_chain(
            &self.target.path,
            &chain,
            Some(&self.persona),
            self.target.scope,
        )
    }

    fn apply_routing(
        &mut self,
        choices: RoutingChoices,
        instance_id: Option<&str>,
    ) -> Result<(), String> {
        apply_routing(&self.target.path, &choices, instance_id).map(drop)
    }
}

impl OnboardingDeps for LiveBrainDeps<'_> {
    fn detect(&mut self) {
        self.data.availability = detect_availability(&self.config, &path_env())
            .into_iter()
            .map(|(id, bin)| (id.to_string(), Some(bin)))
            .collect();
    }

    fn probe(&mut self, id: &str) -> TestProbeResult {
        // Read again: the interview has just written the routing it tests.
        let result = match crate::config::load(Some(&self.persona)) {
            Ok(config) => crate::turn::harness_probe::probe_harness(&config, id, &path_env()),
            Err(e) => {
                return TestProbeResult {
                    ok: false,
                    detail: e.to_string(),
                }
            }
        };
        TestProbeResult {
            ok: result.ok,
            detail: result.detail,
        }
    }

    fn snapshot(&mut self) -> Result<BrainWriteSnapshot, String> {
        Ok(BrainWriteSnapshot {
            routing: SLOTS
                .iter()
                .map(|slot| snapshot_pi_routing(&self.target.path, *slot))
                .collect::<Result<_, _>>()?,
            secrets: SLOTS
                .iter()
                .map(|slot| {
                    let name = secret_name(*slot);
                    SecretImage {
                        vault: self.vault_row(&name),
                        env: std::env::var(&name).ok(),
                    }
                })
                .collect(),
        })
    }

    /// Every store is tried even after one fails: stopping there would leave
    /// the rest of the new brain in place. Untouched stores are left alone.
    fn restore(&mut self, snapshot: &BrainWriteSnapshot) -> bool {
        let path = &self.target.path;
        let mut ok = true;
        for (slot, prior) in SLOTS.iter().zip(&snapshot.routing) {
            if snapshot_pi_routing(path, *slot).as_ref() != Ok(prior) {
                ok &= restore_pi_routing(path, prior.clone(), *slot).is_ok();
            }
        }
        for (slot, prior) in SLOTS.iter().zip(&snapshot.secrets) {
            let name = secret_name(*slot);
            if self.vault_row(&name) != prior.vault {
                ok &= match &prior.vault {
                    Some(value) => self.set_row(&name, value).ok,
                    None => self.unset_row(&name).ok,
                };
            }
            // The vault writers mirror into this process's environment.
            match &prior.env {
                Some(value) => std::env::set_var(&name, value),
                None => std::env::remove_var(&name),
            }
        }
        ok
    }

    fn offer_restart(&mut self, q: &mut dyn BrainQuestions) {
        maybe_prompt_restart(self.service, &mut RestartQuestions(q));
    }
}

/// The restart step's prompts, asked on the flow's own screens.
struct RestartQuestions<'a>(&'a mut dyn BrainQuestions);

impl Prompter for RestartQuestions<'_> {
    fn intro(&mut self, _title: &str) {}
    fn outro(&mut self, _message: &str) {}
    fn note(&mut self, title: &str, body: &str) {
        self.0.note(title, body);
    }
    fn choose(&mut self, _input: &ChoosePrompt) -> Option<String> {
        None
    }
    fn value(&mut self, _input: &ValuePrompt) -> Option<String> {
        None
    }
    fn confirm(&mut self, input: &ConfirmPrompt) -> Option<bool> {
        Some(self.0.confirm_restart(&input.title))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_restart::testing::FakeService;
    use crate::cli_restart::RESTART_QUESTION;
    use crate::config::pi_models::PiModel;
    use crate::config::provider_key_probe::{KeyProbeResult, KeyProbeStatus};
    use crate::engine_scope::{run_in_engine_scope, EngineScope};
    use std::collections::VecDeque;

    type Screen = Box<dyn FnMut(TestProbeResult) -> TestBrainOutcome>;

    /// One queue for every kind of question, as the TypeScript tests have.
    #[derive(Default)]
    struct Script {
        answers: VecDeque<Option<String>>,
        asked: Vec<ChooseInput>,
        notes: Vec<(String, String)>,
        screen: Option<Screen>,
        tested: Vec<TestBrainRequest>,
        restarts_offered: usize,
    }

    fn script(answers: &[&str]) -> Script {
        Script {
            answers: answers
                .iter()
                .map(|a| (*a != "ESC").then(|| a.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    impl BrainQuestions for Script {
        fn choose(&mut self, input: ChooseInput) -> Option<String> {
            self.asked.push(input);
            self.answers.pop_front().flatten()
        }
        fn search(&mut self, _: super::super::brain_flow::SearchInput) -> Option<String> {
            self.answers.pop_front().flatten()
        }
        fn value(&mut self, _: super::super::brain_flow::ValueInput) -> Option<String> {
            self.answers.pop_front().flatten()
        }
        fn note(&mut self, title: &str, body: &str) {
            self.notes.push((title.to_string(), body.to_string()));
        }
        fn confirm_restart(&mut self, title: &str) -> bool {
            assert_eq!(title, RESTART_QUESTION);
            self.restarts_offered += 1;
            true
        }
        fn test_brain(
            &mut self,
            request: TestBrainRequest,
            probe: &mut dyn FnMut() -> TestProbeResult,
        ) -> Option<TestBrainOutcome> {
            let screen = self.screen.as_mut()?;
            self.tested.push(request);
            Some(screen(probe()))
        }
    }

    /// The live stores of a scratch host; the harness turn, the provider and
    /// the detection are scripted.
    struct Bench<'a> {
        live: LiveBrainDeps<'a>,
        found: Vec<&'static str>,
        probes: VecDeque<TestProbeResult>,
        probed: Vec<String>,
        restore_fails: bool,
        chain_fails: bool,
        chains: Vec<Vec<String>>,
    }

    impl BrainDeps for Bench<'_> {
        fn data(&self) -> &BrainDepsData {
            self.live.data()
        }
        fn probe_provider_key(&mut self, _: &str, _: &str, _: Option<&str>) -> KeyProbeResult {
            KeyProbeResult {
                status: KeyProbeStatus::Verified,
                detail: "ok".into(),
            }
        }
        fn fetch_provider_models(&mut self, p: &str, _: &str, _: Option<&str>) -> Vec<PiModel> {
            [("main", false), ("eyes", true), ("coder", false)]
                .map(|(model, supports_images)| PiModel {
                    provider: p.into(),
                    model: model.into(),
                    supports_images,
                })
                .into()
        }
        fn set_secret(&mut self, v: &str, id: Option<&str>) -> SetSecretResult {
            self.live.set_secret(v, id)
        }
        fn unset_secret(&mut self, id: Option<&str>) -> SetSecretResult {
            self.live.unset_secret(id)
        }
        fn apply_chain(&mut self, chain: &[String]) -> Result<(), String> {
            if self.chain_fails {
                return Err("disk full".into());
            }
            self.chains.push(chain.to_vec());
            self.live.apply_chain(chain)
        }
        fn apply_routing(&mut self, c: RoutingChoices, id: Option<&str>) -> Result<(), String> {
            self.live.apply_routing(c, id)
        }
    }

    impl OnboardingDeps for Bench<'_> {
        fn detect(&mut self) {
            self.live.data.availability = self
                .found
                .iter()
                .map(|id| (id.to_string(), Some(format!("/bin/{id}"))))
                .collect();
        }
        fn probe(&mut self, id: &str) -> TestProbeResult {
            self.probed.push(id.to_string());
            self.probes.pop_front().unwrap_or(answer(true, "ready"))
        }
        fn snapshot(&mut self) -> Result<BrainWriteSnapshot, String> {
            self.live.snapshot()
        }
        fn restore(&mut self, snapshot: &BrainWriteSnapshot) -> bool {
            self.live.restore(snapshot) && !self.restore_fails
        }
        fn offer_restart(&mut self, q: &mut dyn BrainQuestions) {
            self.live.offer_restart(q);
        }
    }

    fn answer(ok: bool, detail: &str) -> TestProbeResult {
        TestProbeResult {
            ok,
            detail: detail.to_string(),
        }
    }

    /// Runs `body` as the persona "kai" of a scratch host. The vault writers
    /// mirror keys into the process environment, hence the lock.
    fn on_a_host(body: impl FnOnce(&mut Bench<'_>)) {
        on_a_host_with(&mut FakeService::default(), "", body);
    }

    fn on_a_host_with(service: &mut FakeService, toml: &str, body: impl FnOnce(&mut Bench<'_>)) {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let at = |d: &str| dir.path().join(d).display().to_string();
        let persona = dir.path().join("data/phantombot/personas/kai");
        std::fs::create_dir_all(&persona).unwrap();
        std::fs::write(persona.join("config.toml"), toml).unwrap();
        let scope = EngineScope {
            config_home: at("config"),
            data_home: at("data"),
            state_home: at("state"),
            ..Default::default()
        };
        run_in_engine_scope(scope, || {
            let live = LiveBrainDeps::load("kai", service).unwrap();
            assert!(live.target.path.starts_with(&persona), "never a real host");
            let mut bench = Bench {
                live,
                found: vec!["pi-host", "claude"],
                probes: VecDeque::new(),
                probed: Vec::new(),
                restore_fails: false,
                chain_fails: false,
                chains: Vec::new(),
            };
            let clean = SLOTS.map(|slot| std::env::var(secret_name(slot)).ok());
            body(&mut bench);
            for (slot, value) in SLOTS.iter().zip(clean) {
                match value {
                    Some(value) => std::env::set_var(secret_name(*slot), value),
                    None => std::env::remove_var(secret_name(*slot)),
                }
            }
        });
    }

    const NATIVE_TWICE: [&str; 13] = [
        "native",
        "native",
        "openrouter",
        "sk-1",
        "main",
        "eyes",
        "coder",
        "openrouter",
        "sk-2",
        "main",
        "eyes",
        "coder",
        "test",
    ];

    #[test]
    fn skipping_or_backing_out_writes_nothing() {
        for (answers, notice) in [
            (vec!["skip"], SKIP_NOTICE),
            (vec!["ESC"], SKIP_NOTICE),
            (
                vec!["claude", "ESC"],
                "brain unchanged — finish it in Configure",
            ),
            (
                vec!["claude", "", "ESC"],
                "brain unchanged — finish it in Configure",
            ),
        ] {
            on_a_host(|b| {
                let mut q = script(&answers);
                assert_eq!(run_brain_onboarding(&mut q, b), configure(notice));
                assert!(b.chains.is_empty());
                assert_eq!(std::fs::read_to_string(&b.live.target.path).unwrap(), "");
            });
        }
    }

    #[test]
    fn native_is_the_default_and_only_installed_harnesses_are_offered() {
        on_a_host(|b| {
            b.found = vec!["codex"];
            let mut q = script(&["native", "skip"]);
            run_brain_onboarding(&mut q, b);
            let values = |i: usize| -> Vec<&str> {
                q.asked[i]
                    .options
                    .iter()
                    .map(|o| o.value.as_str())
                    .collect()
            };
            assert_eq!(q.asked[0].title, "Primary brain for kai");
            assert_eq!(values(0), ["native", "codex", "skip"]);
            assert_eq!(q.asked[0].initial.as_deref(), Some("native"));
            // Native may back itself up.
            assert_eq!(values(1), ["", "native", "codex"]);
        });
    }

    #[test]
    fn a_passing_test_saves_the_chain_and_earns_chat() {
        let mut service = FakeService {
            active: true,
            ..Default::default()
        };
        on_a_host_with(&mut service, "", |b| {
            let mut q = script(&["claude", "pi-host", "test"]);
            let r = run_brain_onboarding(&mut q, b);
            assert!(r.landing_is_chat);
            assert_eq!(r.notice, "brain verified: claude → pi-host");
            assert_eq!(b.probed, ["claude"]);
            assert_eq!(q.restarts_offered, 1);
            let saved = crate::config::load(Some("kai")).unwrap();
            assert_eq!(
                harness_chain_ids(&saved, Some("kai")),
                ["claude", "pi-host"]
            );
        });
        assert_eq!(service.calls, ["rerender", "restart"]);
    }

    #[test]
    fn a_skipped_test_saves_the_chain_but_not_chat() {
        on_a_host(|b| {
            let mut q = script(&["pi-host", "", "skip"]);
            let r = run_brain_onboarding(&mut q, b);
            assert_eq!(r, configure("brain saved (untested): pi-host"));
            assert_eq!(b.chains, [["pi-host"]]);
            assert!(b.probed.is_empty());
        });
    }

    #[test]
    fn a_failed_test_offers_to_start_over() {
        on_a_host(|b| {
            b.probes = [answer(false, "401 unauthorized\ntrace")].into();
            let mut q = script(&["claude", "", "test", "configure"]);
            let r = run_brain_onboarding(&mut q, b);
            assert_eq!(
                r,
                configure("brain unchanged — test failed: 401 unauthorized")
            );
            assert!(b.chains.is_empty());

            b.probes = [answer(false, "401")].into();
            let once = ["claude", "", "test"];
            let mut q = script(&[&once[..], &["restart"], &once].concat());
            assert!(run_brain_onboarding(&mut q, b).landing_is_chat);
            assert_eq!(b.chains, [["claude"]]);
        });
    }

    #[test]
    fn native_behind_native_saves_two_slots_and_the_screen_tests_the_first() {
        on_a_host(|b| {
            let mut q = script(&NATIVE_TWICE);
            q.screen = Some(Box::new(|r| TestBrainOutcome::Ok {
                apply: true,
                detail: r.detail,
            }));
            let r = run_brain_onboarding(&mut q, b);
            assert_eq!(r.notice, "brain verified: pi-primary → pi-fallback");
            assert_eq!(b.probed, ["pi-primary"]);
            assert_eq!(q.tested[0].harness, "Native");
            assert_eq!(q.tested[0].frame_title, ["brain", "kai", "test"]);

            // A second run starts from what this one stored.
            let again = LiveBrainDeps::load("kai", &mut *b.live.service).unwrap();
            for (role, key) in [("primary", "sk-1"), ("fallback", "sk-2")] {
                let slot = &again.data.pi_instances[role];
                assert_eq!(slot.stored_key.as_deref(), Some(key));
                assert_eq!(slot.routing.provider.as_deref(), Some("openrouter"));
                assert_eq!(slot.routing.primary_model.as_deref(), Some("main"));
                assert_eq!(slot.routing.image_model.as_deref(), Some("eyes"));
                assert_eq!(slot.routing.coding_model.as_deref(), Some("coder"));
            }
        });
    }

    /// The prior state of the rollback tests: a routed first slot with its own
    /// key, and a second slot that only a host-wide export feeds.
    const PRIOR: &str = "[harnesses.instances.pi-primary]\ntype = \"native\"\n\
        [harnesses.instances.pi-primary.routing]\nprovider = \"groq\"\nprimary_model = \"llama-4\"\n";

    /// Seeds [`PRIOR`]'s keys, runs the script and checks every store is back.
    fn rolls_back(q: &mut Script, probes: Vec<TestProbeResult>, chain_fails: bool) -> String {
        let mut notice = String::new();
        on_a_host_with(&mut FakeService::default(), PRIOR, |b| {
            let (first, second) = (
                secret_name(Some("pi-primary")),
                secret_name(Some("pi-fallback")),
            );
            assert!(b.live.set_row(&first, "sk-old").ok);
            std::env::set_var(&second, "sk-host-wide");
            b.probes = probes.into();
            b.chain_fails = chain_fails;
            let before = b.live.snapshot().unwrap();

            let r = run_brain_onboarding(q, b);
            assert!(!r.landing_is_chat && b.chains.is_empty());
            assert!(b.live.snapshot().unwrap() == before);
            assert_eq!(b.live.vault_row(&first).as_deref(), Some("sk-old"));
            // The host-wide key never becomes a persona override.
            assert_eq!(b.live.vault_row(&second), None);
            assert_eq!(std::env::var(&second).as_deref(), Ok("sk-host-wide"));
            notice = r.notice;
        });
        notice
    }

    #[test]
    fn every_way_out_puts_the_previous_brain_back() {
        let mut declined = script(&NATIVE_TWICE);
        declined.screen = Some(Box::new(|r| TestBrainOutcome::Ok {
            apply: false,
            detail: r.detail,
        }));
        assert_eq!(
            rolls_back(&mut declined, vec![], false),
            "brain unchanged — verified pi-primary → pi-fallback, discarded on request"
        );

        let mut failed = script(&NATIVE_TWICE);
        failed.screen = Some(Box::new(|r| TestBrainOutcome::Fail {
            retry: false,
            detail: r.detail,
        }));
        assert_eq!(
            rolls_back(&mut failed, vec![answer(false, "401\nmore")], false),
            "brain unchanged — test failed: 401"
        );

        // esc on the last model of the second slot.
        let mut esc = script(&[&NATIVE_TWICE[..11], &["ESC"]].concat());
        assert_eq!(
            rolls_back(&mut esc, vec![], false),
            "brain unchanged — finish it in Configure"
        );

        assert_eq!(
            rolls_back(&mut script(&NATIVE_TWICE), vec![], true),
            "brain unchanged — setup failed: disk full"
        );
    }

    #[test]
    fn the_test_screens_retry_starts_over_without_asking_again() {
        on_a_host(|b| {
            b.probes = [answer(false, "401")].into();
            let once = ["claude", "", "test"];
            let mut q = script(&[once, once].concat());
            q.screen = Some(Box::new(|r| match r.ok {
                true => TestBrainOutcome::Ok {
                    apply: true,
                    detail: r.detail,
                },
                false => TestBrainOutcome::Fail {
                    retry: true,
                    detail: r.detail,
                },
            }));
            assert!(run_brain_onboarding(&mut q, b).landing_is_chat);
            assert_eq!(q.asked.len(), 6);
        });
    }

    #[test]
    fn a_rollback_that_fails_never_claims_the_brain_is_unchanged() {
        on_a_host(|b| {
            b.restore_fails = true;
            b.probes = [answer(false, "401")].into();
            let mut q = script(&["claude", "", "test", "configure"]);
            let r = run_brain_onboarding(&mut q, b);
            assert_eq!(r.notice, "brain partly saved — test failed: 401");
            let (_, body) = q.notes.last().unwrap();
            assert!(body.contains("Your choices were kept"), "{body}");
        });
    }

    #[test]
    fn a_store_that_cannot_be_restored_does_not_stop_the_others() {
        on_a_host(|b| {
            let name = secret_name(Some("pi-primary"));
            let before = b.live.snapshot().unwrap();
            assert!(b.live.set_row(&name, "sk-new").ok);
            // config.toml can no longer be read or written.
            std::fs::remove_file(&b.live.target.path).unwrap();
            std::fs::create_dir(&b.live.target.path).unwrap();
            assert!(!b.live.restore(&before));
            assert_eq!(b.live.vault_row(&name), None);
        });
    }

    #[test]
    fn a_stored_endpoint_reaches_the_flow() {
        let toml = "[harnesses.pi.routing]\nprovider = \"openai-compatible\"\n\
                    base_url = \"http://localhost:11434/v1\"\nprimary_model = \"llama3.1\"\n";
        on_a_host_with(&mut FakeService::default(), toml, |b| {
            let routing = &b.data().routing;
            assert_eq!(routing.provider.as_deref(), Some("openai-compatible"));
            assert_eq!(
                routing.base_url.as_deref(),
                Some("http://localhost:11434/v1")
            );
            assert!(b.data().persona_scope);
        });
    }
}
