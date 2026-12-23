//! The per-spawn persona environment every harness child gets
//! (src/lib/envBootstrap.ts: `NON_INTERACTIVE_ENV`, `withPersonaEnv`).
//!
//! Non-interactive defaults let tool subshells (git, apt, test runners) one-shot
//! instead of stalling on prompts. Caller-provided env wins over the defaults,
//! while the turn-context vars (persona/conversation/turn/scratch/trusted) are
//! runtime-owned and always overwrite whatever the base carried.
//!
//! The base is the persona's own, with its vault applied
//! ([`crate::vault::spawn_env`]).

use std::collections::BTreeMap;

use crate::engine_scope::{in_engine_scope, scoped_child_env, HOST_LOCATION_ENV};
use crate::turn::harness::HarnessRequest;

/// Set to "1" in a harness turn's env only when that turn is trusted.
pub const TRUSTED_ENV_VAR: &str = "PHANTOMBOT_TRUSTED";

/// The runtime-owned scratch dir of this turn.
pub const SCRATCH_ENV_VAR: &str = "PHANTOMBOT_SCRATCH";

/// The `PHANTOMBOT_SECURITY_SESSION` JSON for a bounded (sandboxed) turn.
pub const ENV_SECURITY_SESSION: &str = "PHANTOMBOT_SECURITY_SESSION";

/// Non-interactive defaults for tool subshells.
pub const NON_INTERACTIVE_ENV: [(&str, &str); 3] = [
    ("CI", "true"),
    ("DEBIAN_FRONTEND", "noninteractive"),
    ("GIT_TERMINAL_PROMPT", "0"),
];

/// The daemon's own environment as a string map (non-UTF-8 entries skipped,
/// as JS `process.env` stringifies).
pub fn process_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// [`with_persona_env`] for the turn `req` describes.
pub fn turn_env(base: &BTreeMap<String, String>, req: &HarnessRequest) -> BTreeMap<String, String> {
    let scratch = req.scratch_dir.as_ref().map(|p| p.to_string_lossy());
    with_persona_env(
        base,
        req.persona.as_deref(),
        req.conversation.as_deref(),
        req.turn_id.as_deref(),
        scratch.as_deref(),
        req.trusted,
    )
}

/// `withPersonaEnv`: a fresh map carrying the non-interactive defaults, the
/// base env, and this turn's runtime-owned context.
///
/// JS truthiness: empty strings are absent, so they neither set nor (for
/// scratch/trusted) leak through from an inherited value.
pub fn with_persona_env(
    base: &BTreeMap<String, String>,
    persona: Option<&str>,
    conversation: Option<&str>,
    turn_id: Option<&str>,
    scratch_dir: Option<&str>,
    trusted: bool,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in NON_INTERACTIVE_ENV {
        env.insert(k.to_string(), v.to_string());
    }
    for (k, v) in base {
        env.insert(k.clone(), v.clone());
    }
    // An engine scope's child resolves the application's roots, never the
    // host's.
    env.extend(scoped_child_env());
    if in_engine_scope() {
        for name in HOST_LOCATION_ENV {
            env.remove(name);
        }
    }
    // Runtime-owned: an inherited value must never stand in for this turn.
    env.remove(SCRATCH_ENV_VAR);
    env.remove(TRUSTED_ENV_VAR);
    if let Some(p) = persona.filter(|s| !s.is_empty()) {
        env.insert("PHANTOMBOT_PERSONA".into(), p.to_string());
    }
    if let Some(c) = conversation.filter(|s| !s.is_empty()) {
        env.insert("PHANTOMBOT_CONVERSATION".into(), c.to_string());
    }
    if let Some(t) = turn_id.filter(|s| !s.is_empty()) {
        env.insert("PHANTOMBOT_TURN_ID".into(), t.to_string());
    }
    if let Some(s) = scratch_dir.filter(|s| !s.is_empty()) {
        env.insert(SCRATCH_ENV_VAR.into(), s.to_string());
    }
    if trusted {
        env.insert(TRUSTED_ENV_VAR.into(), "1".into());
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn defaults_apply_and_base_overrides_them() {
        let base = map(&[("PATH", "/bin"), ("CI", "0")]);
        let env = with_persona_env(&base, None, None, None, None, false);
        assert_eq!(env.get("CI").map(String::as_str), Some("0"));
        assert_eq!(
            env.get("DEBIAN_FRONTEND").map(String::as_str),
            Some("noninteractive")
        );
        assert_eq!(
            env.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
        assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
    }

    #[test]
    fn turn_context_overrides_base_and_clears_absent_scratch_trusted() {
        let base = map(&[
            ("PHANTOMBOT_PERSONA", "kai"),
            ("PHANTOMBOT_SCRATCH", "/stale"),
            ("PHANTOMBOT_TRUSTED", "1"),
        ]);
        let env = with_persona_env(&base, Some("omar"), Some("c1"), Some("t9"), None, false);
        assert_eq!(
            env.get("PHANTOMBOT_PERSONA").map(String::as_str),
            Some("omar")
        );
        assert_eq!(
            env.get("PHANTOMBOT_CONVERSATION").map(String::as_str),
            Some("c1")
        );
        assert_eq!(
            env.get("PHANTOMBOT_TURN_ID").map(String::as_str),
            Some("t9")
        );
        assert!(!env.contains_key("PHANTOMBOT_SCRATCH"));
        assert!(!env.contains_key("PHANTOMBOT_TRUSTED"));
    }

    #[test]
    fn an_engine_scope_hands_down_its_own_roots() {
        use crate::engine_scope::{run_in_engine_scope, EngineScope};
        let base = map(&[
            ("XDG_DATA_HOME", "/host"),
            ("PHANTOMBOT_CONFIG", "/host/c.toml"),
        ]);
        let scope = EngineScope {
            data_home: "/app/data".into(),
            ..EngineScope::default()
        };
        let env = run_in_engine_scope(scope, || {
            with_persona_env(&base, None, None, None, None, false)
        });
        assert_eq!(env["XDG_DATA_HOME"], "/app/data");
        assert_eq!(env["PHANTOMBOT_ENGINE_SCOPE"], "1");
        assert!(!env.contains_key("PHANTOMBOT_CONFIG"));
    }

    #[test]
    fn trusted_and_scratch_set_only_when_present_and_truthy() {
        let env = with_persona_env(
            &BTreeMap::new(),
            Some(""),
            Some(""),
            Some(""),
            Some("/s"),
            true,
        );
        assert_eq!(env.get(SCRATCH_ENV_VAR).map(String::as_str), Some("/s"));
        assert_eq!(env.get(TRUSTED_ENV_VAR).map(String::as_str), Some("1"));
        assert!(!env.contains_key("PHANTOMBOT_PERSONA"));
        assert!(!env.contains_key("PHANTOMBOT_CONVERSATION"));
        assert!(!env.contains_key("PHANTOMBOT_TURN_ID"));
    }
}
