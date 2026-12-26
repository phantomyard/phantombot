//! The question bridge (`src/tui/App.tsx` ask* helpers), R8b.
//!
//! Every settings flow asks through its own typed questions trait
//! (`ChannelsQuestions`, `BrainQuestions`, `MemoryQuestions`,
//! `VoiceQuestions`, `DecisionModelQuestions`). In the TUI those questions
//! are SCREENS: `askChoice` parks a ChooseRequest on the app, `askValue` an
//! AskRequest, `askSearch` a SearchListRequest, `askConfirmValue` a
//! ConfirmRequest and `askBrainTest` a BrainTestRequest, and the screen
//! answers on a keystroke.
//!
//! This module is the seam in between: it converts each flow's question input
//! into the screen request the app renders, asks the host
//! ([`QuestionHost`]), and converts the answer back into the flow's own
//! answer shape. The host does the parking and the drawing; the conversion is
//! pure, so every field a screen reads — the hints, the masks, the initial
//! value, the consequence panel — is pinned by a test without a terminal.

use super::ask::{AskDescription, AskRequest};
use super::brain_flow;
use super::brain_test::{BrainTestRequest, BrainTestResult};
use super::channels_flow;
use super::choose::{ChooseOption, ChooseRequest};
use super::confirm::{ConfirmRequest, Consequence as ScreenConsequence};
use super::decision_model_flow;
use super::memory_flow;
use super::reembed::ReembedState;
use super::search_list::SearchListRequest;
use super::voice_flow;

// ---------------------------------------------------------------------------
// The host
// ---------------------------------------------------------------------------

/// The probe's answer inside the Brain test screen (`{ ok, detail }` in
/// `decisionModelFlow.ts`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeAnswer {
    pub ok: bool,
    pub detail: String,
}

/// The App's question helpers as one host (`askConfirmValue`, `askValue`,
/// `askChoice`, `askSearch`, `askBrainTest` and the notice bar).
///
/// Synchronous by design: the runtime that implements this parks the request
/// and runs the screen itself until a key answers; tests hand back canned
/// answers.
pub trait QuestionHost {
    /// `askConfirmValue` — yes/no. `esc` is the same answer as No (the
    /// Confirm screen answers false), so a confirm is never a cancel.
    fn ask_confirm(&mut self, request: ConfirmRequest) -> bool;
    /// `askValue` — the typed value; `None` when the user backed out (esc).
    fn ask_value(&mut self, request: AskRequest) -> Option<String>;
    /// `askChoice` — the picked value; `None` when the user backed out.
    fn ask_choice(&mut self, request: ChooseRequest) -> Option<String>;
    /// `askSearch` — the searchable list's pick; `None` when the user backed
    /// out.
    fn ask_search(&mut self, request: SearchListRequest) -> Option<String>;
    /// `askBrainTest` — the live model test screen. The screen calls `probe`
    /// (it draws the spinner and the pong/error detail) and answers with
    /// `Success { apply }` or `Failure { retry }`.
    fn ask_brain_test(
        &mut self,
        request: BrainTestRequest,
        probe: &mut dyn FnMut() -> ProbeAnswer,
    ) -> BrainTestResult;
    /// A progress fact on the notice bar (`setNotice`).
    fn note(&mut self, title: &str, body: &str);
    /// The re-embed panel opens (`setReembed({ space, state })` before the
    /// write). One-way like `note`: nothing is asked back.
    fn reembed_opened(&mut self, _space: &str, _state: ReembedState) {}
    /// `onProgress` — the panel's counts advance (`setReembed(prev => ...)`).
    fn reembed_progress(&mut self, _state: ReembedState) {}
    /// The write returned: the panel closes (`setReembed(undefined)`).
    fn reembed_closed(&mut self) {}
}

/// The bridge: one host, and the flow question traits' inputs converted to
/// the app's screen requests.
pub struct QuestionBridge<'a> {
    host: &'a mut dyn QuestionHost,
}

impl<'a> QuestionBridge<'a> {
    pub fn new(host: &'a mut dyn QuestionHost) -> Self {
        QuestionBridge { host }
    }

    /// `askConfirmValue` straight through the bridge: a row's own confirm
    /// (the Memory and Voice rows' write confirms, the restart prompt) rather
    /// than one a flow asks.
    pub fn ask_confirm(&mut self, request: ConfirmRequest) -> bool {
        self.host.ask_confirm(request)
    }

    /// `askChoice` straight through the bridge: a row's own picker (the
    /// Voice row's provider prompt, the Autostart selector) rather than one a
    /// flow asks.
    pub fn ask_choice(&mut self, request: ChooseRequest) -> Option<String> {
        self.host.ask_choice(request)
    }

