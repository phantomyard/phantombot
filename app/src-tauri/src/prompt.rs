//! Permission prompts in the app's own design, not a native dialog.
//!
//! The prompt is drawn by api.js inside the page with PhantomChat's own popup
//! classes, so it looks like every other confirmation in the app. The shell
//! asks with a `desktop:prompt` event and waits for `desktop_prompt_answer`.
//!
//! The webview's permission callback is synchronous, so it cannot wait on
//! the page. api.js therefore asks BEFORE calling `getUserMedia` /
//! `getDisplayMedia` (`desktop_permission_preflight`); an Allow leaves a
//! short-lived grant the native callback then consumes. A request that did
//! not come through the pre-flight still gets the native dialog as a
//! fallback, so nothing is ever silently allowed.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// How long an in-app Allow stays good for the native request that follows.
/// WebKit may raise the mic and camera as two requests for one call.
pub const GRANT_WINDOW: Duration = Duration::from_secs(10);
/// An unanswered prompt (page reloaded, window gone) is a Deny.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(120);

/// What the person chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptChoice {
    Allow,
    AlwaysAllow,
    Deny,
}

impl PromptChoice {
    /// The page's answer; anything unrecognised is a Deny.
    pub fn parse(raw: &str) -> Self {
        match raw {
            "allow" => Self::Allow,
            "always" => Self::AlwaysAllow,
            _ => Self::Deny,
        }
    }
}

/// The capture kinds the pre-flight accepts: permission key + prompt text.
pub fn preflight_kind(kind: &str) -> Option<(&'static str, &'static str)> {
    Some(match kind {
        "audio" => ("media", "use your microphone"),
        "video" => ("media", "use your camera"),
        "audio-video" => ("media", "use your camera and microphone"),
        "screen" => ("display-capture", "capture your screen"),
        _ => return None,
    })
}

/// Grants from in-app Allows, waiting for the native request.
#[derive(Default)]
pub struct Grants {
    until: HashMap<String, Instant>,
}

impl Grants {
    pub fn grant(&mut self, permission: &str, now: Instant) {
        self.until.insert(permission.to_owned(), now + GRANT_WINDOW);
    }

    /// True while a grant for `permission` is live. Expired ones are dropped.
    pub fn granted(&mut self, permission: &str, now: Instant) -> bool {
        self.until.retain(|_, until| *until > now);
        self.until.contains_key(permission)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_parse_and_default_to_deny() {
        assert_eq!(PromptChoice::parse("allow"), PromptChoice::Allow);
        assert_eq!(PromptChoice::parse("always"), PromptChoice::AlwaysAllow);
        assert_eq!(PromptChoice::parse("deny"), PromptChoice::Deny);
        assert_eq!(PromptChoice::parse("ALLOW"), PromptChoice::Deny);
        assert_eq!(PromptChoice::parse(""), PromptChoice::Deny);
    }

    #[test]
    fn preflight_only_knows_capture() {
        assert_eq!(
            preflight_kind("audio"),
            Some(("media", "use your microphone"))
        );
        assert_eq!(preflight_kind("screen").unwrap().0, "display-capture");
        assert_eq!(preflight_kind("geolocation"), None);
        assert_eq!(preflight_kind("media"), None);
    }

    #[test]
    fn a_grant_lasts_the_window_then_expires() {
        let t0 = Instant::now();
        let mut grants = Grants::default();
        assert!(!grants.granted("media", t0));
        grants.grant("media", t0);
        assert!(grants.granted("media", t0 + Duration::from_secs(1)));
        assert!(
            grants.granted("media", t0 + Duration::from_secs(1)),
            "two requests in one call"
        );
        assert!(!grants.granted("display-capture", t0));
        assert!(!grants.granted("media", t0 + GRANT_WINDOW));
        assert!(
            !grants.granted("media", t0 + Duration::from_secs(1)),
            "dropped once expired"
        );
    }
}
