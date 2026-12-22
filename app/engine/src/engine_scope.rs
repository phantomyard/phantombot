//! Engine scope — the per-call context an embedding application runs under
//! (src/lib/engineScope.ts, R6).
//!
//! The daemon and the CLI never enter a scope, so every helper here falls
//! through to the exact pre-engine behaviour. Inside a scope the XDG base
//! directories, the persona whose work is running and the child-env marker
//! (`PHANTOMBOT_ENGINE_SCOPE=1`) are the embedding application's roots rather
//! than the host's. Rust has no `AsyncLocalStorage`: the equivalent seam here
//! is a thread-local stack — an async engine call enters the scope on the
//! thread that drives it (there is no `bind_to_scope` until an async engine
//! root needs one).

use std::cell::RefCell;
use std::collections::BTreeMap;

/// The scope an embedding application runs an engine call in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineScope {
    /// Replaces `$XDG_CONFIG_HOME` inside the scope.
    pub config_home: String,
    /// Replaces `$XDG_DATA_HOME` inside the scope.
    pub data_home: String,
    /// Replaces `$XDG_STATE_HOME` inside the scope.
    pub state_home: String,
    /// The persona whose work is running, when the engine acts for one.
    pub persona: Option<String>,
}

/// Child-env marker: set on every subprocess an engine spawns.
pub const ENV_ENGINE_SCOPE: &str = "PHANTOMBOT_ENGINE_SCOPE";

/// Host-level LOCATION overrides: env vars that point phantombot at a
/// specific host file or directory. Never honoured inside a scope.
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

thread_local! {
    static SCOPES: RefCell<Vec<EngineScope>> = const { RefCell::new(Vec::new()) };
}

struct PopOnDrop;

impl Drop for PopOnDrop {
    fn drop(&mut self) {
        SCOPES.with(|s| {
            s.borrow_mut().pop();
        });
    }
}

/// `currentEngineScope(): EngineScope | undefined`.
pub fn current_engine_scope() -> Option<EngineScope> {
    SCOPES.with(|s| s.borrow().last().cloned())
}

/// `scopedPersona(): string | undefined`.
pub fn scoped_persona() -> Option<String> {
    current_engine_scope().and_then(|s| s.persona)
}

/// `runInEngineScope(scope, fn)`: run `f` inside `scope`. Nests; the previous
/// scope is restored when `f` returns or unwinds.
pub fn run_in_engine_scope<T>(scope: EngineScope, f: impl FnOnce() -> T) -> T {
    SCOPES.with(|s| s.borrow_mut().push(scope));
    let _guard = PopOnDrop;
    f()
}

/// `scopedChildEnv()`: the `XDG_*` variables a harness subprocess needs to
/// resolve the same roots as its parent, plus the scope marker. Empty outside
/// a scope, so the daemon's child env is byte-identical to before.
pub fn scoped_child_env() -> BTreeMap<String, String> {
    let Some(scope) = current_engine_scope() else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    out.insert("XDG_CONFIG_HOME".into(), scope.config_home);
    out.insert("XDG_DATA_HOME".into(), scope.data_home);
    out.insert("XDG_STATE_HOME".into(), scope.state_home);
    out.insert(ENV_ENGINE_SCOPE.into(), "1".into());
    out
}

/// `hostLocationEnv(name)`: `process.env[name]` outside a scope; absent
/// inside one, so the location falls through to the scoped XDG root.
pub fn host_location_env(name: &str) -> Option<String> {
    if current_engine_scope().is_some() {
        return None;
    }
    std::env::var(name).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(persona: Option<&str>) -> EngineScope {
        EngineScope {
            config_home: "/r/cfg".into(),
            data_home: "/r/data".into(),
            state_home: "/r/state".into(),
            persona: persona.map(str::to_string),
        }
    }

    #[test]
    fn outside_a_scope_nothing_is_scoped() {
        assert!(current_engine_scope().is_none());
        assert!(scoped_child_env().is_empty());
        assert!(scoped_persona().is_none());
    }

    #[test]
    fn inside_a_scope_child_env_carries_roots_and_marker() {
        let out = run_in_engine_scope(scope(Some("omar")), || {
            assert_eq!(scoped_persona().as_deref(), Some("omar"));
            let env = scoped_child_env();
            assert_eq!(
                env.get("XDG_CONFIG_HOME").map(String::as_str),
                Some("/r/cfg")
            );
            assert_eq!(
                env.get("XDG_DATA_HOME").map(String::as_str),
                Some("/r/data")
            );
            assert_eq!(
                env.get("XDG_STATE_HOME").map(String::as_str),
                Some("/r/state")
            );
            assert_eq!(env.get(ENV_ENGINE_SCOPE).map(String::as_str), Some("1"));
            env
        });
        assert_eq!(out.len(), 4);
        // Leaving the scope clears it again.
        assert!(current_engine_scope().is_none());
    }

    #[test]
    fn nested_scopes_restore_the_outer_one() {
        let inner = run_in_engine_scope(scope(Some("outer")), || {
            run_in_engine_scope(scope(Some("inner")), scoped_persona)
        });
        assert_eq!(inner.as_deref(), Some("inner"));
        assert!(current_engine_scope().is_none());
    }

    #[test]
    fn host_location_env_is_suppressed_inside_a_scope() {
        let name = "PHANTOMBOT_STATE";
        // SAFETY: this test is the only one touching this variable.
        unsafe { std::env::set_var(name, "/host/state") };
        assert_eq!(host_location_env(name).as_deref(), Some("/host/state"));
        let inside = run_in_engine_scope(scope(None), || host_location_env(name));
        assert!(inside.is_none());
        unsafe { std::env::remove_var(name) };
    }

    #[test]
    fn host_location_env_lists_the_documented_names() {
        assert!(HOST_LOCATION_ENV.contains(&"PHANTOMBOT_CONFIG"));
        assert!(HOST_LOCATION_ENV.contains(&"PHANTOMBOT_REPLY_MODE_STATE"));
        assert_eq!(HOST_LOCATION_ENV.len(), 12);
    }
}