    /// `askValue` straight through the bridge: a row's own value box (the boot
    /// password ask) rather than one a flow asks.
    pub fn ask_value(&mut self, request: AskRequest) -> Option<String> {
        self.host.ask_value(request)
    }

    /// `setNotice` straight through the bridge: a row's own notice in the
    /// middle of its flow (the rejected boot password).
    pub fn note(&mut self, title: &str, body: &str) {
        self.host.note(title, body);
    }

    /// `setReembed({ space, state })` straight through the bridge: the Memory
    /// row opens the job panel before its write.
    pub fn reembed_opened(&mut self, space: &str, state: ReembedState) {
        self.host.reembed_opened(space, state);
    }

    /// `setReembed(prev => ...)` on each `onProgress` fact.
    pub fn reembed_progress(&mut self, state: ReembedState) {
        self.host.reembed_progress(state);
    }

    /// `setReembed(undefined)` after the write returned.
    pub fn reembed_closed(&mut self) {
        self.host.reembed_closed();
    }
}

// ---------------------------------------------------------------------------
// Shared conversions
// ---------------------------------------------------------------------------

/// An empty summary or detail on the Confirm screen is absent, not an empty
/// line.
fn opt_string(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn screen_consequence(
    summary: &str,
    detail: &str,
    long_running: bool,
    restarts: bool,
) -> ScreenConsequence {
    ScreenConsequence {
        summary: opt_string(summary),
        detail: opt_string(detail),
        long_running,
        restarts,
    }
}

// ---------------------------------------------------------------------------
// Channels flow
// ---------------------------------------------------------------------------

fn channels_choose_request(input: channels_flow::ChooseInput) -> ChooseRequest {
    ChooseRequest {
        title: input.title,
        options: input
            .options
            .into_iter()
            .map(|o| ChooseOption {
                value: o.value,
                label: o.label,
                hint: o.hint,
            })
            .collect(),
        initial: input.initial,
        description: input.description.map(AskDescription::Plain),
    }
}

fn channels_value_request(input: channels_flow::ValueInput) -> AskRequest {
    AskRequest {
        title: input.title,
        description: None,
        hint: input.hint,
        masked: input.masked,
        initial: input.initial,
        allow_empty: input.allow_empty,
    }
}

fn channels_confirm_request(input: channels_flow::ConfirmInput) -> ConfirmRequest {
    ConfirmRequest {
        title: input.title,
        consequence: screen_consequence(
            &input.consequence.summary,
            &input.consequence.detail,
            input.consequence.long_running,
            input.consequence.restarts,
        ),
        danger: input.danger,
        confirm_name: None,
    }
}

impl channels_flow::ChannelsQuestions for QuestionBridge<'_> {
    fn choose(&mut self, input: channels_flow::ChooseInput) -> Option<String> {
        self.host.ask_choice(channels_choose_request(input))
    }

    fn value(&mut self, input: channels_flow::ValueInput) -> Option<String> {
        self.host.ask_value(channels_value_request(input))
    }

    fn confirm(&mut self, input: channels_flow::ConfirmInput) -> bool {
        self.host.ask_confirm(channels_confirm_request(input))
    }
}

// ---------------------------------------------------------------------------
// Brain flow
// ---------------------------------------------------------------------------

fn brain_choose_request(input: brain_flow::ChooseInput) -> ChooseRequest {
    ChooseRequest {
        title: input.title,
        options: input
            .options
            .into_iter()
            .map(|o| ChooseOption {
                value: o.value,
                label: o.label,
                hint: o.hint,
            })
            .collect(),
        initial: input.initial,
        description: input.description.map(AskDescription::Plain),
    }
}

fn brain_search_request(input: brain_flow::SearchInput) -> SearchListRequest {
    SearchListRequest {
        title: input.title,
        banner: input.banner,
        description: input.description,
        options: input
            .options
            .into_iter()
            .map(|o| ChooseOption {
                value: o.value,
                label: o.label,
                hint: o.hint,
            })
            .collect(),
        initial: input.initial,
    }
}

fn brain_value_request(input: brain_flow::ValueInput) -> AskRequest {
    AskRequest {
        title: input.title,
        description: None,
        hint: input.hint,
        masked: input.masked,
        initial: None,
        allow_empty: input.allow_empty,
    }
}

