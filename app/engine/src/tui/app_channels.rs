//! The Configure → Chat Channels row wiring (`changeChannels` in
//! `src/tui/App.tsx`), R8b.
//!
//! Configure → Channels opens the channel picker, runs the SAME walkthrough
//! `phantombot phantomchat` and `phantombot telegram` run
//! ([`super::channels_flow`]) on the picker's answer — asked on screens
//! instead of `@clack`, with the CLI's own write paths — lands the notice,
//! and then offers the service restart, but only when the walkthrough
//! actually SAVED something.
//!
//! The questions reach the screens through any [`ChannelsQuestions`]: the
//! app's question bridge in the running TUI, canned answers in a test. The
//! writes are the caller's deps. Deliberately pure: no terminal, no fs, no
//! threads.

use super::app_settings::{
    channels_failed, channels_notice, channels_prompt, channels_saved, PhantomchatChannelInfo,
    TelegramChannelInfo,
};
use super::ask::AskDescription;
use super::channels_flow::{
    configure_phantomchat, configure_telegram, ChannelsDeps, ChannelsQuestions, ChoiceOption,
    ChooseInput, ConfirmInput, Consequence, PhantomchatDeps,
};
use super::choose::ChooseRequest;
use crate::cli_prompt::{ChoosePrompt, ConfirmPrompt, Prompter, ValuePrompt};
use crate::cli_restart::maybe_prompt_restart;
use crate::services::lifecycle::ServiceControl;

/// The app's channel picker ([`super::app_settings::channels_prompt`]) as the
/// flow's question input.
fn choose_input(request: ChooseRequest) -> ChooseInput {
    ChooseInput {
        title: request.title,
        description: request.description.map(|d| d.plain_text()),
        initial: request.initial,
        options: request
            .options
            .into_iter()
            .map(|o| ChoiceOption {
                value: o.value,
                label: o.label,
                hint: o.hint,
            })
            .collect(),
    }
}

/// The restart prompt (`maybePromptRestart`'s `askConfirmValue` callback and
/// the `note` that lands its answer on the notice bar).
struct RestartPrompter<'a> {
    q: &'a mut dyn ChannelsQuestions,
    notice: Option<String>,
}

impl Prompter for RestartPrompter<'_> {
    fn intro(&mut self, _title: &str) {}
    fn outro(&mut self, _message: &str) {}

    /// `(body, title) => setNotice(title ? `${title}: ${body.split("\n")[0]}` : body)`.
    fn note(&mut self, title: &str, body: &str) {
        let first_line = body.lines().next().unwrap_or("");
        self.notice = Some(if title.is_empty() {
            body.to_string()
        } else {
            format!("{title}: {first_line}")
        });
    }

    fn choose(&mut self, _input: &ChoosePrompt) -> Option<String> {
        None
    }

    fn value(&mut self, _input: &ValuePrompt) -> Option<String> {
        None
    }

    /// `askConfirmValue({ title, consequence: { summary: "", detail: "",
    /// longRunning: false, restarts: true } })` — a confirm is never a cancel,
    /// so backing out counts as "no".
    fn confirm(&mut self, input: &ConfirmPrompt) -> Option<bool> {
        Some(self.q.confirm(ConfirmInput {
            title: input.title.clone(),
            consequence: Consequence {
                summary: String::new(),
                detail: String::new(),
                long_running: false,
                restarts: true,
            },
            danger: false,
        }))
    }
}

