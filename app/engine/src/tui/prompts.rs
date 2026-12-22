//! The bracket that lends the terminal to something that is not the app
//! (`src/tui/prompts.ts`).
//!
//! The TUI no longer ASKS anything here: yes/no is `screens/Confirm.tsx`, a
//! typed value is `screens/Ask.tsx` and a list is `screens/Choose.tsx`, all
//! inside the app with its header, footer and `esc`. What remains is the
//! hand-over itself, still needed for the two things that genuinely are other
//! programs: `$EDITOR`, and the `@clack` subcommand flows behind Brain and
//! Channels until those are ported too.
//!
//! The prompt writes to the terminal directly and reads the real stdin; the
//! renderer cannot be paused. So a hand-over is bracketed by a HOST that
//! suspends the renderer — its writes are gated off, keystrokes stop being
//! forwarded to it, the alternate screen is left — and resumes it exactly
//! once afterwards, even when the hand-over throws.
//!
//! TS keeps the host in a module-level slot (`setPromptHost` returns a restore
//! closure). The Rust port passes the host in instead: the entrypoint owns it,
//! and a global slot would need interior mutability for no gain. The bracket
//! itself — suspend, run, resume once even on panic — is the same.

/// A host that suspends the renderer for the duration of a hand-over and
/// resumes it exactly once afterwards.
pub trait PromptHost {
    /// Gate the renderer's writes off and leave the alternate screen.
    fn suspend(&self);
    /// Re-enter the alternate screen and repaint a full frame.
    fn resume(&self);
}

/// The default host: a pass-through, so these functions are directly callable
/// from tests and from any non-TUI caller without a terminal dance.
#[derive(Debug, Default, Clone, Copy)]
pub struct PassThroughHost;

impl PromptHost for PassThroughHost {
    fn suspend(&self) {}
    fn resume(&self) {}
}

/// Resume the host when the bracket closes, panic included.
struct Resume<'a, H: PromptHost>(&'a H);

impl<H: PromptHost> Drop for Resume<'_, H> {
    fn drop(&mut self) {
        self.0.resume();
    }
}

/// Run `f` with the renderer suspended, resuming exactly once afterwards —
/// including when `f` panics. A hand-over that never resumed would leave the
/// user staring at a frozen frame with no keys forwarded.
pub fn with_prompt_terminal<H: PromptHost, T>(host: &H, f: impl FnOnce() -> T) -> T {
    host.suspend();
    let _resume = Resume(host);
    f()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct RecordingHost {
        events: RefCell<Vec<&'static str>>,
    }

    impl PromptHost for RecordingHost {
        fn suspend(&self) {
            self.events.borrow_mut().push("suspend");
        }
        fn resume(&self) {
            self.events.borrow_mut().push("resume");
        }
    }

    #[test]
    fn brackets_the_call_and_unbrackets_even_when_it_panics() {
        let host = RecordingHost::default();
        assert_eq!(with_prompt_terminal(&host, || "ok"), "ok");
        assert_eq!(*host.events.borrow(), vec!["suspend", "resume"]);

        host.events.borrow_mut().clear();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_prompt_terminal(&host, || -> &'static str { panic!("prompt blew up") })
        }));
        assert!(panicked.is_err());
        // A throwing hand-over that never resumed would leave the user staring
        // at a frozen frame with no keys forwarded.
        assert_eq!(*host.events.borrow(), vec!["suspend", "resume"]);
    }

    #[test]
    fn without_a_host_installed_the_call_still_runs() {
        assert_eq!(with_prompt_terminal(&PassThroughHost, || "ran"), "ran");
    }

    #[test]
    fn the_value_and_the_order_survive_a_nested_hand_over() {
        let host = RecordingHost::default();
        let out = with_prompt_terminal(&host, || with_prompt_terminal(&host, || 21) * 2);
        assert_eq!(out, 42);
        assert_eq!(
            *host.events.borrow(),
            vec!["suspend", "suspend", "resume", "resume"]
        );
    }
}
