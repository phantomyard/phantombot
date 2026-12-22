//! Canonical Blossom server list — bot half of phantomchat `/blossom.json`
//! (`src/channels/phantomchat/blossomServers.ts`, R5).
//!
//! The server set is maintained in ONE place: a static `blossom.json` served by
//! the PhantomChat PWA (`https://chat.phantomyard.ai/blossom.json`), loaded with
//! a short in-process TTL cache so a 404/hang never burns the STT budget on
//! every inbound voice note — and a temporary seed fallback is not sticky for
//! an hour.
//!
//! The hardcoded [`DEFAULT_BLOSSOM_SERVERS`] is the disaster net only
//! (offline / 404 / malformed). Shape on the wire:
//! `{ "servers": ["https://…", …] }`.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use crate::js;
use crate::log;

/// How long a successful website list is reused in-process.
pub const BLOSSOM_LIST_TTL_MS: f64 = 60.0 * 60.0 * 1000.0;

/// Where the canonical Blossom list is served. Overridable via env.
pub const PHANTOMCHAT_BLOSSOM_URL_DEFAULT: &str = "https://chat.phantomyard.ai/blossom.json";

/// Disaster-net list. Must accept NIP-24242 + free `application/octet-stream`
/// PUT and return the blob via GET `/{sha256}`. Prefer ≥3 independent
/// operators.
pub const DEFAULT_BLOSSOM_SERVERS: &[&str] = &[
    "https://nostr.download",
    "https://blossom.ditto.pub",
    "https://blossom.data.haus",
];

/// Prefer ≥2 successful PUTs so a single CDN dying mid-day cannot brick a note.
pub const BLOSSOM_MIRROR_MIN: usize = 2;

/// The live fetch budget (`AbortSignal.timeout(5000)`).
pub const BLOSSOM_FETCH_TIMEOUT_MS: u64 = 5000;

/// The GET seam: tests drive the parsing/fallback without a network.
pub trait BlossomFetcher {
    /// GET `url` with `timeout_ms`. `Ok((status, body))` for any HTTP response;
    /// `Err(message)` for a failure before a response (timeout, DNS, TLS, …).
    fn get(&mut self, url: &str, timeout_ms: u64) -> Result<(u16, String), String>;
}

/// The real fetch: one HTTPS GET with a rustls provider, `timeout_ms` budget.
pub struct ReqwestBlossomFetcher;

impl BlossomFetcher for ReqwestBlossomFetcher {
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

/// In-process TTL cache for a successful website list.
#[derive(Default)]
pub struct BlossomCache {
    entry: Option<(Vec<String>, f64)>,
}

impl BlossomCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.entry = None;
    }
}

static LIVE_CACHE: Mutex<Option<(Vec<String>, f64)>> = Mutex::new(None);

/// Test / force-refresh hook — not part of the public channel API.
pub fn clear_blossom_servers_cache() {
    if let Ok(mut slot) = LIVE_CACHE.lock() {
        *slot = None;
    }
}

/// `PHANTOMCHAT_BLOSSOM_URL?.trim() || default`.
pub fn phantomchat_blossom_url() -> String {
    js::env_trimmed("PHANTOMCHAT_BLOSSOM_URL")
        .unwrap_or_else(|| PHANTOMCHAT_BLOSSOM_URL_DEFAULT.to_string())
}

/// `url.replace(/\/+$/, "")`.
pub fn normalize_server(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

/// JS string `.length`: UTF-16 code units.
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `validServers(v)`: https-only, trimmed, normalized, `https://x` is too
/// short to be a server, duplicates dropped in first-seen order.
pub fn valid_servers(v: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = v else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let Value::String(u) = item else { continue };
        if !u.starts_with("https://") {
            continue;
        }
        let n = normalize_server(js::trim(u));
        if utf16_len(&n) <= utf16_len("https://x") || seen.contains(&n) {
            continue;
        }
        seen.insert(n.clone());
        out.push(n);
    }
    out
}

