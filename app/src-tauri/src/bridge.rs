//! Page-facing helpers that need no Tauri types: who may call the bridge,
//! which links may leave the app, and what a desktop API returns when the
//! sidecar cannot answer.

use serde_json::{json, Value};
use url::Url;

/// The only page the app loads and the only origin the bridge answers.
pub const FRONTEND_ORIGIN: &str = "https://chat.phantomyard.ai";

/// The frontend to load. A release build always uses the real site; a debug
/// build may point at a local PWA dev server for testing.
pub fn frontend_url(debug: bool, override_origin: Option<&str>) -> Url {
    if debug {
        if let Some(url) = override_origin.and_then(|o| Url::parse(o).ok()) {
            if matches!(url.scheme(), "http" | "https") && url.host().is_some() {
                return url;
            }
        }
    }
    Url::parse(FRONTEND_ORIGIN).expect("valid frontend origin")
}

/// Only the app's own page may call the bridge (same rule as the Electron
/// app's isAllowedCaller): same scheme, host and port as the frontend.
pub fn is_app_url(url: &Url, frontend: &Url) -> bool {
    url.origin() == frontend.origin()
}

/// A link the page may hand to the OS browser: well-formed https only.
pub fn external_link(url: &str) -> Option<Url> {
    let parsed = Url::parse(url).ok()?;
    (parsed.scheme() == "https" && parsed.host_str().is_some_and(|h| !h.is_empty()))
        .then_some(parsed)
}

/// Electron's `process.platform` names, which the PWA expects.
pub fn node_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(windows) {
        "win32"
    } else {
        "linux"
    }
}

/// What each desktop API returned in Electron when it could not run (caller
/// refused, or here: the sidecar is down). The PWA handles these shapes.
pub fn desktop_fallback(method: &str, message: &str) -> Value {
    match method {
        "desktop.decisionModel.get" | "desktop.embeddings.get" => Value::Null,
        "desktop.decisionModel.check" | "desktop.embeddings.check" => {
            json!({"ok": false, "error": message})
        }
        "desktop.decisionModel.save" | "desktop.embeddings.save" => {
            json!({"ok": false, "error": message, "state": null})
        }
        "desktop.embeddings.providers"
        | "desktop.localTools.enabled"
        | "desktop.localTools.message" => json!([]),
        "desktop.voiceModels" => {
            json!({"ok": false, "error": {"code": "unavailable", "message": message}})
        }
        "desktop.localTools.setOwner" => json!({"enabled": [], "capability": null}),
        "desktop.localTools.set" => json!({"enabled": false, "notify": null}),
        _ => json!({"ok": false, "error": {"code": "failed", "message": message}}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_app_origin_may_call() {
        let f = frontend_url(false, None);
        assert!(is_app_url(
            &Url::parse("https://chat.phantomyard.ai/index.html#/im").unwrap(),
            &f
        ));
        for bad in [
            "http://chat.phantomyard.ai/",
            "https://chat.phantomyard.ai.evil.com/",
            "https://evil.com/?https://chat.phantomyard.ai",
            "https://chat.phantomyard.ai:8443/",
            "tauri://localhost/",
        ] {
            assert!(!is_app_url(&Url::parse(bad).unwrap(), &f), "{bad}");
        }
    }

    #[test]
    fn a_release_build_ignores_the_frontend_override() {
        assert_eq!(
            frontend_url(false, Some("http://localhost:8080")).as_str(),
            "https://chat.phantomyard.ai/"
        );
        assert_eq!(
            frontend_url(true, Some("http://localhost:8080")).as_str(),
            "http://localhost:8080/"
        );
        assert_eq!(
            frontend_url(true, Some("file:///etc/passwd")).as_str(),
            "https://chat.phantomyard.ai/"
        );
        assert_eq!(
            frontend_url(true, Some("not a url")).as_str(),
            "https://chat.phantomyard.ai/"
        );
    }

    #[test]
    fn only_https_links_leave_the_app() {
        assert!(external_link("https://phantomyard.ai/docs").is_some());
        for bad in [
            "http://phantomyard.ai",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://",
            "nope",
        ] {
            assert!(external_link(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn fallbacks_match_the_electron_shapes() {
        assert_eq!(
            desktop_fallback("desktop.decisionModel.get", "x"),
            Value::Null
        );
        assert_eq!(
            desktop_fallback("desktop.embeddings.save", "x")["state"],
            Value::Null
        );
        assert_eq!(
            desktop_fallback("desktop.localTools.message", "x"),
            json!([])
        );
        assert_eq!(
            desktop_fallback("desktop.localPersonas.list", "x")["error"]["code"],
            json!("failed")
        );
        assert_eq!(
            desktop_fallback("desktop.voiceModels", "x")["error"]["code"],
            json!("unavailable")
        );
    }
}
