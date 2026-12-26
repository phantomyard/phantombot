//! Engine scope (src/lib/engineScope.ts): the per-call context an embedding
//! application runs under.
//!
//! An application that embeds the engine (`src/engine/`) must NOT share the
//! host's `$XDG_CONFIG_HOME`/`$XDG_DATA_HOME`/`$XDG_STATE_HOME`: its personas,
//! memory, vault and turn registry live under the root it chose. TypeScript
//! carries the scope in an `AsyncLocalStorage`; Rust carries it in a
//! thread-local stack, entered with [`run_in_engine_scope`] — the host CLI and
//! daemon never enter one, so every helper here falls through to the exact
//! pre-engine behaviour.
//!
//! Only the XDG base directories, the log sink and the persona whose work is
//! running are scoped (`crate::paths` consults the XDG half). Harness
//! subprocesses receive the scoped roots as `XDG_*` plus the
//! `PHANTOMBOT_ENGINE_SCOPE` marker ([`scoped_child_env`]), and host LOCATION
//! overrides are ignored inside a scope ([`host_location_env`]).

use std::cell::RefCell;
use std::collections::BTreeMap;

/// A log sink receiving every structured log line emitted inside the scope —
/// the same type [`crate::log_sink`] installs process-wide.
pub use crate::log_sink::LogSink;

/// `EngineScope`.
#[derive(Clone, Default)]
pub struct EngineScope {
    /// Replaces `$XDG_CONFIG_HOME` for everything run inside the scope.
    pub config_home: String,
    /// Replaces `$XDG_DATA_HOME`.
    pub data_home: String,
    /// Replaces `$XDG_STATE_HOME`.
    pub state_home: String,
    /// Receives every structured log line emitted inside the scope.
    pub log_sink: Option<LogSink>,
    /// The persona whose work is running, when the engine is acting for one.
    pub persona: Option<String>,
}

impl std::fmt::Debug for EngineScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineScope")
            .field("config_home", &self.config_home)
            .field("data_home", &self.data_home)
            .field("state_home", &self.state_home)
            .field("log_sink", &self.log_sink.is_some())
            .field("persona", &self.persona)
            .finish()
    }
}

thread_local! {
    static SCOPES: RefCell<Vec<EngineScope>> = const { RefCell::new(Vec::new()) };
}

/// `currentEngineScope()` — the active scope, or `None` outside any engine
/// call (CLI/daemon).
pub fn current_engine_scope() -> Option<EngineScope> {
    SCOPES.with(|s| s.borrow().last().cloned())
}

/// `scopedPersona()` — the persona the active scope is acting for.
pub fn scoped_persona() -> Option<String> {
    SCOPES.with(|s| s.borrow().last().and_then(|scope| scope.persona.clone()))
}

/// Child-env marker: set on every subprocess an engine spawns.
pub const ENV_ENGINE_SCOPE: &str = "PHANTOMBOT_ENGINE_SCOPE";

struct ScopeGuard;

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        SCOPES.with(|s| {
            s.borrow_mut().pop();
        });
    }
}

/// `runInEngineScope(scope, fn)`: run `fn` inside `scope`. Nested calls stack
/// and the enclosing scope is restored when `fn` returns or panics.
pub fn run_in_engine_scope<T>(scope: EngineScope, f: impl FnOnce() -> T) -> T {
    SCOPES.with(|s| s.borrow_mut().push(scope));
    let _guard = ScopeGuard;
    f()
}

/// Put this thread inside `scope` for the rest of its life: for a thread a
/// runtime starts, where no call of ours surrounds the work.
pub(crate) fn enter_engine_scope(scope: EngineScope) {
    SCOPES.with(|s| s.borrow_mut().push(scope));
}

/// Carry this thread's scope into the thread that runs `f`:
/// `thread::spawn(inherit_scope(..))`. TypeScript's `AsyncLocalStorage` follows
/// async work by itself; a thread-local does not, and work that lost its scope
/// would read and write the host's own phantombot install.
pub fn inherit_scope<T>(f: impl FnOnce() -> T) -> impl FnOnce() -> T {
    let scope = current_engine_scope();
    move || match scope {
        Some(scope) => run_in_engine_scope(scope, f),
        None => f(),
    }
}