/// Parse a fetched `blossom.json` body into its server list (`null` when no
/// valid entry). A malformed body is a parse failure, logged like a network
/// failure.
fn parse_blossom_json(body: &str) -> Option<Vec<String>> {
    let data: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => {
            log::debug(
                "phantomchat: blossom.json fetch failed",
                &[("error", json!(e.to_string()))],
            );
            return None;
        }
    };
    let servers = valid_servers(data.get("servers"));
    if servers.is_empty() {
        log::debug("phantomchat: blossom.json had no valid https entries", &[]);
        return None;
    }
    Some(servers)
}

/// Fetch the canonical Blossom list from `url`. Returns the server URLs on
/// success, or `None` on ANY failure so the caller falls back to the seed.
/// Never panics; no error escapes.
pub fn fetch_canonical_blossom_servers_with(
    fetcher: &mut dyn BlossomFetcher,
    url: &str,
    timeout_ms: u64,
) -> Option<Vec<String>> {
    match fetcher.get(url, timeout_ms) {
        Ok((status, body)) => {
            if !(200..300).contains(&status) {
                log::debug(
                    "phantomchat: blossom.json fetch non-ok",
                    &[("status", json!(status))],
                );
                return None;
            }
            parse_blossom_json(&body)
        }
        Err(e) => {
            log::debug(
                "phantomchat: blossom.json fetch failed",
                &[("error", json!(e))],
            );
            None
        }
    }
}

/// [`fetch_canonical_blossom_servers_with`] against the live network.
pub fn fetch_canonical_blossom_servers(url: &str) -> Option<Vec<String>> {
    let mut fetcher = ReqwestBlossomFetcher;
    fetch_canonical_blossom_servers_with(&mut fetcher, url, BLOSSOM_FETCH_TIMEOUT_MS)
}

