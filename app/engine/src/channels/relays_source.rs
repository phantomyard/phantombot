//! Canonical PhantomChat relay source
//! (`src/channels/phantomchat/relaysSource.ts`, R5).
//!
//! The relay set is maintained in ONE place: a static `relays.json` served by
//! the PhantomChat PWA (`https://chat.phantomyard.ai/relays.json`). The PWA
//! reads it at startup and phantombot fetches the SAME URL on startup — so
//! neither side carries a duplicate, drifting copy of the list.
//!
//! phantombot's fallback chain is: fetched canonical → the relays already
//! cached in the persona's `phantomchat.json` → the hardcoded seed
//! (`DEFAULT_PHANTOMCHAT_RELAYS`). The fetch result is cached back into each
//! persona's `phantomchat.json` so a later offline start still uses the most
//! recent known-good set.
//!
//! The URL is overridable with `PHANTOMCHAT_RELAYS_URL` (e.g. to point at a
//! staging PWA, or a self-hosted mirror).
//!
//! Wire shape: `{ "relays": ["wss://…", …] }`.

use serde_json::{json, Value};
use std::time::Duration;

use crate::js;
use crate::log;

/// Where the canonical relay list is served. Overridable via env.
pub const PHANTOMCHAT_RELAYS_URL_DEFAULT: &str = "https://chat.phantomyard.ai/relays.json";

/// The fetch budget when the caller does not pass one (`timeoutMs = 5000`).
pub const RELAYS_FETCH_TIMEOUT_MS: u64 = 5000;

/// The GET seam: tests drive the parsing/fallback without a network.
pub trait RelaysFetcher {
    /// GET `url` with `timeout_ms`. `Ok((status, body))` for any HTTP response;
    /// `Err(message)` for a failure before a response (timeout, DNS, TLS, …).
    fn get(&mut self, url: &str, timeout_ms: u64) -> Result<(u16, String), String>;
}

/// The real fetch: one HTTPS GET with a rustls provider, `timeout_ms` budget.
pub struct ReqwestRelaysFetcher;

impl RelaysFetcher for ReqwestRelaysFetcher {
    fn get(&mut self, url: &str, timeout_ms: u64) -> Result<(u16, String), String> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_millis(timeout_ms))
                .build()
                .map_err(|e| e.to_string())?;
            let res = client.get(url).send().await.map_err(|e| {
                if e.is_timeout() {
                    format!("timed out after {timeout_ms}ms")
                } else {
                    e.to_string()
                }
            })?;
            let status = res.status().as_u16();
            let body = res.text().await.map_err(|e| e.to_string())?;
            Ok((status, body))
        })
    }
}

/// `PHANTOMCHAT_RELAYS_URL?.trim() || default`.
pub fn phantomchat_relays_url() -> String {
    js::env_trimmed("PHANTOMCHAT_RELAYS_URL")
        .unwrap_or_else(|| PHANTOMCHAT_RELAYS_URL_DEFAULT.to_string())
}

/// `validRelays(v)`: keep only string entries that start with `wss://` or
/// `ws://` (checked BEFORE any trim, like the TypeScript), in order.
pub fn valid_relays(v: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = v else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            Value::String(u) if u.starts_with("wss://") || u.starts_with("ws://") => {
                Some(u.clone())
            }
            _ => None,
        })
        .collect()
}

/// Parse a fetched `relays.json` body into its relay list (`None` when no
/// valid entry). A malformed body is a parse failure, logged like a network
/// failure.
fn parse_relays_json(body: &str) -> Option<Vec<String>> {
    let data: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => {
            log::debug(
                "phantomchat: relays.json fetch failed",
                &[("error", json!(e.to_string()))],
            );
            return None;
        }
    };
    let relays = valid_relays(data.get("relays"));
    if relays.is_empty() {
        log::debug("phantomchat: relays.json had no valid wss entries", &[]);
        return None;
    }
    Some(relays)
}

/// Fetch the canonical relay list from `url`. Returns the relay URLs on
/// success, or `None` on ANY failure (network error, non-200, malformed body,
/// empty-after-validation) so the caller falls back to the cached/seed relays.
/// Never panics; no error escapes.
pub fn fetch_canonical_relays_with(
    fetcher: &mut dyn RelaysFetcher,
    url: &str,
    timeout_ms: u64,
) -> Option<Vec<String>> {
    match fetcher.get(url, timeout_ms) {
        Ok((status, body)) => {
            if !(200..300).contains(&status) {
                log::debug(
                    "phantomchat: relays.json fetch non-ok",
                    &[("status", json!(status))],
                );
                return None;
            }
            parse_relays_json(&body)
        }
        Err(e) => {
            log::debug(
                "phantomchat: relays.json fetch failed",
                &[("error", json!(e))],
            );
            None
        }
    }
}