/// The active scope's log sink (`currentEngineScope()?.logSink`).
pub(crate) fn scoped_log_sink() -> Option<LogSink> {
    SCOPES.with(|s| s.borrow().last().and_then(|x| x.log_sink.clone()))
}

/// The active scope's XDG override for `$XDG_CONFIG_HOME`.
pub(crate) fn scoped_config_home() -> Option<String> {
    SCOPES.with(|s| s.borrow().last().map(|x| x.config_home.clone()))
}

/// The active scope's XDG override for `$XDG_DATA_HOME`.
pub(crate) fn scoped_data_home() -> Option<String> {
    SCOPES.with(|s| s.borrow().last().map(|x| x.data_home.clone()))
}

/// The active scope's XDG override for `$XDG_STATE_HOME`.
pub(crate) fn scoped_state_home() -> Option<String> {
    SCOPES.with(|s| s.borrow().last().map(|x| x.state_home.clone()))
}

/// Is an engine scope active on this thread? (`currentEngineScope()` truthy.)
pub fn in_engine_scope() -> bool {
    SCOPES.with(|s| !s.borrow().is_empty())
}

/// `scopedChildEnv()`: the `XDG_*` variables a harness subprocess needs to
/// resolve the same roots as its parent, plus the `PHANTOMBOT_ENGINE_SCOPE`
/// marker. Empty outside a scope, so the daemon's child env is unchanged.
pub fn scoped_child_env() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    SCOPES.with(|s| {
        if let Some(scope) = s.borrow().last() {
            out.insert("XDG_CONFIG_HOME".into(), scope.config_home.clone());
            out.insert("XDG_DATA_HOME".into(), scope.data_home.clone());
            out.insert("XDG_STATE_HOME".into(), scope.state_home.clone());
            out.insert(ENV_ENGINE_SCOPE.into(), "1".into());
        }
    });
    out
}

/// Host-level LOCATION overrides: environment variables that point phantombot
/// at a specific file or directory. Ignored inside an engine scope; tuning
/// variables (timeouts, feature switches) are deliberately NOT listed.
pub const HOST_LOCATION_ENV: [&str; 12] = [
    "PHANTOMBOT_CONFIG",
    "PHANTOMBOT_PERSONAS_DIR",
    "PHANTOMBOT_MEMORY_DB",
    "PHANTOMBOT_DEFAULT_PERSONA",
    "PHANTOMBOT_STATE",
    "PHANTOMBOT_STATE_AUDIT",
    "PHANTOMBOT_TURN_REGISTRY_DIR",
    "PHANTOMBOT_TURN_DIGEST_DIR",
    "PHANTOMBOT_WORKSPACE_LOCK_DIR",
    "PHANTOMBOT_CHATTINESS_STATE",
    "PHANTOMBOT_COOLDOWN_STATE",
    "PHANTOMBOT_REPLY_MODE_STATE",
];

