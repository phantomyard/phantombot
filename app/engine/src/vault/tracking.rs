//! Provenance of the vault secrets THIS process injected into the
//! environment (`src/lib/vaultEnvTracking.ts`).
//!
//! The registry answers one question, asked wherever code resolves a secret
//! for a persona that may not be the one loaded at startup: did this value
//! come from a vault, and if so, WHOSE? An ambient key (shell export, systemd
//! `Environment=`) is host-wide and safe to fall back to. A vault-injected
//! key belongs to exactly one persona and must never stand in for another's.
//!
//! `vault.ts` owns the writes (`noteVaultInjection` / `forgetVaultInjection` /
//! `noteVaultLoadedPersonaDir`); everyone else only reads. The process-wide
//! registry lives behind one mutex here, and [`track_vault_key`] /
//! [`forget_vault_key`] are the in-place mutations TypeScript performs
//! directly on the live Set.

use std::collections::BTreeSet;
use std::sync::{Mutex, OnceLock};

#[derive(Default)]
struct State {
    /// Env keys THIS process injected from a vault. Mirrors envBootstrap's
    /// `_moduleTracked`: it lets a later reload for a DIFFERENT persona
    /// reconcile — updating a key to the new persona's value, or removing it
    /// if the new persona doesn't have it — without ever touching a key that
    /// was already in the environment at boot.
    vault_tracked: BTreeSet<String>,
    /// The persona dir whose vault we last successfully injected.
    vault_loaded_persona_dir: Option<String>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

fn lock() -> std::sync::MutexGuard<'static, State> {
    state().lock().unwrap_or_else(|e| e.into_inner())
}

/// Record which persona's vault was last injected into the environment; pass
/// `None` when a failed open has just stripped the injected keys.
pub fn note_vault_loaded_persona_dir(persona_dir_path: Option<&str>) {
    lock().vault_loaded_persona_dir = persona_dir_path.map(str::to_string);
}

/// The live tracking set, copied out. `loadVaultIntoEnv` mutates the shared
/// set in place as it reconciles (`track_vault_key` / `forget_vault_key`), and
/// a test can substitute an isolated set via [`is_vault_injected_env_key_in`]
/// without touching the process-wide registry.
pub fn vault_tracked_keys() -> BTreeSet<String> {
    lock().vault_tracked.clone()
}

/// `vault.ts` `noteVaultInjection`: mark `name` as injected from a vault by
/// this process.
pub fn track_vault_key(name: &str) {
    lock().vault_tracked.insert(name.to_string());
}

/// `vault.ts` `forgetVaultInjection`: the process no longer owns `name`.
pub fn forget_vault_key(name: &str) {
    lock().vault_tracked.remove(name);
}

/// True when `name` was injected into the environment from a VAULT by this
/// process (rather than inherited from the shell / a systemd `Environment=`).
pub fn is_vault_injected_env_key(name: &str) -> bool {
    lock().vault_tracked.contains(name)
}

/// [`is_vault_injected_env_key`] against an explicit tracking set.
pub fn is_vault_injected_env_key_in(name: &str, tracked: &BTreeSet<String>) -> bool {
    tracked.contains(name)
}

/// True when `persona_dir_path` is the persona whose vault this process last
/// injected into the environment.
///
/// Lets a resolver tell the two cases a vault-injected key can be in apart.
/// If the key belongs to a DIFFERENT persona it must never stand in; if it
/// belongs to THIS persona it is that persona's own secret, still in the
/// environment because `loadVaultIntoEnv` deliberately leaves injected keys
/// in place when the same persona's vault fails to open transiently.
pub fn is_vault_loaded_persona_dir(persona_dir_path: &str) -> bool {
    lock().vault_loaded_persona_dir.as_deref() == Some(persona_dir_path)
}

/// For tests: reset the module-scope vault env tracking.
pub fn reset_vault_tracking_for_testing() {
    let mut st = lock();
    st.vault_tracked.clear();
    st.vault_loaded_persona_dir = None;
}

/// The provenance registry is process-wide: every test that drives it (here,
/// and a launch test in `bootstrap`) serializes on this one lock.
#[cfg(test)]
static TEST_SERIAL: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) fn lock_for_testing() -> std::sync::MutexGuard<'static, ()> {
    TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        lock_for_testing()
    }

    #[test]
    fn tracked_keys_record_what_this_process_injected() {
        let _g = serial();
        reset_vault_tracking_for_testing();
        assert!(!is_vault_injected_env_key("OMARREEVES_GITHUB_TOKEN"));

        track_vault_key("OMARREEVES_GITHUB_TOKEN");
        track_vault_key("HA_TOKEN");
        assert!(is_vault_injected_env_key("OMARREEVES_GITHUB_TOKEN"));
        assert_eq!(
            vault_tracked_keys(),
            BTreeSet::from([
                "HA_TOKEN".to_string(),
                "OMARREEVES_GITHUB_TOKEN".to_string()
            ])
        );

        forget_vault_key("HA_TOKEN");
        assert!(!is_vault_injected_env_key("HA_TOKEN"));
        assert!(is_vault_injected_env_key("OMARREEVES_GITHUB_TOKEN"));

        // Tracking the same key twice is idempotent; forgetting an absent one
        // is a no-op.
        track_vault_key("OMARREEVES_GITHUB_TOKEN");
        forget_vault_key("NEVER_TRACKED");
        assert_eq!(vault_tracked_keys().len(), 1);
        reset_vault_tracking_for_testing();
    }

    #[test]
    fn an_isolated_set_answers_for_itself_only() {
        let _g = serial();
        reset_vault_tracking_for_testing();
        track_vault_key("VAULT_ONLY_KEY");
        let isolated = BTreeSet::from(["OTHER".to_string()]);
        assert!(is_vault_injected_env_key("VAULT_ONLY_KEY"));
        assert!(!is_vault_injected_env_key_in("VAULT_ONLY_KEY", &isolated));
        assert!(is_vault_injected_env_key_in("OTHER", &isolated));
        reset_vault_tracking_for_testing();
    }

    #[test]
    fn loaded_persona_dir_is_compared_verbatim_and_can_be_cleared() {
        let _g = serial();
        reset_vault_tracking_for_testing();
        assert!(!is_vault_loaded_persona_dir(""));

        note_vault_loaded_persona_dir(Some("/data/personas/omar"));
        assert!(is_vault_loaded_persona_dir("/data/personas/omar"));
        assert!(!is_vault_loaded_persona_dir("/data/personas/omar/"));
        assert!(!is_vault_loaded_persona_dir("/data/personas/lena"));

        // A failed open strips the injected keys and passes `undefined`.
        note_vault_loaded_persona_dir(None);
        assert!(!is_vault_loaded_persona_dir("/data/personas/omar"));
        assert!(!is_vault_loaded_persona_dir(""));
        reset_vault_tracking_for_testing();
    }
}