/// [`fetch_canonical_relays_with`] against the live network, with the
/// TypeScript defaults (`PHANTOMCHAT_RELAYS_URL`, 5000 ms).
pub fn fetch_canonical_relays() -> Option<Vec<String>> {
    let url = phantomchat_relays_url();
    fetch_canonical_relays_with(&mut ReqwestRelaysFetcher, &url, RELAYS_FETCH_TIMEOUT_MS)
}

/// True when two relay lists are the same set in the same order.
pub fn same_relays(a: &[String], b: &[String]) -> bool {
    a == b
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubFetcher {
        outcome: Result<(u16, String), String>,
        calls: Vec<(String, u64)>,
    }

    impl StubFetcher {
        fn response(status: u16, body: &str) -> Self {
            Self {
                outcome: Ok((status, body.to_string())),
                calls: Vec::new(),
            }
        }
        fn failure(message: &str) -> Self {
            Self {
                outcome: Err(message.to_string()),
                calls: Vec::new(),
            }
        }
    }

    impl RelaysFetcher for StubFetcher {
        fn get(&mut self, url: &str, timeout_ms: u64) -> Result<(u16, String), String> {
            self.calls.push((url.to_string(), timeout_ms));
            self.outcome.clone()
        }
    }

    #[test]
    fn parses_a_valid_relays_json_into_a_wss_list() {
        let mut f =
            StubFetcher::response(200, r#"{"relays":["wss://a.example","wss://b.example"]}"#);
        assert_eq!(
            fetch_canonical_relays_with(&mut f, "https://x/relays.json", 5000),
            Some(vec![
                "wss://a.example".to_string(),
                "wss://b.example".to_string()
            ])
        );
        assert_eq!(f.calls, vec![("https://x/relays.json".to_string(), 5000)]);
    }

    #[test]
    fn filters_out_non_ws_and_non_string_entries() {
        let mut f = StubFetcher::response(200, r#"{"relays":["wss://ok","http://bad",42,null]}"#);
        assert_eq!(
            fetch_canonical_relays_with(&mut f, "https://x/relays.json", 5000),
            Some(vec!["wss://ok".to_string()])
        );
    }

    #[test]
    fn keeps_ws_and_does_not_trim_leading_space() {
        // The TS checks startsWith on the raw entry: " wss://x" is rejected.
        let mut f = StubFetcher::response(200, r#"{"relays":[" ws://x","ws://y"]}"#);
        assert_eq!(
            fetch_canonical_relays_with(&mut f, "https://x/relays.json", 5000),
            Some(vec!["ws://y".to_string()])
        );
    }

    #[test]
    fn returns_none_on_a_non_ok_response() {
        let mut f = StubFetcher::response(404, "nope");
        assert_eq!(
            fetch_canonical_relays_with(&mut f, "https://x/relays.json", 5000),
            None
        );
    }

    #[test]
    fn returns_none_when_relays_is_missing_or_not_an_array() {
        for body in [r#"{"nope":1}"#, r#"{"relays":"wss://x"}"#, "[]", "null"] {
            let mut f = StubFetcher::response(200, body);
            assert_eq!(
                fetch_canonical_relays_with(&mut f, "https://x/relays.json", 5000),
                None,
                "body {body}"
            );
        }
    }

    #[test]
    fn returns_none_when_no_valid_relays_survive_filtering() {
        let mut f = StubFetcher::response(200, r#"{"relays":["http://x",1]}"#);
        assert_eq!(
            fetch_canonical_relays_with(&mut f, "https://x/relays.json", 5000),
            None
        );
    }

    #[test]
    fn returns_none_when_fetch_fails_offline() {
        let mut f = StubFetcher::failure("network down");
        assert_eq!(
            fetch_canonical_relays_with(&mut f, "https://x/relays.json", 5000),
            None
        );
    }

    #[test]
    fn returns_none_on_malformed_json_body() {
        let mut f = StubFetcher::response(200, "not json");
        assert_eq!(
            fetch_canonical_relays_with(&mut f, "https://x/relays.json", 5000),
            None
        );
    }

    #[test]
    fn same_relays_compares_order_and_length() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(same_relays(
            &a(&["wss://a", "wss://b"]),
            &a(&["wss://a", "wss://b"])
        ));
        assert!(!same_relays(&a(&["wss://a"]), &a(&["wss://a", "wss://b"])));
        assert!(!same_relays(
            &a(&["wss://a", "wss://b"]),
            &a(&["wss://b", "wss://a"])
        ));
    }

    #[test]
    fn relays_url_defaults_and_trims_env() {
        // Serialised env access is the test process's own; read the constant
        // path without touching PHANTOMCHAT_RELAYS_URL when unset.
        if js::env_trimmed("PHANTOMCHAT_RELAYS_URL").is_none() {
            assert_eq!(phantomchat_relays_url(), PHANTOMCHAT_RELAYS_URL_DEFAULT);
        }
    }
}
