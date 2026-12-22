//! Dependency-free constants for the `pbot_*` tools (issue #820) —
//! `src/pbot/env.ts`.
//!
//! Kept apart from the catalog so harnesses and the embedded-pi bootstrap can
//! name them without importing every CLI action module.

/// Set to `"1"` by a harness on a spawn that hosts the `pbot_*` tools.
/// Runtime-owned.
pub const ENV_PBOT_TOOLS: &str = "PHANTOMBOT_PBOT_TOOLS";

/// The discovery tool every harness starts with.
pub const PBOT_TOOLS_NAME: &str = "pbot_tools";