/// `hostLocationEnv(name)`: `process.env[name]` outside a scope, `None` inside
/// one so the location falls through to the scoped XDG root.
pub fn host_location_env(name: &str) -> Option<String> {
    if in_engine_scope() {
        return None;
    }
    std::env::var(name).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(tag: &str) -> EngineScope {
        EngineScope {
            config_home: format!("/{tag}/cfg"),
            data_home: format!("/{tag}/data"),
            state_home: format!("/{tag}/state"),
            log_sink: None,
            persona: None,
        }
    }

    #[test]
    fn outside_a_scope_there_is_none() {
        assert!(current_engine_scope().is_none());
        assert!(scoped_persona().is_none());
        assert!(scoped_child_env().is_empty());
        assert!(!in_engine_scope());
    }

    #[test]
    fn a_scope_is_visible_inside_and_gone_after() {
        let seen = run_in_engine_scope(scope("a"), || {
            (
                current_engine_scope(),
                scoped_persona(),
                scoped_child_env(),
                in_engine_scope(),
            )
        });
        assert_eq!(seen.0.as_ref().unwrap().data_home, "/a/data");
        assert!(seen.1.is_none());
        assert_eq!(
            seen.2.get("XDG_CONFIG_HOME").map(String::as_str),
            Some("/a/cfg")
        );
        assert_eq!(
            seen.2.get("XDG_DATA_HOME").map(String::as_str),
            Some("/a/data")
        );
        assert_eq!(
            seen.2.get("XDG_STATE_HOME").map(String::as_str),
            Some("/a/state")
        );
        assert_eq!(seen.2.get(ENV_ENGINE_SCOPE).map(String::as_str), Some("1"));
        assert_eq!(seen.2.len(), 4);
        assert!(seen.3);
        assert!(current_engine_scope().is_none());
    }

    #[test]
    fn nested_scopes_stack_and_restore() {
        let mut outer = scope("outer");
        outer.persona = Some("omar".into());
        run_in_engine_scope(outer, || {
            assert_eq!(scoped_persona().as_deref(), Some("omar"));
            let mut inner = scope("inner");
            inner.persona = Some("robbie".into());
            run_in_engine_scope(inner, || {
                assert_eq!(scoped_persona().as_deref(), Some("robbie"));
                assert_eq!(scoped_data_home().as_deref(), Some("/inner/data"));
            });
            assert_eq!(scoped_persona().as_deref(), Some("omar"));
            assert_eq!(scoped_data_home().as_deref(), Some("/outer/data"));
        });
        assert!(current_engine_scope().is_none());
    }

    #[test]
    fn a_thread_gets_the_scope_only_when_it_inherits_it() {
        run_in_engine_scope(scope("a"), || {
            assert!(std::thread::spawn(scoped_data_home)
                .join()
                .unwrap()
                .is_none());
            let inherited = std::thread::spawn(inherit_scope(scoped_data_home));
            assert_eq!(inherited.join().unwrap().as_deref(), Some("/a/data"));
        });
        let outside = std::thread::spawn(inherit_scope(in_engine_scope));
        assert!(!outside.join().unwrap());
    }

    #[test]
    fn a_panic_still_unwinds_the_scope() {
        let caught = std::panic::catch_unwind(|| {
            run_in_engine_scope(scope("x"), || {
                panic!("boom");
            });
        });
        assert!(caught.is_err());
        assert!(!in_engine_scope());
    }

    #[test]
    fn host_location_env_is_hidden_inside_a_scope() {
        // Unique env name plus the shared lock: no other test touches either.
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::set_var("PHANTOMBOT_HOST_PROBE_SCOPE", "/host/audit");
        assert_eq!(
            host_location_env("PHANTOMBOT_HOST_PROBE_SCOPE").as_deref(),
            Some("/host/audit")
        );
        run_in_engine_scope(scope("s"), || {
            assert_eq!(host_location_env("PHANTOMBOT_HOST_PROBE_SCOPE"), None);
        });
        assert_eq!(
            host_location_env("PHANTOMBOT_HOST_PROBE_SCOPE").as_deref(),
            Some("/host/audit")
        );
        std::env::remove_var("PHANTOMBOT_HOST_PROBE_SCOPE");
    }

    #[test]
    fn scoped_xdg_accessors_answer_only_inside() {
        assert!(scoped_config_home().is_none());
        assert!(scoped_data_home().is_none());
        assert!(scoped_state_home().is_none());
        run_in_engine_scope(scope("q"), || {
            assert_eq!(scoped_config_home().as_deref(), Some("/q/cfg"));
            assert_eq!(scoped_data_home().as_deref(), Some("/q/data"));
            assert_eq!(scoped_state_home().as_deref(), Some("/q/state"));
        });
    }

    #[test]
    fn host_location_list_has_no_duplicates() {
        let mut sorted = HOST_LOCATION_ENV.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), HOST_LOCATION_ENV.len());
    }
}