fn default_servers() -> Vec<String> {
    DEFAULT_BLOSSOM_SERVERS
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// Resolve the server list for this call. Always returns ≥1 URL — the explicit
/// override, the cached/fresh website list, or the disaster-net default.
/// Caches ONLY successful website answers for [`BLOSSOM_LIST_TTL_MS`]; a 404 /
/// empty / throw falls back for this call only and retries next time.
pub fn get_blossom_servers_with(
    fetcher: &mut dyn BlossomFetcher,
    cache: &mut BlossomCache,
    servers_override: Option<&[String]>,
    url: &str,
    timeout_ms: u64,
    now: &mut dyn FnMut() -> f64,
) -> Vec<String> {
    if let Some(servers) = servers_override {
        if !servers.is_empty() {
            return servers.iter().map(|s| normalize_server(s)).collect();
        }
    }
    if let Some((servers, at)) = &cache.entry {
        if now() - *at < BLOSSOM_LIST_TTL_MS {
            return servers.clone();
        }
    }
    match fetch_canonical_blossom_servers_with(fetcher, url, timeout_ms) {
        Some(fetched) if !fetched.is_empty() => {
            let at = now();
            cache.entry = Some((fetched.clone(), at));
            fetched
        }
        _ => default_servers(),
    }
}

/// [`get_blossom_servers_with`] against the live network with the shared
/// in-process cache.
pub fn get_blossom_servers(servers_override: Option<&[String]>) -> Vec<String> {
    if let Some(servers) = servers_override {
        if !servers.is_empty() {
            return servers.iter().map(|s| normalize_server(s)).collect();
        }
    }
    if let Ok(slot) = LIVE_CACHE.lock() {
        if let Some((servers, at)) = slot.as_ref() {
            if js::now_ms() - *at < BLOSSOM_LIST_TTL_MS {
                return servers.clone();
            }
        }
    }
    let url = phantomchat_blossom_url();
    match fetch_canonical_blossom_servers(&url) {
        Some(fetched) if !fetched.is_empty() => {
            if let Ok(mut slot) = LIVE_CACHE.lock() {
                *slot = Some((fetched.clone(), js::now_ms()));
            }
            fetched
        }
        _ => default_servers(),
    }
}

/// Build a hash-addressed mirror URL on a given server (BUD-01).
pub fn blossom_hash_url(server: &str, sha256: &str) -> String {
    format!(
        "{}/{}",
        normalize_server(server),
        sha256.to_ascii_lowercase()
    )
}

fn is_hex_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Expand a primary URL + optional mirror list + known servers into an
/// ordered unique candidate list for receive: primary → listed mirrors → hash
/// GETs on our known servers.
pub fn expand_blossom_fetch_urls(
    primary_url: &str,
    sha256: Option<&str>,
    mirrors: Option<&[String]>,
    known_servers: &[String],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut add = |u: &str| {
        let n = js::trim(u).to_string();
        if n.is_empty() || seen.contains(&n) {
            return;
        }
        seen.insert(n.clone());
        out.push(n);
    };

    add(primary_url);
    if let Some(mirrors) = mirrors {
        for m in mirrors {
            add(m);
        }
    }
    if let Some(sha) = sha256 {
        if is_hex_sha256(sha) {
            for s in known_servers {
                add(&blossom_hash_url(s, sha));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubFetcher {
        result: Result<(u16, String), String>,
        calls: Vec<(String, u64)>,
    }

    impl StubFetcher {
        fn new(status: u16, body: &str) -> Self {
            StubFetcher {
                result: Ok((status, body.to_string())),
                calls: Vec::new(),
            }
        }

        fn error(message: &str) -> Self {
            StubFetcher {
                result: Err(message.to_string()),
                calls: Vec::new(),
            }
        }
    }

    impl BlossomFetcher for StubFetcher {
        fn get(&mut self, url: &str, timeout_ms: u64) -> Result<(u16, String), String> {
            self.calls.push((url.to_string(), timeout_ms));
            self.result.clone()
        }
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn defaults_and_constants_match_the_ts_seed() {
        assert_eq!(
            DEFAULT_BLOSSOM_SERVERS,
            &[
                "https://nostr.download",
                "https://blossom.ditto.pub",
                "https://blossom.data.haus"
            ]
        );
        assert_eq!(BLOSSOM_MIRROR_MIN, 2);
        assert_eq!(BLOSSOM_LIST_TTL_MS, 3_600_000.0);
        assert_eq!(
            PHANTOMCHAT_BLOSSOM_URL_DEFAULT,
            "https://chat.phantomyard.ai/blossom.json"
        );
        assert_eq!(normalize_server("https://a.b///"), "https://a.b");
        assert_eq!(normalize_server("https://a.b"), "https://a.b");
    }

    #[test]
    fn valid_servers_filters_normalizes_and_dedupes() {
        let v = json!([
            "https://a.example/",
            "http://insecure.example",
            "https://x", // too short ("https://x" length, nothing after scheme)
            " https://leading-space.example", // raw startsWith("https://") fails first
            "https://b.example// ",
            "https://a.example",
            "https://c.example/path/",
            42,
            null,
            "https://a.example///",
        ]);
        let out = valid_servers(Some(&v));
        assert_eq!(
            out,
            strings(&[
                "https://a.example",
                "https://b.example",
                "https://c.example/path"
            ])
        );
        // Non-array shapes are empty, like `!Array.isArray`.
        assert!(valid_servers(Some(&json!({"servers": ["https://a.example"]}))).is_empty());
        assert!(valid_servers(Some(&json!(null))).is_empty());
        assert!(valid_servers(None).is_empty());
    }

    #[test]
    fn valid_servers_length_cut_is_utf16_units() {
        // "https://é" is 9 UTF-16 units (é = 1) => too short.
        let short = json!(["https://é"]);
        assert!(valid_servers(Some(&short)).is_empty());
        // "https://😀" is 10 UTF-16 units (surrogate pair) => accepted.
        let long = json!(["https://😀"]);
        assert_eq!(valid_servers(Some(&long)), strings(&["https://😀"]));
    }

    #[test]
    fn fetch_parses_servers_and_uses_the_timeout() {
        let mut f = StubFetcher::new(
            200,
            r#"{"servers":["https://a.example/","https://b.example"]}"#,
        );
        let out = fetch_canonical_blossom_servers_with(&mut f, "https://u", 5000);
        assert_eq!(
            out,
            Some(strings(&["https://a.example", "https://b.example"]))
        );
        assert_eq!(f.calls, vec![("https://u".to_string(), 5000)]);
    }

    #[test]
    fn fetch_returns_none_on_non_ok_empty_malformed_or_error() {
        let mut non_ok = StubFetcher::new(404, r#"{"servers":["https://a.example"]}"#);
        assert_eq!(
            fetch_canonical_blossom_servers_with(&mut non_ok, "https://u", 5000),
            None
        );
        let mut empty = StubFetcher::new(200, r#"{"servers":[]}"#);
        assert_eq!(
            fetch_canonical_blossom_servers_with(&mut empty, "https://u", 5000),
            None
        );
        let mut wrong_shape = StubFetcher::new(200, r#"{"servers":"https://a.example"}"#);
        assert_eq!(
            fetch_canonical_blossom_servers_with(&mut wrong_shape, "https://u", 5000),
            None
        );
        let mut malformed = StubFetcher::new(200, "not json");
        assert_eq!(
            fetch_canonical_blossom_servers_with(&mut malformed, "https://u", 5000),
            None
        );
        let mut err = StubFetcher::error("timeout");
        assert_eq!(
            fetch_canonical_blossom_servers_with(&mut err, "https://u", 5000),
            None
        );
    }

    #[test]
    fn get_prefers_the_override_without_trimming() {
        let mut f = StubFetcher::error("must not be called");
        let mut cache = BlossomCache::new();
        let mut now = || 1000.0;
        let out = get_blossom_servers_with(
            &mut f,
            &mut cache,
            Some(&strings(&["https://a.example/", " https://b.example"])),
            "https://u",
            5000,
            &mut now,
        );
        // Only trailing slashes are stripped — whitespace stays, like the TS.
        assert_eq!(out, strings(&["https://a.example", " https://b.example"]));
        assert!(f.calls.is_empty());
    }

    #[test]
    fn successful_fetch_is_cached_for_the_ttl_only() {
        let mut f = StubFetcher::new(200, r#"{"servers":["https://a.example"]}"#);
        let mut cache = BlossomCache::new();
        let clock = std::cell::Cell::new(1_000_000.0);
        let mut now = || clock.get();
        let first = get_blossom_servers_with(&mut f, &mut cache, None, "https://u", 5000, &mut now);
        assert_eq!(first, strings(&["https://a.example"]));
        assert_eq!(f.calls.len(), 1);

        // Inside the TTL: cached list, no new fetch.
        clock.set(clock.get() + BLOSSOM_LIST_TTL_MS - 1.0);
        let second =
            get_blossom_servers_with(&mut f, &mut cache, None, "https://u", 5000, &mut now);
        assert_eq!(second, strings(&["https://a.example"]));
        assert_eq!(f.calls.len(), 1);

        // At/after the TTL: fetched again.
        clock.set(clock.get() + 1.0);
        let mut f2 = StubFetcher::new(200, r#"{"servers":["https://b.example"]}"#);
        let third =
            get_blossom_servers_with(&mut f2, &mut cache, None, "https://u", 5000, &mut now);
        assert_eq!(third, strings(&["https://b.example"]));
        assert_eq!(f2.calls.len(), 1);
    }

    #[test]
    fn failed_fetch_falls_back_to_defaults_and_is_not_cached() {
        let mut f = StubFetcher::error("offline");
        let mut cache = BlossomCache::new();
        let clock = std::cell::Cell::new(5000.0);
        let mut now = || clock.get();
        let first = get_blossom_servers_with(&mut f, &mut cache, None, "https://u", 5000, &mut now);
        assert_eq!(first, strings(DEFAULT_BLOSSOM_SERVERS));
        // Retried next call (the seed is not pinned for an hour).
        let second =
            get_blossom_servers_with(&mut f, &mut cache, None, "https://u", 5000, &mut now);
        assert_eq!(second, strings(DEFAULT_BLOSSOM_SERVERS));
        assert_eq!(f.calls.len(), 2);

        // A stale cache is not refreshed by a failure: the default answers now,
        // the old entry stays stale so the next call retries.
        let mut good = StubFetcher::new(200, r#"{"servers":["https://a.example"]}"#);
        let _ = get_blossom_servers_with(&mut good, &mut cache, None, "https://u", 5000, &mut now);
        clock.set(5000.0 + BLOSSOM_LIST_TTL_MS);
        let mut bad = StubFetcher::error("offline");
        let out = get_blossom_servers_with(&mut bad, &mut cache, None, "https://u", 5000, &mut now);
        assert_eq!(out, strings(DEFAULT_BLOSSOM_SERVERS));
        let mut again = StubFetcher::error("offline");
        let out =
            get_blossom_servers_with(&mut again, &mut cache, None, "https://u", 5000, &mut now);
        assert_eq!(out, strings(DEFAULT_BLOSSOM_SERVERS));
        assert_eq!(again.calls.len(), 1);
    }

    #[test]
    fn clearing_the_cache_forces_a_refetch() {
        let mut cache = BlossomCache::new();
        let mut f = StubFetcher::new(200, r#"{"servers":["https://a.example"]}"#);
        let mut now = || 100.0;
        let _ = get_blossom_servers_with(&mut f, &mut cache, None, "https://u", 5000, &mut now);
        cache.clear();
        let mut f2 = StubFetcher::new(200, r#"{"servers":["https://b.example"]}"#);
        let out = get_blossom_servers_with(&mut f2, &mut cache, None, "https://u", 5000, &mut now);
        assert_eq!(out, strings(&["https://b.example"]));
        assert_eq!(f2.calls.len(), 1);
        clear_blossom_servers_cache();
    }

    #[test]
    fn empty_override_falls_through_to_the_lookup() {
        let mut f = StubFetcher::new(200, r#"{"servers":["https://a.example"]}"#);
        let mut cache = BlossomCache::new();
        let mut now = || 100.0;
        let out =
            get_blossom_servers_with(&mut f, &mut cache, Some(&[]), "https://u", 5000, &mut now);
        assert_eq!(out, strings(&["https://a.example"]));
        assert_eq!(f.calls.len(), 1);
    }

    #[test]
    fn blossom_hash_url_normalizes_the_server_and_lowercases_the_hash() {
        assert_eq!(
            blossom_hash_url("https://a.example///", "ABCDEF"),
            "https://a.example/abcdef"
        );
    }

    #[test]
    fn expand_builds_primary_then_mirrors_then_known_hash_urls() {
        let known = strings(&["https://k1.example/", "https://k2.example"]);
        let sha = "a".repeat(64);
        let mirrors = strings(&[
            " https://m.example ",
            "https://k1.example",
            "https://m.example",
        ]);
        let out = expand_blossom_fetch_urls(
            " https://p.example/blob ",
            Some(&sha),
            Some(&mirrors),
            &known,
        );
        assert_eq!(
            out,
            vec![
                "https://p.example/blob".to_string(),
                "https://m.example".to_string(),
                "https://k1.example".to_string(),
                format!("https://k1.example/{sha}"),
                format!("https://k2.example/{sha}"),
            ]
        );
    }

    #[test]
    fn expand_skips_hash_urls_for_non_hex_or_wrong_length_hashes() {
        let known = strings(&["https://k.example"]);
        let too_short = "a".repeat(63);
        let too_long = "a".repeat(65);
        let non_hex = format!("{}g", "a".repeat(63));
        for bad in [too_short, too_long, non_hex] {
            let out = expand_blossom_fetch_urls("https://p.example/1", Some(&bad), None, &known);
            assert_eq!(out, strings(&["https://p.example/1"]));
        }
        // A valid uppercase hex hash is accepted and lowercased in the URL.
        let upper = "A".repeat(64);
        let out = expand_blossom_fetch_urls("https://p.example/1", Some(&upper), None, &known);
        assert_eq!(
            out,
            vec![
                "https://p.example/1".to_string(),
                format!("https://k.example/{}", "a".repeat(64)),
            ]
        );
        // No sha: no hash GETs.
        let out = expand_blossom_fetch_urls("https://p.example/1", None, None, &known);
        assert_eq!(out, strings(&["https://p.example/1"]));
    }
}