/// `changeChannels` — the Configure → Channels row, from the picker to the
/// notice.
///
/// Returns the notice `setNotice` ends on; `setPrompting(false)` and `refresh`
/// are the host's, as in `App.tsx`'s `finally`.
pub fn change_channels(
    persona: &str,
    phantomchat_info: Option<&PhantomchatChannelInfo>,
    telegram_info: Option<&TelegramChannelInfo>,
    q: &mut dyn ChannelsQuestions,
    phantomchat: &mut dyn PhantomchatDeps,
    telegram: &mut dyn ChannelsDeps,
    svc: &mut dyn ServiceControl,
) -> String {
    // Which channel to walk? The Choose screen, with the current state in
    // each row's hint; esc is "did nothing" — no gate, no walkthrough.
    let pick = q.choose(choose_input(channels_prompt(
        persona,
        phantomchat_info,
        telegram_info,
    )));
    let Some(which) = pick else {
        return channels_notice(&[]);
    };

    // The user PICKED the channel, so there is no offer/skip gate here.
    let (notice, error) = if which == "phantomchat" {
        let notice = configure_phantomchat(persona, q, phantomchat);
        (notice, phantomchat.take_error())
    } else {
        let notice = configure_telegram(persona, q, telegram);
        (notice, telegram.take_error())
    };
    // `App.tsx`'s catch: a failed write is not a save, so no restart offer.
    if let Some(e) = error {
        return channels_failed(&e);
    }
    let notices = vec![notice];
    let mut landed = channels_notice(&notices);

    // A channel change only bites on the next service spawn, so offer the
    // restart — but only when something was actually SAVED.
    if channels_saved(&notices) {
        let mut prompter = RestartPrompter { q, notice: None };
        maybe_prompt_restart(svc, &mut prompter);
        if let Some(note) = prompter.notice {
            landed = note;
        }
    }
    landed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_restart::testing::FakeService;
    use crate::cli_restart::RESTART_QUESTION;
    use crate::services::lifecycle::{restart_command, RerenderResult};
    use crate::tui::channels_flow::{
        ChannelsExisting, PhantomchatExisting, TokenCheck, ValueInput,
    };
    use std::collections::VecDeque;

    const GOOD: &str = "12345678:AAeeFFggHHiiJJkkLLmmNNooPPqqRRssTT1";
    const NPUB: &str = "npub1sn0wdenkukak0d9dfczzeacvhkrgz92ak56egt7vdgzn8pv2wfqqhrjdv9";

    #[derive(Default)]
    struct TestQuestions {
        chooses: VecDeque<Option<String>>,
        values: VecDeque<Option<String>>,
        confirms: VecDeque<bool>,
        seen_choices: Vec<ChooseInput>,
        seen_values: Vec<ValueInput>,
        seen_confirms: Vec<ConfirmInput>,
    }

    impl TestQuestions {
        fn new(chooses: Vec<Option<&str>>, values: Vec<Option<&str>>, confirms: Vec<bool>) -> Self {
            TestQuestions {
                chooses: chooses.into_iter().map(|c| c.map(str::to_string)).collect(),
                values: values.into_iter().map(|c| c.map(str::to_string)).collect(),
                confirms: confirms.into(),
                ..Default::default()
            }
        }
    }

    impl ChannelsQuestions for TestQuestions {
        fn choose(&mut self, input: ChooseInput) -> Option<String> {
            self.seen_choices.push(input);
            self.chooses.pop_front().flatten()
        }
        fn value(&mut self, input: ValueInput) -> Option<String> {
            self.seen_values.push(input);
            self.values.pop_front().flatten()
        }
        fn confirm(&mut self, input: ConfirmInput) -> bool {
            self.seen_confirms.push(input);
            self.confirms.pop_front().unwrap_or(false)
        }
    }

    struct TestPhantomchat {
        saved: Vec<Vec<String>>,
    }

    impl PhantomchatDeps for TestPhantomchat {
        fn take_error(&mut self) -> Option<String> {
            None
        }
        fn identity(&mut self) -> PhantomchatExisting {
            PhantomchatExisting {
                npub: NPUB.to_string(),
                allowed_npubs: vec![],
            }
        }
        fn save(&mut self, allowed_npubs: &[String]) -> String {
            self.saved.push(allowed_npubs.to_vec());
            "/tmp/phantomchat.json".to_string()
        }
    }

    struct TestTelegram {
        existing: Option<ChannelsExisting>,
        saved: Vec<(String, Vec<f64>)>,
    }

    impl ChannelsDeps for TestTelegram {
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

    fn phantomchat() -> TestPhantomchat {
        TestPhantomchat { saved: vec![] }
    }

    fn telegram() -> TestTelegram {
        TestTelegram {
            existing: None,
            saved: vec![],
        }
    }

    fn active_service() -> FakeService {
        FakeService {
            active: true,
            ..Default::default()
        }
    }

    // --- the picker ---------------------------------------------------------

    #[test]
    fn the_picker_is_the_channels_prompt_with_each_channel_state_in_its_hint() {
        let mut q = TestQuestions::new(vec![None], vec![], vec![]);
        let mut ph = phantomchat();
        let mut tg = telegram();
        let mut svc = active_service();
        let info = PhantomchatChannelInfo { allowed_npubs: 2 };
        let tinfo = TelegramChannelInfo {
            has_token: true,
            allowed_user_ids: 3,
        };
        let notice = change_channels(
            "lena",
            Some(&info),
            Some(&tinfo),
            &mut q,
            &mut ph,
            &mut tg,
            &mut svc,
        );
        assert_eq!(notice, "channels unchanged");
        let picker = &q.seen_choices[0];
        assert_eq!(picker.title, "Chat channel for lena");
        assert_eq!(
            picker.description,
            Some(AskDescription::Plain(
                "which chat surface this phantom answers on".to_string()
            ))
        );
        assert_eq!(
            picker
                .options
                .iter()
                .map(|o| (o.value.as_str(), o.label.as_str(), o.hint.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("phantomchat", "PhantomChat", Some("2 allowed npub(s)")),
                ("telegram", "Telegram", Some("3 allowed user(s)")),
            ]
        );
    }

    #[test]
    fn esc_on_the_picker_writes_nothing() {
        let mut q = TestQuestions::new(vec![None], vec![], vec![]);
        let mut ph = phantomchat();
        let mut tg = telegram();
        let mut svc = active_service();
        let notice = change_channels("lena", None, None, &mut q, &mut ph, &mut tg, &mut svc);
        assert_eq!(notice, "channels unchanged");
        assert!(ph.saved.is_empty());
        assert!(tg.saved.is_empty());
        assert!(q.seen_values.is_empty());
        assert!(svc.calls.is_empty());
    }

    // --- the two walks ------------------------------------------------------

    #[test]
    fn phantomchat_pick_runs_the_phantomchat_walk_only() {
        let mut q = TestQuestions::new(vec![Some("phantomchat")], vec![Some(NPUB)], vec![]);
        let mut ph = phantomchat();
        let mut tg = telegram();
        let mut svc = FakeService::default();
        let notice = change_channels("lena", None, None, &mut q, &mut ph, &mut tg, &mut svc);
        assert_eq!(ph.saved, vec![vec![NPUB.to_string()]]);
        assert!(tg.saved.is_empty());
        assert_eq!(notice, "phantomchat saved to /tmp/phantomchat.json");
    }

    #[test]
    fn telegram_pick_runs_the_telegram_walk_only() {
        let mut q = TestQuestions::new(
            vec![Some("telegram")],
            vec![Some(GOOD), Some("111, 222")],
            vec![],
        );
        let mut ph = phantomchat();
        let mut tg = telegram();
        let mut svc = active_service();
        svc.active = false;
        let notice = change_channels("lena", None, None, &mut q, &mut ph, &mut tg, &mut svc);
        assert!(ph.saved.is_empty());
        assert_eq!(tg.saved, vec![(GOOD.to_string(), vec![111.0, 222.0])]);
        assert_eq!(notice, "channels saved to /tmp/config.toml — bot @bot");
    }

    // --- the restart offer --------------------------------------------------

    #[test]
    fn a_saved_walk_offers_the_restart_and_applies_it() {
        let mut q = TestQuestions::new(vec![Some("phantomchat")], vec![Some(NPUB)], vec![true]);
        let mut ph = phantomchat();
        let mut tg = telegram();
        let mut svc = active_service();
        let notice = change_channels("lena", None, None, &mut q, &mut ph, &mut tg, &mut svc);
        assert_eq!(notice, "Restart: restarted");
        assert_eq!(svc.calls, vec!["rerender", "restart"]);
        let confirm = &q.seen_confirms[0];
        assert_eq!(confirm.title, RESTART_QUESTION);
        assert!(confirm.consequence.restarts);
        assert!(confirm.consequence.summary.is_empty());
        assert!(confirm.consequence.detail.is_empty());
        assert!(!confirm.consequence.long_running);
        assert!(!confirm.danger);
    }

    #[test]
    fn a_declined_restart_lands_the_skip_note() {
        let mut q = TestQuestions::new(vec![Some("phantomchat")], vec![Some(NPUB)], vec![false]);
        let mut ph = phantomchat();
        let mut tg = telegram();
        let mut svc = active_service();
        let notice = change_channels("lena", None, None, &mut q, &mut ph, &mut tg, &mut svc);
        assert_eq!(
            notice,
            format!(
                "Restart: skipped — restart later with: {}",
                restart_command(None, None)
            )
        );
        assert_eq!(svc.calls, vec!["rerender"]);
    }

    #[test]
    fn a_walk_that_saved_nothing_never_offers_a_restart() {
        let mut q = TestQuestions::new(vec![Some("phantomchat")], vec![None], vec![]);
        let mut ph = phantomchat();
        let mut tg = telegram();
        let mut svc = active_service();
        let notice = change_channels("lena", None, None, &mut q, &mut ph, &mut tg, &mut svc);
        assert_eq!(notice, "phantomchat unchanged");
        assert!(q.seen_confirms.is_empty());
        assert!(svc.calls.is_empty());
    }

    #[test]
    fn a_rejected_telegram_token_never_offers_a_restart() {
        struct Rejecting(TestTelegram);
        impl ChannelsDeps for Rejecting {
            fn take_error(&mut self) -> Option<String> {
                None
            }
            fn existing(&self) -> Option<&ChannelsExisting> {
                self.0.existing()
            }
            fn validate_token(&mut self, _token: &str) -> TokenCheck {
                TokenCheck::Err {
                    error: "401 Unauthorized".to_string(),
                }
            }
            fn save(&mut self, token: &str, ids: &[f64]) {
                self.0.save(token, ids);
            }
            fn target_path(&self) -> &str {
                self.0.target_path()
            }
        }
        let mut q = TestQuestions::new(vec![Some("telegram")], vec![Some(GOOD)], vec![]);
        let mut ph = phantomchat();
        let mut tg = Rejecting(telegram());
        let mut svc = active_service();
        let notice = change_channels("lena", None, None, &mut q, &mut ph, &mut tg, &mut svc);
        assert_eq!(
            notice,
            "channels unchanged — token rejected: 401 Unauthorized"
        );
        assert!(q.seen_confirms.is_empty());
        assert!(svc.calls.is_empty());
    }

    #[test]
    fn a_stale_unit_upgrade_lands_its_own_note_when_no_restart_is_asked() {
        let mut q = TestQuestions::new(vec![Some("phantomchat")], vec![Some(NPUB)], vec![]);
        let mut ph = phantomchat();
        let mut tg = telegram();
        let mut svc = FakeService {
            active: false,
            rerender: RerenderResult {
                rerendered: true,
                backup_path: Some("/tmp/unit.bak".to_string()),
            },
            ..Default::default()
        };
        let notice = change_channels("lena", None, None, &mut q, &mut ph, &mut tg, &mut svc);
        assert_eq!(
            notice,
            "Unit: service-manager unit upgraded to current template"
        );
        assert_eq!(svc.calls, vec!["rerender"]);
        assert!(q.seen_confirms.is_empty());
    }

    #[test]
    fn a_failed_write_lands_the_failure_and_never_offers_a_restart() {
        // As the CLI deps do it: save() cannot fail, the error is parked.
        struct Failing(Option<String>);
        impl PhantomchatDeps for Failing {
            fn take_error(&mut self) -> Option<String> {
                self.0.take()
            }
            fn identity(&mut self) -> PhantomchatExisting {
                PhantomchatExisting {
                    npub: NPUB.to_string(),
                    allowed_npubs: vec![],
                }
            }
            fn save(&mut self, _allowed_npubs: &[String]) -> String {
                self.0 = Some("disk full".to_string());
                String::new()
            }
        }
        let mut q = TestQuestions::new(vec![Some("phantomchat")], vec![Some(NPUB)], vec![true]);
        let mut ph = Failing(None);
        let mut tg = telegram();
        let mut svc = active_service();
        let notice = change_channels("lena", None, None, &mut q, &mut ph, &mut tg, &mut svc);
        assert_eq!(
            (notice.as_str(), svc.calls.as_slice()),
            ("channels failed: disk full", &[][..])
        );
    }
}
