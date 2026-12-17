//! Which page origins Tauri's ACL lets call the desktop API.
//!
//! The release capability is `capabilities/pwa.json`: the PWA origin only,
//! written ORIGIN-ONLY. Tauri 2.13 matches a capability's `remote.urls` with
//! `tauri_utils::url::UrlPattern` (the URLPattern spec: an empty path becomes
//! `*`, which spans `/`), so this covers every path, query and hash on that
//! origin. An origin-only pattern also means "every path" under Tauri's glob
//! `UrlScope` (expanded to `<origin>/**`), so it stays right if capability
//! matching ever moves to that matcher; `/*` would not.
//!
//! A debug build may load a local PWA (`PHANTOMYARD_FRONTEND_ORIGIN`). That
//! origin gets the SAME permissions at runtime through `dev_capability`, and
//! only in a debug build: release binaries never grant a localhost origin.

use serde_json::Value;
use url::Url;

use crate::bridge::FRONTEND_ORIGIN;

/// The capability file compiled into the app.
pub const PWA_CAPABILITY: &str = include_str!("../capabilities/pwa.json");
#[cfg_attr(not(debug_assertions), allow(dead_code))]
pub const DEV_CAPABILITY_ID: &str = "pwa-dev-override";

/// The permissions `pwa.json` grants: the debug override copies them, so the
/// two can never drift.
#[cfg_attr(not(debug_assertions), allow(dead_code))]
pub fn pwa_permissions() -> Vec<String> {
    let raw: Value = serde_json::from_str(PWA_CAPABILITY).expect("pwa.json is valid JSON");
    raw["permissions"]
        .as_array()
        .expect("pwa.json lists permissions")
        .iter()
        .map(|p| p.as_str().expect("permission ids are strings").to_owned())
        .collect()
}

/// The remote URL patterns `pwa.json` grants.
#[cfg(test)]
pub fn pwa_remote_urls() -> Vec<String> {
    let raw: Value = serde_json::from_str(PWA_CAPABILITY).expect("pwa.json is valid JSON");
    raw["remote"]["urls"]
        .as_array()
        .expect("pwa.json lists remote urls")
        .iter()
        .map(|p| p.as_str().expect("urls are strings").to_owned())
        .collect()
}

/// The origin-only pattern a debug build adds for its override frontend, or
/// None when no capability is needed (release build, or the real PWA).
#[cfg_attr(not(debug_assertions), allow(dead_code))]
pub fn dev_capability_origin(debug: bool, frontend: &Url) -> Option<String> {
    if !debug {
        return None;
    }
    let real = Url::parse(FRONTEND_ORIGIN).expect("valid frontend origin");
    if frontend.origin() == real.origin() {
        return None;
    }
    // Origin-only: Tauri expands it to every path on that origin.
    Some(frontend.origin().ascii_serialization())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::frontend_url;
    use std::str::FromStr;
    // Tauri's own matcher, so these tests break if its semantics change.
    use tauri::utils::url::UrlPattern;

    fn allowed(patterns: &[String], url: &str) -> bool {
        let url = Url::parse(url).unwrap();
        patterns
            .iter()
            .any(|p| UrlPattern::from_str(p).unwrap().test(&url))
    }

    #[test]
    fn pwa_capability_covers_every_path_on_the_pwa_origin_only() {
        let urls = pwa_remote_urls();
        for ok in [
            "https://chat.phantomyard.ai/",
            "https://chat.phantomyard.ai/index.html",
            "https://chat.phantomyard.ai/im/123",
            "https://chat.phantomyard.ai/a/b/c?x=1/2#/im/5",
        ] {
            assert!(allowed(&urls, ok), "should allow {ok}");
        }
        for bad in [
            "http://chat.phantomyard.ai/",
            "https://chat.phantomyard.ai.evil.com/",
            "https://evil.com/https://chat.phantomyard.ai/",
            "https://chat.phantomyard.ai:8443/",
            "https://chat.phantomyard.ai@evil.com/",
            "http://localhost:8080/",
        ] {
            assert!(!allowed(&urls, bad), "should deny {bad}");
        }
    }

    #[test]
    fn capability_urls_use_the_urlpattern_matcher_not_the_glob() {
        // What the ACL really does: `/*` spans `/` here, and so does the
        // origin-only form we ship (pins the reading in this module's docs).
        let star = vec!["https://chat.phantomyard.ai/*".to_owned()];
        assert!(allowed(&star, "https://chat.phantomyard.ai/im/123"));
        // The glob matcher (UrlScope) would have stopped `/*` at the first
        // `/`; origin-only covers nested paths under both.
        use tauri::utils::url::UrlScope;
        let nested = Url::parse("https://chat.phantomyard.ai/im/123").unwrap();
        assert!(!UrlScope::from_str("https://chat.phantomyard.ai/*")
            .unwrap()
            .test(&nested));
        assert!(UrlScope::from_str(FRONTEND_ORIGIN).unwrap().test(&nested));
    }

    #[test]
    fn debug_override_gets_its_own_origin_and_release_gets_nothing() {
        let local = frontend_url(true, Some("http://localhost:8080"));
        let pattern = dev_capability_origin(true, &local).expect("debug override capability");
        let p = [pattern];
        assert!(allowed(&p, "http://localhost:8080/"));
        assert!(allowed(&p, "http://localhost:8080/im/1"));
        assert!(!allowed(&p, "http://localhost:8081/"));
        assert!(!allowed(&p, "https://localhost:8080/"));
        assert!(!allowed(&p, "http://localhost.evil.com:8080/"));

        // A release build never adds one, whatever the env says.
        let release = frontend_url(false, Some("http://localhost:8080"));
        assert_eq!(dev_capability_origin(false, &release), None);
        assert_eq!(dev_capability_origin(false, &local), None);
        // A debug build on the real PWA needs nothing beyond pwa.json.
        assert_eq!(dev_capability_origin(true, &frontend_url(true, None)), None);
    }

    #[test]
    fn debug_override_copies_the_pwa_permissions() {
        let perms = pwa_permissions();
        assert!(perms.iter().any(|p| p == "allow-desktop-api"));
        assert!(perms.iter().any(|p| p == "core:event:allow-listen"));
    }
}