impl brain_flow::BrainQuestions for QuestionBridge<'_> {
    fn choose(&mut self, input: brain_flow::ChooseInput) -> Option<String> {
        self.host.ask_choice(brain_choose_request(input))
    }

    fn search(&mut self, input: brain_flow::SearchInput) -> Option<String> {
        self.host.ask_search(brain_search_request(input))
    }

    fn value(&mut self, input: brain_flow::ValueInput) -> Option<String> {
        self.host.ask_value(brain_value_request(input))
    }

    fn note(&mut self, title: &str, body: &str) {
        self.host.note(title, body);
    }

    fn confirm_restart(&mut self, title: &str) -> bool {
        channels_flow::ChannelsQuestions::confirm(
            self,
            channels_flow::ConfirmInput {
                title: title.to_string(),
                consequence: channels_flow::Consequence {
                    summary: String::new(),
                    detail: String::new(),
                    long_running: false,
                    restarts: true,
                },
                danger: false,
            },
        )
    }

    fn test_brain(
        &mut self,
        request: decision_model_flow::TestBrainRequest,
        probe: &mut dyn FnMut() -> decision_model_flow::TestProbeResult,
    ) -> Option<decision_model_flow::TestBrainOutcome> {
        Some(self.live_test(request, probe))
    }
}

