//! The single source of truth for phantombot's version string in Rust (R7).
//!
//! Same placeholder contract as `src/version.ts`: local builds report
//! `0.1.0-dev`; the release workflow replaces that literal with
//! `1.1.<RUN_NUMBER>` before building (see .github/workflows/release.yml).
//! A released binary must not lie about its own version, or `phantombot
//! update` would loop.
pub const VERSION: &str = "0.1.0-dev";
