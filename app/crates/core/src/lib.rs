//! phantomyard-ai core.
//!
//! PR 1 is a skeleton: it only fixes the seams the rest of the port plugs into
//! (see `app/PLAN.md`). Everything with behaviour lands phase by phase, each
//! module behind golden fixtures taken from the TypeScript implementation.

pub mod provider;

/// Product version, shown by the UI and `phantomyard-ai --version`.
///
/// Release builds stamp `PHANTOMYARD_VERSION` (e.g. `0.1.<run>`) at compile
/// time, the same value app-release.yml hands Tauri for the bundle, so the
/// running app reports the version of the installer it came from. Local and
/// CI builds fall back to the workspace version in `Cargo.toml`. Cargo.toml is
/// deliberately NOT rewritten in CI: that would stale Cargo.lock and break
/// `--locked`.
pub const VERSION: &str = match option_env!("PHANTOMYARD_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

/// Product facts the shell and the UI must agree on. One canonical place.
pub mod product {
    /// Binary, bundle and data-dir name. Hyphenated on purpose (works on every OS).
    pub const BINARY: &str = "phantomyard-ai";
    /// Human-facing product name.
    pub const NAME: &str = "Phantomyard";
    /// Reverse-DNS bundle identifier (macOS / Windows / Linux desktop entry).
    pub const IDENTIFIER: &str = "ai.phantomyard.desktop";
}

/// Snapshot the shell hands to the UI on start-up.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AppInfo {
    pub name: &'static str,
    pub binary: &'static str,
    pub version: &'static str,
}

pub fn app_info() -> AppInfo {
    AppInfo {
        name: product::NAME,
        binary: product::BINARY,
        version: VERSION,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_info_matches_product_constants() {
        let info = app_info();
        assert_eq!(info.binary, "phantomyard-ai");
        assert_eq!(info.name, "Phantomyard");
        assert!(!info.version.is_empty());
    }

    /// Release-stamp regression: app-ci builds with PHANTOMYARD_VERSION set and
    /// EXPECT_APP_VERSION at runtime to the same value; the compiled-in version
    /// must be the stamp, not Cargo.toml's. A no-op when EXPECT_APP_VERSION is unset.
    #[test]
    fn release_stamp_reaches_app_info() {
        match std::env::var("EXPECT_APP_VERSION") {
            Ok(want) => assert_eq!(app_info().version, want),
            Err(_) => assert_eq!(
                VERSION,
                option_env!("PHANTOMYARD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
            ),
        }
    }

    #[test]
    fn app_info_serialises_for_the_ui() {
        let json = serde_json::to_value(app_info()).unwrap();
        assert_eq!(json["binary"], "phantomyard-ai");
        assert!(json["version"].is_string());
    }
}