impl QuestionBridge<'_> {
    /// `askBrainTest`: the live test screen, shared by the brain and the
    /// decision-model flows.
    fn live_test(
        &mut self,
        request: decision_model_flow::TestBrainRequest,
        probe: &mut dyn FnMut() -> decision_model_flow::TestProbeResult,
    ) -> decision_model_flow::TestBrainOutcome {
        let screen_request = BrainTestRequest {
            persona: request.persona,
            harness: request.harness,
            frame_title: Some(request.frame_title),
            description: Some(request.description),
        };
        let mut wrapped = || {
            let answer = probe();
            ProbeAnswer {
                ok: answer.ok,
                detail: answer.detail,
            }
        };
        let result = self.host.ask_brain_test(screen_request, &mut wrapped);
        match result {
            BrainTestResult::Success { apply, detail } => {
                decision_model_flow::TestBrainOutcome::Ok { apply, detail }
            }
            BrainTestResult::Failure { retry, detail } => {
                decision_model_flow::TestBrainOutcome::Fail { retry, detail }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Memory flow
// ---------------------------------------------------------------------------

fn memory_choose_request(input: memory_flow::ChooseInput) -> ChooseRequest {
    ChooseRequest {
        title: input.title,
        options: input
            .options
            .into_iter()
            .map(|o| ChooseOption {
                value: o.value,
                label: o.label,
                hint: o.hint,
            })
            .collect(),
        initial: input.initial,
        description: input.description.map(AskDescription::Plain),
    }
}

fn memory_value_request(input: memory_flow::ValueInput) -> AskRequest {
    AskRequest {
        title: input.title,
        description: None,
        hint: input.hint,
        masked: input.masked,
        initial: input.initial,
        allow_empty: input.allow_empty,
    }
}

impl memory_flow::MemoryQuestions for QuestionBridge<'_> {
    fn choose(&mut self, input: memory_flow::ChooseInput) -> Option<String> {
        self.host.ask_choice(memory_choose_request(input))
    }

    fn value(&mut self, input: memory_flow::ValueInput) -> Option<String> {
        self.host.ask_value(memory_value_request(input))
    }

    fn search(&mut self, input: memory_flow::ChooseInput) -> memory_flow::SearchAnswer {
        // `q.search` is a SearchListRequest here: the app HAS the filterable
        // list screen, which is what `Answered` tells the flow.
        let request = SearchListRequest {
            title: input.title,
            banner: None,
            description: input.description,
            options: input
                .options
                .into_iter()
                .map(|o| ChooseOption {
                    value: o.value,
                    label: o.label,
                    hint: o.hint,
                })
                .collect(),
            initial: input.initial,
        };
        memory_flow::SearchAnswer::Answered(self.host.ask_search(request))
    }
}

// ---------------------------------------------------------------------------
// Voice flow
// ---------------------------------------------------------------------------

fn voice_choose_request(input: voice_flow::ChooseInput) -> ChooseRequest {
    ChooseRequest {
        title: input.title,
        options: input
            .options
            .into_iter()
            .map(|o| ChooseOption {
                value: o.value,
                label: o.label,
                hint: o.hint,
            })
            .collect(),
        initial: input.initial,
        description: input.description.map(AskDescription::Plain),
    }
}

fn voice_value_request(input: voice_flow::ValueInput) -> AskRequest {
    AskRequest {
        title: input.title,
        description: None,
        hint: input.hint,
        masked: input.masked,
        initial: input.initial,
        allow_empty: input.allow_empty,
    }
}

fn voice_confirm_request(input: voice_flow::ConfirmInput) -> ConfirmRequest {
    ConfirmRequest {
        title: input.title,
        consequence: screen_consequence(
            &input.consequence.summary,
            &input.consequence.detail,
            input.consequence.long_running,
            input.consequence.restarts,
        ),
        danger: input.danger,
        confirm_name: None,
    }
}

impl voice_flow::VoiceQuestions for QuestionBridge<'_> {
    fn choose(&mut self, input: voice_flow::ChooseInput) -> Option<String> {
        self.host.ask_choice(voice_choose_request(input))
    }

    fn value(&mut self, input: voice_flow::ValueInput) -> Option<String> {
        self.host.ask_value(voice_value_request(input))
    }

    fn confirm(&mut self, input: voice_flow::ConfirmInput) -> Option<bool> {
        // The Confirm screen answers false on esc; the flow reads `None` as
        // backed-out, so the app's answer is always a real yes/no.
        Some(self.host.ask_confirm(voice_confirm_request(input)))
    }

    fn search(&mut self, input: voice_flow::ChooseInput) -> voice_flow::SearchAnswer {
        let request = SearchListRequest {
            title: input.title,
            banner: None,
            description: input.description,
            options: input
                .options
                .into_iter()
                .map(|o| ChooseOption {
                    value: o.value,
                    label: o.label,
                    hint: o.hint,
                })
                .collect(),
            initial: input.initial,
        };
        voice_flow::SearchAnswer::Answered(self.host.ask_search(request))
    }
}

// ---------------------------------------------------------------------------
// Decision-model flow
// ---------------------------------------------------------------------------

fn decision_model_choose_request(input: decision_model_flow::ChooseInput) -> ChooseRequest {
    ChooseRequest {
        title: input.title,
        options: input
            .options
            .into_iter()
            .map(|o| ChooseOption {
                value: o.value,
                label: o.label,
                hint: o.hint,
            })
            .collect(),
        initial: input.initial,
        description: input.description.map(AskDescription::Plain),
    }
}

fn decision_model_value_request(input: decision_model_flow::ValueInput) -> AskRequest {
    AskRequest {
        title: input.title,
        description: None,
        hint: input.hint,
        masked: input.masked,
        initial: input.initial,
        allow_empty: input.allow_empty,
    }
}

fn decision_model_search_request(input: decision_model_flow::SearchInput) -> SearchListRequest {
    SearchListRequest {
        title: input.title,
        banner: input.banner,
        description: input.description,
        options: input
            .options
            .into_iter()
            .map(|o| ChooseOption {
                value: o.value,
                label: o.label,
                hint: o.hint,
            })
            .collect(),
        initial: input.initial,
    }
}

impl decision_model_flow::DecisionModelQuestions for QuestionBridge<'_> {
    fn choose(&mut self, input: decision_model_flow::ChooseInput) -> Option<String> {
        self.host.ask_choice(decision_model_choose_request(input))
    }

    fn value(&mut self, input: decision_model_flow::ValueInput) -> Option<String> {
        self.host.ask_value(decision_model_value_request(input))
    }

    fn search(
        &mut self,
        input: decision_model_flow::SearchInput,
    ) -> decision_model_flow::SearchAnswer {
        decision_model_flow::SearchAnswer::Answered(
            self.host.ask_search(decision_model_search_request(input)),
        )
    }

    fn test_brain(
        &mut self,
        request: decision_model_flow::TestBrainRequest,
        probe: &mut dyn FnMut() -> decision_model_flow::TestProbeResult,
    ) -> Option<decision_model_flow::TestBrainOutcome> {
        Some(self.live_test(request, probe))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::brain_flow::BrainQuestions;
    use crate::tui::channels_flow::{
        configure_telegram, ChannelsDeps, ChannelsExisting, ChannelsQuestions, TokenCheck,
    };
    use crate::tui::decision_model_flow::DecisionModelQuestions;
    use crate::tui::memory_flow::MemoryQuestions;
    use crate::tui::voice_flow::VoiceQuestions;
    use std::collections::VecDeque;

    const GOOD_TOKEN: &str = "12345678:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1";

    #[derive(Default)]
    struct TestHost {
        confirms: VecDeque<bool>,
        values: VecDeque<Option<String>>,
        choices: VecDeque<Option<String>>,
        searches: VecDeque<Option<String>>,
        seen_confirms: Vec<ConfirmRequest>,
        seen_values: Vec<AskRequest>,
        seen_choices: Vec<ChooseRequest>,
        seen_searches: Vec<SearchListRequest>,
        notes: Vec<(String, String)>,
        brain_requests: Vec<BrainTestRequest>,
        brain_answer: Option<BrainTestResult>,
        probe_calls: usize,
    }

    impl QuestionHost for TestHost {
        fn ask_confirm(&mut self, request: ConfirmRequest) -> bool {
            self.seen_confirms.push(request);
            self.confirms.pop_front().unwrap_or(false)
        }

        fn ask_value(&mut self, request: AskRequest) -> Option<String> {
            self.seen_values.push(request);
            self.values.pop_front().flatten()
        }

        fn ask_choice(&mut self, request: ChooseRequest) -> Option<String> {
            self.seen_choices.push(request);
            self.choices.pop_front().flatten()
        }

        fn ask_search(&mut self, request: SearchListRequest) -> Option<String> {
            self.seen_searches.push(request);
            self.searches.pop_front().flatten()
        }

        fn ask_brain_test(
            &mut self,
            request: BrainTestRequest,
            probe: &mut dyn FnMut() -> ProbeAnswer,
        ) -> BrainTestResult {
            self.brain_requests.push(request);
            let _answer = probe();
            self.probe_calls += 1;
            self.brain_answer.take().expect("brain answer")
        }

        fn note(&mut self, title: &str, body: &str) {
            self.notes.push((title.to_string(), body.to_string()));
        }
    }

    struct TestDeps {
        existing: Option<ChannelsExisting>,
        saved: Vec<(String, Vec<f64>)>,
    }

    impl ChannelsDeps for TestDeps {
        fn take_error(&mut self) -> Option<String> {
            None
        }
        fn existing(&self) -> Option<&ChannelsExisting> {
            self.existing.as_ref()
        }

        fn validate_token(&mut self, _token: &str) -> TokenCheck {
            TokenCheck::Ok {
                username: "bot".to_string(),
                id: 1.0,
            }
        }

        fn save(&mut self, token: &str, allowed_user_ids: &[f64]) {
            self.saved
                .push((token.to_string(), allowed_user_ids.to_vec()));
        }

        fn target_path(&self) -> &str {
            "/tmp/config.toml"
        }
    }

    // --- channels -----------------------------------------------------------

    #[test]
    fn channels_choose_carries_every_option_field_to_the_choose_screen() {
        let mut host = TestHost::default();
        host.choices.push_back(Some("phantomchat".to_string()));
        let mut bridge = QuestionBridge::new(&mut host);
        let picked = ChannelsQuestions::choose(
            &mut bridge,
            channels_flow::ChooseInput {
                title: "Chat channel for robbie".to_string(),
                description: Some("which chat surface this phantom answers on".to_string()),
                initial: Some("telegram".to_string()),
                options: vec![
                    channels_flow::ChoiceOption::new(
                        "phantomchat",
                        "PhantomChat",
                        Some("not set up"),
                    ),
                    channels_flow::ChoiceOption::new(
                        "telegram",
                        "Telegram",
                        Some("1 allowed user(s)"),
                    ),
                ],
            },
        );
        assert_eq!(picked.as_deref(), Some("phantomchat"));
        assert_eq!(
            host.seen_choices,
            vec![ChooseRequest {
                title: "Chat channel for robbie".to_string(),
                options: vec![
                    ChooseOption {
                        value: "phantomchat".to_string(),
                        label: "PhantomChat".to_string(),
                        hint: Some("not set up".to_string()),
                    },
                    ChooseOption {
                        value: "telegram".to_string(),
                        label: "Telegram".to_string(),
                        hint: Some("1 allowed user(s)".to_string()),
                    },
                ],
                initial: Some("telegram".to_string()),
                description: Some(AskDescription::Plain(
                    "which chat surface this phantom answers on".to_string()
                )),
            }]
        );
    }

    #[test]
    fn channels_value_carries_mask_hint_initial_and_allow_empty() {
        let mut host = TestHost::default();
        host.values.push_back(None);
        let mut bridge = QuestionBridge::new(&mut host);
        let answer = ChannelsQuestions::value(
            &mut bridge,
            channels_flow::ValueInput {
                title: "Paste YOUR npub".to_string(),
                hint: Some("starts with npub1…".to_string()),
                masked: false,
                initial: Some("npub1abc".to_string()),
                allow_empty: true,
            },
        );
        assert_eq!(answer, None);
        assert_eq!(
            host.seen_values,
            vec![AskRequest {
                title: "Paste YOUR npub".to_string(),
                description: None,
                hint: Some("starts with npub1…".to_string()),
                masked: false,
                initial: Some("npub1abc".to_string()),
                allow_empty: true,
            }]
        );
    }

    #[test]
    fn channels_confirm_maps_the_consequence_panel_and_empty_strings_are_absent() {
        let mut host = TestHost::default();
        host.confirms.push_back(false);
        let mut bridge = QuestionBridge::new(&mut host);
        let yes = ChannelsQuestions::confirm(
            &mut bridge,
            channels_flow::ConfirmInput {
                title: "Answer anyone who messages this bot?".to_string(),
                consequence: channels_flow::Consequence {
                    summary: "removes the allowlist".to_string(),
                    detail: String::new(),
                    long_running: false,
                    restarts: true,
                },
                danger: true,
            },
        );
        assert!(!yes);
        assert_eq!(
            host.seen_confirms,
            vec![ConfirmRequest {
                title: "Answer anyone who messages this bot?".to_string(),
                consequence: ScreenConsequence {
                    summary: Some("removes the allowlist".to_string()),
                    detail: None,
                    long_running: false,
                    restarts: true,
                },
                danger: true,
                confirm_name: None,
            }]
        );
    }

    #[test]
    fn channels_flow_runs_end_to_end_through_the_bridge() {
        let mut host = TestHost::default();
        host.values.push_back(Some(GOOD_TOKEN.to_string()));
        host.values.push_back(Some("111, 222".to_string()));
        let mut bridge = QuestionBridge::new(&mut host);
        let mut deps = TestDeps {
            existing: None,
            saved: vec![],
        };
        let notice = configure_telegram("robbie", &mut bridge, &mut deps);
        assert_eq!(notice, "channels saved to /tmp/config.toml — bot @bot");
        assert_eq!(
            deps.saved,
            vec![(GOOD_TOKEN.to_string(), vec![111.0, 222.0])]
        );
        assert_eq!(host.seen_values.len(), 2);
        assert!(host.seen_values[0].masked);
        assert!(!host.seen_values[1].masked);
        assert_eq!(host.seen_values[1].initial.as_deref(), Some(""));
        assert_eq!(
            host.seen_values[1].title,
            "Paste your Telegram user ID from @userinfobot (e.g. 123456789) — comma-separate for more"
        );
    }

    // --- brain --------------------------------------------------------------

    #[test]
    fn brain_search_lands_on_the_search_list_screen_with_its_banner() {
        let mut host = TestHost::default();
        host.searches.push_back(Some("openrouter".to_string()));
        let mut bridge = QuestionBridge::new(&mut host);
        let picked = BrainQuestions::search(
            &mut bridge,
            brain_flow::SearchInput {
                title: "Which provider?".to_string(),
                banner: Some("Selecting the primitive harness".to_string()),
                description: Some("one provider hosts the model".to_string()),
                initial: Some("anthropic".to_string()),
                options: vec![brain_flow::ChoiceOption {
                    value: "openrouter".to_string(),
                    label: "OpenRouter".to_string(),
                    hint: Some("many models".to_string()),
                }],
            },
        );
        assert_eq!(picked.as_deref(), Some("openrouter"));
        assert_eq!(
            host.seen_searches,
            vec![SearchListRequest {
                title: "Which provider?".to_string(),
                banner: Some("Selecting the primitive harness".to_string()),
                description: Some("one provider hosts the model".to_string()),
                options: vec![ChooseOption {
                    value: "openrouter".to_string(),
                    label: "OpenRouter".to_string(),
                    hint: Some("many models".to_string()),
                }],
                initial: Some("anthropic".to_string()),
            }]
        );
    }

    #[test]
    fn brain_note_goes_to_the_notice_bar() {
        let mut host = TestHost::default();
        let mut bridge = QuestionBridge::new(&mut host);
        BrainQuestions::note(
            &mut bridge,
            "Brain",
            "installing the Pi harness\nsecond line",
        );
        assert_eq!(
            host.notes,
            vec![(
                "Brain".to_string(),
                "installing the Pi harness\nsecond line".to_string()
            )]
        );
    }

    #[test]
    fn brain_value_has_no_initial_and_keeps_the_mask() {
        let mut host = TestHost::default();
        host.values.push_back(Some("sk-abc".to_string()));
        let mut bridge = QuestionBridge::new(&mut host);
        let answer = BrainQuestions::value(
            &mut bridge,
            brain_flow::ValueInput {
                title: "API key for openrouter".to_string(),
                hint: Some("checked against the endpoint".to_string()),
                masked: true,
                allow_empty: false,
            },
        );
        assert_eq!(answer.as_deref(), Some("sk-abc"));
        assert_eq!(
            host.seen_values,
            vec![AskRequest {
                title: "API key for openrouter".to_string(),
                description: None,
                hint: Some("checked against the endpoint".to_string()),
                masked: true,
                initial: None,
                allow_empty: false,
            }]
        );
    }

    // --- memory -------------------------------------------------------------

    #[test]
    fn memory_search_answers_through_the_search_screen_not_as_unsupported() {
        let mut host = TestHost::default();
        host.searches.push_back(None);
        let mut bridge = QuestionBridge::new(&mut host);
        let answer = MemoryQuestions::search(
            &mut bridge,
            memory_flow::ChooseInput {
                title: "Which embedding model?".to_string(),
                description: Some("determines recall quality".to_string()),
                initial: Some("openai/text-embedding-3-small".to_string()),
                options: vec![memory_flow::ChoiceOption::new(
                    "openai/text-embedding-3-small",
                    "text-embedding-3-small",
                    Some("1536 dims".to_string()),
                )],
            },
        );
        assert_eq!(answer, memory_flow::SearchAnswer::Answered(None));
        assert_eq!(host.seen_searches.len(), 1);
        assert_eq!(host.seen_searches[0].banner, None);
        assert_eq!(host.seen_searches[0].title, "Which embedding model?");
        assert_eq!(
            host.seen_searches[0].initial.as_deref(),
            Some("openai/text-embedding-3-small")
        );
    }

    #[test]
    fn memory_choose_and_value_carry_their_fields() {
        let mut host = TestHost::default();
        host.choices.push_back(Some("openai".to_string()));
        host.values.push_back(Some("sk-key".to_string()));
        let mut bridge = QuestionBridge::new(&mut host);
        let picked = MemoryQuestions::choose(
            &mut bridge,
            memory_flow::ChooseInput {
                title: "Embedding provider".to_string(),
                description: None,
                initial: Some("openai".to_string()),
                options: vec![memory_flow::ChoiceOption::new("openai", "OpenAI", None)],
            },
        );
        assert_eq!(picked.as_deref(), Some("openai"));
        let typed = MemoryQuestions::value(
            &mut bridge,
            memory_flow::ValueInput {
                title: "OpenAI API key".to_string(),
                hint: Some("stored in the vault".to_string()),
                masked: true,
                initial: None,
                allow_empty: false,
            },
        );
        assert_eq!(typed.as_deref(), Some("sk-key"));
        assert_eq!(host.seen_choices[0].description, None);
        assert_eq!(host.seen_choices[0].options[0].label, "OpenAI");
        assert!(host.seen_values[0].masked);
        assert_eq!(
            host.seen_values[0].hint.as_deref(),
            Some("stored in the vault")
        );
    }

    // --- voice --------------------------------------------------------------

    #[test]
    fn voice_confirm_answers_some_no_on_esc() {
        let mut host = TestHost::default();
        host.confirms.push_back(false);
        let mut bridge = QuestionBridge::new(&mut host);
        let answer = VoiceQuestions::confirm(
            &mut bridge,
            voice_flow::ConfirmInput {
                title: "Use stored key for OpenAI?".to_string(),
                consequence: voice_flow::Consequence {
                    summary: "reuses this persona's stored credential".to_string(),
                    detail: "The secret value is not displayed or copied from another persona."
                        .to_string(),
                    long_running: false,
                    restarts: false,
                },
                danger: false,
            },
        );
        assert_eq!(answer, Some(false));
        assert_eq!(host.seen_confirms.len(), 1);
        assert_eq!(
            host.seen_confirms[0].consequence.summary.as_deref(),
            Some("reuses this persona's stored credential")
        );
        assert_eq!(
            host.seen_confirms[0].consequence.detail.as_deref(),
            Some("The secret value is not displayed or copied from another persona.")
        );
        assert!(!host.seen_confirms[0].danger);
    }

    #[test]
    fn voice_search_answers_through_the_search_screen() {
        let mut host = TestHost::default();
        host.searches.push_back(Some("alloy".to_string()));
        let mut bridge = QuestionBridge::new(&mut host);
        let answer = VoiceQuestions::search(
            &mut bridge,
            voice_flow::ChooseInput {
                title: "Which voice?".to_string(),
                description: None,
                initial: None,
                options: vec![voice_flow::ChoiceOption::new("alloy", "Alloy", None)],
            },
        );
        assert_eq!(
            answer,
            voice_flow::SearchAnswer::Answered(Some("alloy".to_string()))
        );
        assert_eq!(host.seen_searches[0].banner, None);
    }

    // --- decision model -----------------------------------------------------

    #[test]
    fn decision_model_search_answers_through_the_search_screen() {
        let mut host = TestHost::default();
        host.searches.push_back(Some("gpt-5".to_string()));
        let mut bridge = QuestionBridge::new(&mut host);
        let answer = DecisionModelQuestions::search(
            &mut bridge,
            decision_model_flow::SearchInput {
                title: "Decision model".to_string(),
                banner: Some("Selecting the decision model".to_string()),
                description: None,
                initial: Some("gpt-5-mini".to_string()),
                options: vec![decision_model_flow::ChoiceOption {
                    value: "gpt-5".to_string(),
                    label: "GPT-5".to_string(),
                    hint: None,
                }],
            },
        );
        assert_eq!(
            answer,
            decision_model_flow::SearchAnswer::Answered(Some("gpt-5".to_string()))
        );
        assert_eq!(
            host.seen_searches[0].banner.as_deref(),
            Some("Selecting the decision model")
        );
    }

    #[test]
    fn decision_model_brain_test_maps_the_screen_request_and_a_success_outcome() {
        let mut host = TestHost {
            brain_answer: Some(BrainTestResult::Success {
                apply: true,
                detail: "pong".to_string(),
            }),
            ..Default::default()
        };
        let mut bridge = QuestionBridge::new(&mut host);
        let outcome = DecisionModelQuestions::test_brain(
            &mut bridge,
            decision_model_flow::TestBrainRequest {
                persona: "robbie".to_string(),
                harness: "Decision Model (gpt-5)".to_string(),
                frame_title: vec![
                    "decision-model".to_string(),
                    "robbie".to_string(),
                    "test".to_string(),
                ],
                description: "Sending a test decision to verify model responses and credentials."
                    .to_string(),
            },
            &mut || decision_model_flow::TestProbeResult {
                ok: true,
                detail: "pong".to_string(),
            },
        );
        assert_eq!(
            outcome,
            Some(decision_model_flow::TestBrainOutcome::Ok {
                apply: true,
                detail: "pong".to_string(),
            })
        );
        assert_eq!(host.probe_calls, 1);
        assert_eq!(
            host.brain_requests,
            vec![BrainTestRequest {
                persona: "robbie".to_string(),
                harness: "Decision Model (gpt-5)".to_string(),
                frame_title: Some(vec![
                    "decision-model".to_string(),
                    "robbie".to_string(),
                    "test".to_string(),
                ]),
                description: Some(
                    "Sending a test decision to verify model responses and credentials."
                        .to_string()
                ),
            }]
        );
    }

    #[test]
    fn decision_model_brain_test_maps_a_failure_outcome() {
        let mut host = TestHost {
            brain_answer: Some(BrainTestResult::Failure {
                retry: true,
                detail: "rate limit".to_string(),
            }),
            ..Default::default()
        };
        let mut bridge = QuestionBridge::new(&mut host);
        let outcome = DecisionModelQuestions::test_brain(
            &mut bridge,
            decision_model_flow::TestBrainRequest {
                persona: "robbie".to_string(),
                harness: "Decision Model (gpt-5)".to_string(),
                frame_title: vec![
                    "decision-model".to_string(),
                    "robbie".to_string(),
                    "test".to_string(),
                ],
                description: "desc".to_string(),
            },
            &mut || decision_model_flow::TestProbeResult {
                ok: false,
                detail: "401".to_string(),
            },
        );
        assert_eq!(
            outcome,
            Some(decision_model_flow::TestBrainOutcome::Fail {
                retry: true,
                detail: "rate limit".to_string(),
            })
        );
        assert_eq!(host.probe_calls, 1);
    }

    #[test]
    fn the_brain_setup_confirms_its_restart_and_runs_its_test_on_screens() {
        let mut host = TestHost {
            confirms: [true].into(),
            brain_answer: Some(BrainTestResult::Success {
                apply: true,
                detail: "ready".into(),
            }),
            ..Default::default()
        };
        let mut bridge = QuestionBridge::new(&mut host);
        assert!(bridge.confirm_restart("Restart?"));
        let request = decision_model_flow::TestBrainRequest {
            persona: "kai".into(),
            harness: "Native".into(),
            frame_title: vec!["brain".into()],
            description: "d".into(),
        };
        let mut probe = || decision_model_flow::TestProbeResult {
            ok: true,
            detail: "ready".into(),
        };
        assert_eq!(
            BrainQuestions::test_brain(&mut bridge, request, &mut probe),
            Some(decision_model_flow::TestBrainOutcome::Ok {
                apply: true,
                detail: "ready".into(),
            })
        );
        assert!(host.seen_confirms[0].consequence.restarts);
        assert_eq!(host.brain_requests[0].harness, "Native");
    }
}
