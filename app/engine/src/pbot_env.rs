//! Dependency-free constants for the `pbot_*` tools (issue #820) —
//! `src/pbot/env.ts`.
//!
//! Kept apart from the catalog so harnesses and the native engine can
//! name them without importing every CLI action module.

/// Set to `"1"` by a harness on a spawn that hosts the `pbot_*` tools.
/// Runtime-owned.
pub const ENV_PBOT_TOOLS: &str = "PHANTOMBOT_PBOT_TOOLS";

/// The discovery tool every harness starts with.
pub const PBOT_TOOLS_NAME: &str = "pbot_tools";

/// `pbotToolsEnabled(process.env)`: this process hosts the `pbot_*` tools.
/// Never in a sandboxed turn; `var_os` so a session that is not UTF-8 still
/// counts as present.
pub fn pbot_tools_enabled_process() -> bool {
    std::env::var(ENV_PBOT_TOOLS).ok().as_deref() == Some("1")
        && std::env::var_os(crate::sandbox::session::ENV_SECURITY_SESSION).is_none()
}
