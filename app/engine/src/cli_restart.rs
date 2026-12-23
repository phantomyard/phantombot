//! `maybePromptRestart` / `maybeUpgradeUnit` (`src/cli/harness.ts`, R7): the
//! step every configuration wizard ends on. A saved setting only reaches a
//! running daemon after a restart, so the wizard first brings a stale
//! service-manager unit up to the current template and then, when the daemon
//! is running, offers the restart.

use crate::cli_prompt::{ConfirmPrompt, Prompter};
use crate::services::lifecycle::{restart_command, ServiceControl};

pub const RESTART_QUESTION: &str = "phantombot is currently running. Restart to apply changes?";

/// `maybeUpgradeUnit`: rerender a stale unit and say so.
pub fn maybe_upgrade_unit(svc: &mut dyn ServiceControl, prompter: &mut dyn Prompter) {
    let r = svc.rerender_unit_if_stale();
    if !r.rerendered {
        return;
    }
    let note = match r.backup_path.filter(|p| !p.is_empty()) {
        Some(path) => format!(
            "service-manager unit upgraded to current template\nprevious contents saved to {path}"
        ),
        None => "service-manager unit upgraded to current template".to_string(),
    };
    prompter.note("Unit", &note);
}

/// `maybePromptRestart`: the unit upgrade ALWAYS runs, and before the restart,
/// so the daemon comes back on the current template. Backing out of the
/// question counts as "no".
pub fn maybe_prompt_restart(svc: &mut dyn ServiceControl, prompter: &mut dyn Prompter) {
    maybe_upgrade_unit(svc, prompter);
    if !svc.is_active() {
        return;
    }
    let proceed = prompter
        .confirm(&ConfirmPrompt {
            title: RESTART_QUESTION.to_string(),
            detail: Some("restarts daemon".to_string()),
            initial: Some(true),
        })
        .unwrap_or(false);
    if !proceed {
        prompter.note(
            "Restart",
            &format!(
                "skipped — restart later with: {}",
                restart_command(None, None)
            ),
        );
        return;
    }
    let r = svc.restart();
    let note = if r.ok {
        "restarted".to_string()
    } else {
        format!(
            "restart failed: {}",
            r.stderr.unwrap_or_else(|| "unknown".to_string())
        )
    };
    prompter.note("Restart", &note);
}

#[cfg(test)]
pub(crate) mod testing {
    use crate::services::lifecycle::{RerenderResult, ServiceControl, ServiceControlResult};

    /// A service control that records the order of its calls.
    #[derive(Default)]
    pub(crate) struct FakeService {
        pub active: bool,
        pub rerender: RerenderResult,
        pub restart_error: Option<String>,
        pub calls: Vec<&'static str>,
    }

    impl ServiceControl for FakeService {
        fn is_active(&mut self) -> bool {
            self.active
        }
        fn start(&mut self) -> ServiceControlResult {
            unreachable!("a wizard never starts the service")
        }
        fn stop(&mut self) -> ServiceControlResult {
            unreachable!("a wizard never stops the service")
        }
        fn restart(&mut self) -> ServiceControlResult {
            self.calls.push("restart");
            ServiceControlResult {
                ok: self.restart_error.is_none(),
                stderr: self.restart_error.clone(),
            }
        }
        fn rerender_unit_if_stale(&mut self) -> RerenderResult {
            self.calls.push("rerender");
            self.rerender.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::FakeService;
    use super::*;
    use crate::cli_prompt::{ChoosePrompt, ValuePrompt};
    use crate::services::lifecycle::RerenderResult;

    struct Asked {
        answer: Option<bool>,
        confirms: usize,
        notes: Vec<(String, String)>,
    }

    impl Prompter for Asked {
        fn intro(&mut self, _t: &str) {}
        fn outro(&mut self, _m: &str) {}
        fn note(&mut self, t: &str, b: &str) {
            self.notes.push((t.to_string(), b.to_string()));
        }
        fn choose(&mut self, _i: &ChoosePrompt) -> Option<String> {
            None
        }
        fn value(&mut self, _i: &ValuePrompt) -> Option<String> {
            None
        }
        fn confirm(&mut self, i: &ConfirmPrompt) -> Option<bool> {
            assert_eq!(i.title, RESTART_QUESTION);
            assert_eq!(i.initial, Some(true));
            self.confirms += 1;
            self.answer
        }
    }

    fn asked(answer: Option<bool>) -> Asked {
        Asked {
            answer,
            confirms: 0,
            notes: Vec::new(),
        }
    }

    #[test]
    fn a_stale_unit_is_rerendered_before_the_restart() {
        let mut svc = FakeService {
            active: true,
            rerender: RerenderResult {
                rerendered: true,
                backup_path: Some("/u/phantombot.service.bak".into()),
            },
            ..Default::default()
        };
        let mut q = asked(Some(true));
        maybe_prompt_restart(&mut svc, &mut q);
        assert_eq!(svc.calls, vec!["rerender", "restart"]);
        assert_eq!(
            q.notes,
            vec![
                (
                    "Unit".to_string(),
                    "service-manager unit upgraded to current template\nprevious contents saved to /u/phantombot.service.bak".to_string()
                ),
                ("Restart".to_string(), "restarted".to_string()),
            ]
        );
    }

    #[test]
    fn declining_or_backing_out_skips_the_restart_with_a_hint() {
        for answer in [Some(false), None] {
            let mut svc = FakeService {
                active: true,
                ..Default::default()
            };
            let mut q = asked(answer);
            maybe_prompt_restart(&mut svc, &mut q);
            assert_eq!(svc.calls, vec!["rerender"]);
            assert_eq!(q.notes.len(), 1);
            assert!(q.notes[0].1.starts_with("skipped — restart later with: "));
        }
    }

    #[test]
    fn a_stopped_daemon_is_never_asked_about() {
        let mut svc = FakeService::default();
        let mut q = asked(Some(true));
        maybe_prompt_restart(&mut svc, &mut q);
        assert_eq!(svc.calls, vec!["rerender"]);
        assert_eq!(q.confirms, 0);
        assert!(q.notes.is_empty());
    }

    #[test]
    fn a_failed_restart_is_reported() {
        let mut svc = FakeService {
            active: true,
            restart_error: Some("unit masked".into()),
            ..Default::default()
        };
        let mut q = asked(Some(true));
        maybe_prompt_restart(&mut svc, &mut q);
        assert_eq!(q.notes[0].1, "restart failed: unit masked");
    }
}
