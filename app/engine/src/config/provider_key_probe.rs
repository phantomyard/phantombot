//! Lightweight provider-key validation (`src/lib/providerKeyProbe.ts`).
//!
//! "Is this API key real?" — asked the moment one is typed, before the model
//! slots that would all need redoing if the key were bad.
//!
//! Ported here: the [`OPENAI_COMPATIBLE_BASES`] table, the four non-OpenAI
//! `SPECIAL` endpoints, [`provider_key_checkable`], [`probe_key_endpoint_with`]
//! (2xx verified · 401/403 invalid · anything else unverified), and
//! [`probe_provider_key_with`] with its [`LiveKeyProbeFetcher`] default (one
//! cheap GET, 10 s timeout, browser UA). Only an explicit rejection from the
//! provider counts as `invalid`; a wrong endpoint guess, a network blip or an
//! outage stays `unverified` and the flow continues. Unrouted: the wizard's
//! key entry calls this once the native pi invoke lands.

use std::time::Duration;

use crate::config::pi_custom_provider::{
    custom_provider_spec, resolve_custom_provider_base_url, PHANTOOPS_PROVIDER,
};

/// Browser UA on every probe (the public-internet rule).
pub const BROWSER_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

/// One GET's budget, in milliseconds (`AbortSignal.timeout(10_000)`).
pub const PROBE_TIMEOUT_MS: u64 = 10_000;

/// `KeyProbeStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyProbeStatus {
    Verified,
    Invalid,
    Unverified,
}

impl KeyProbeStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            KeyProbeStatus::Verified => "verified",
            KeyProbeStatus::Invalid => "invalid",
            KeyProbeStatus::Unverified => "unverified",
        }
    }
}

/// `KeyProbeResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyProbeResult {
    pub status: KeyProbeStatus,
    /// Human-readable evidence either way (HTTP code, error text).
    pub detail: String,
}

impl KeyProbeResult {
    fn new(status: KeyProbeStatus, detail: impl Into<String>) -> Self {
        KeyProbeResult {
            status,
            detail: detail.into(),
        }
    }
}

/// OpenAI-compatible base URLs whose `/models` answers a Bearer key.
///
/// Shared with `providerModelCatalog.ts`, which GETs the SAME endpoint to read
/// the model list out of the body this probe discards — one table, so a new
/// provider is added in exactly one place.
///
/// Not here on purpose: Ant Ling (its edge answers 403 to every request from
/// some regions, which would read as a rejected key), Azure (per-resource
/// host) and Cloudflare (needs the account id). They stay unverified and get
/// Pi's bundled model list instead (`piBundledModels.ts`).
pub const OPENAI_COMPATIBLE_BASES: &[(&str, &str)] = &[
    ("openai", "https://api.openai.com/v1"),
    ("deepseek", "https://api.deepseek.com/v1"),
    ("groq", "https://api.groq.com/openai/v1"),
    ("mistral", "https://api.mistral.ai/v1"),
    ("xai", "https://api.x.ai/v1"),
    ("together", "https://api.together.xyz/v1"),
    ("fireworks", "https://api.fireworks.ai/inference/v1"),
    ("cerebras", "https://api.cerebras.ai/v1"),
    ("nvidia", "https://integrate.api.nvidia.com/v1"),
    // OpenCode Zen and OpenCode Go: the same bases Pi sends inference to. Their
    // `/models` is public without a header but answers 401 to a bad Bearer key,
    // so one GET both verifies the key and lists the models.
    ("opencode", "https://opencode.ai/inference/v1"),
    ("opencode-go", "https://opencode.ai/inference/go/v1"),
    // The rest of Pi's catalogue with an OpenAI-shaped `/models` behind the key.
    // Each answers 401 to a bad Bearer. Hosts match Pi's own base URLs; MiniMax
    // runs inference on its Anthropic route but lists models on the OpenAI one.
    ("vercel-ai-gateway", "https://ai-gateway.vercel.sh/v1"),
    ("zai", "https://api.z.ai/api/coding/paas/v4"),
    (
        "zai-coding-cn",
        "https://open.bigmodel.cn/api/coding/paas/v4",
    ),
    ("kimi-coding", "https://api.kimi.com/coding/v1"),
    ("minimax", "https://api.minimax.io/v1"),
    ("minimax-cn", "https://api.minimaxi.com/v1"),
    ("xiaomi", "https://api.xiaomimimo.com/v1"),
    (
        "xiaomi-token-plan-cn",
        "https://token-plan-cn.xiaomimimo.com/v1",
    ),
    (
        "xiaomi-token-plan-ams",
        "https://token-plan-ams.xiaomimimo.com/v1",
    ),
    (
        "xiaomi-token-plan-sgp",
        "https://token-plan-sgp.xiaomimimo.com/v1",
    ),
];

/// The `/models` base for an OpenAI-shaped provider, or `None`.
pub fn openai_compatible_base(provider_id: &str) -> Option<&'static str> {
    OPENAI_COMPATIBLE_BASES
        .iter()
        .find(|(id, _)| *id == provider_id)
        .map(|(_, base)| *base)
}

/// Non-OpenAI-shaped providers with a known cheap auth check.
fn special_endpoint(provider_id: &str, key: &str) -> Option<(String, Vec<(String, String)>)> {
    let pair = |k: &str, v: String| vec![(k.to_string(), v)];
    match provider_id {
        "anthropic" => Some((
            "https://api.anthropic.com/v1/models?limit=1".to_string(),
            vec![
                ("x-api-key".to_string(), key.to_string()),
                ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ],
        )),
        "google" => Some((
            "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1".to_string(),
            pair("x-goog-api-key", key.to_string()),
        )),
        // OpenRouter's /models is public — /key is the endpoint that authenticates.
        "openrouter" => Some((
            "https://openrouter.ai/api/v1/key".to_string(),
            pair("Authorization", format!("Bearer {key}")),
        )),
        "huggingface" => Some((
            "https://huggingface.co/api/whoami-v2".to_string(),
            pair("Authorization", format!("Bearer {key}")),
        )),
        _ => None,
    }
}

/// Can `probe_provider_key` give a verdict for this provider at all? Derived
/// from the same tables the probe dispatches on, so the two cannot disagree. A
/// provider that is not checkable always answers `unverified`.
pub fn provider_key_checkable(provider_id: &str) -> bool {
    custom_provider_spec(Some(provider_id)).is_some()
        || special_endpoint(provider_id, "").is_some()
        || openai_compatible_base(provider_id).is_some()
}

/// The GET seam: tests drive the status mapping without a network.
pub trait KeyProbeFetcher {
    /// GET `url` with `headers` and return the HTTP status code. An error is
    /// any failure before a response arrives (timeout, DNS, TLS, connect).
    fn get_status(&mut self, url: &str, headers: &[(String, String)]) -> Result<u16, String>;
}

/// The real fetch: one HTTPS GET, 10 s timeout, rustls via ring.
pub struct LiveKeyProbeFetcher;

impl KeyProbeFetcher for LiveKeyProbeFetcher {
    fn get_status(&mut self, url: &str, headers: &[(String, String)]) -> Result<u16, String> {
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
                .timeout(Duration::from_millis(PROBE_TIMEOUT_MS))
                .build()
                .map_err(|e| e.to_string())?;
            let mut rb = client.get(url);
            for (k, v) in headers {
                rb = rb.header(k.as_str(), v.as_str());
            }
            let res = rb.send().await.map_err(|e| {
                if e.is_timeout() {
                    "timed out after 10s".to_string()
                } else {
                    e.to_string()
                }
            })?;
            Ok(res.status().as_u16())
        })
    }
}

/// `new URL(url).host` — hostname plus a non-default port.
fn url_host(url: &str) -> Result<String, String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
    let host = parsed.host_str().unwrap_or("").to_string();
    Ok(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// GET `url` with `headers` and map the status: 2xx verified, 401/403 invalid,
/// else unverified. `User-Agent` is added first; a provider header of the same
/// name overrides it (the object spread order in TypeScript).
pub fn probe_key_endpoint_with(
    fetcher: &mut dyn KeyProbeFetcher,
    url: &str,
    headers: &[(String, String)],
) -> KeyProbeResult {
    let mut all: Vec<(String, String)> = vec![("User-Agent".to_string(), BROWSER_UA.to_string())];
    for (k, v) in headers {
        if let Some(slot) = all.iter_mut().find(|(ek, _)| ek.eq_ignore_ascii_case(k)) {
            slot.1 = v.clone();
        } else {
            all.push((k.clone(), v.clone()));
        }
    }
    match fetcher.get_status(url, &all) {
        Ok(status) => {
            if (200..300).contains(&status) {
                match url_host(url) {
                    Ok(host) => KeyProbeResult::new(
                        KeyProbeStatus::Verified,
                        format!("key accepted by {host}"),
                    ),
                    Err(e) => KeyProbeResult::new(KeyProbeStatus::Unverified, e),
                }
            } else if status == 401 || status == 403 {
                KeyProbeResult::new(
                    KeyProbeStatus::Invalid,
                    format!("rejected by the provider (HTTP {status})"),
                )
            } else {
                match url_host(url) {
                    Ok(host) => KeyProbeResult::new(
                        KeyProbeStatus::Unverified,
                        format!("unexpected HTTP {status} from {host}"),
                    ),
                    Err(e) => KeyProbeResult::new(KeyProbeStatus::Unverified, e),
                }
            }
        }
        Err(e) => KeyProbeResult::new(KeyProbeStatus::Unverified, e),
    }
}

/// Validate a provider key. `base_url` is the operator's endpoint and only
/// matters for the bring-your-own-endpoint providers (issue #694).
pub fn probe_provider_key_with(
    fetcher: &mut dyn KeyProbeFetcher,
    provider_id: &str,
    key: &str,
    base_url: Option<&str>,
) -> KeyProbeResult {
    let trimmed = key.trim();
    // Bring-your-own-endpoint providers (issue #694) may be UNAUTHENTICATED
    // (Ollama, LM Studio, llama.cpp) — for those an empty key is a real,
    // checkable configuration rather than "nothing to check". PhantomOps
    // always needs the token, so it keeps the guard.
    if custom_provider_spec(Some(provider_id)).is_some() {
        let Some(base) = resolve_custom_provider_base_url(provider_id, base_url) else {
            return KeyProbeResult::new(
                KeyProbeStatus::Unverified,
                format!(
                    "no base URL configured for '{provider_id}' — the endpoint cannot be checked"
                ),
            );
        };
        if trimmed.is_empty() && provider_id == PHANTOOPS_PROVIDER {
            return KeyProbeResult::new(KeyProbeStatus::Unverified, "no token to check");
        }
        let headers = if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![("Authorization".to_string(), format!("Bearer {trimmed}"))]
        };
        return probe_key_endpoint_with(fetcher, &format!("{base}/models"), &headers);
    }
    if trimmed.is_empty() {
        return KeyProbeResult::new(KeyProbeStatus::Unverified, "no key to check");
    }
    if let Some((url, headers)) = special_endpoint(provider_id, trimmed) {
        return probe_key_endpoint_with(fetcher, &url, &headers);
    }
    if let Some(base) = openai_compatible_base(provider_id) {
        let headers = vec![("Authorization".to_string(), format!("Bearer {trimmed}"))];
        return probe_key_endpoint_with(fetcher, &format!("{base}/models"), &headers);
    }
    KeyProbeResult::new(
        KeyProbeStatus::Unverified,
        format!("no known check for provider '{provider_id}'"),
    )
}

/// [`probe_provider_key_with`] against the live network.
pub fn probe_provider_key(provider_id: &str, key: &str, base_url: Option<&str>) -> KeyProbeResult {
    let mut fetcher = LiveKeyProbeFetcher;
    probe_provider_key_with(&mut fetcher, provider_id, key, base_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubFetcher {
        status: Result<u16, String>,
        calls: Vec<(String, Vec<(String, String)>)>,
    }

    impl StubFetcher {
        fn new(status: u16) -> Self {
            StubFetcher {
                status: Ok(status),
                calls: Vec::new(),
            }
        }

        fn error(message: &str) -> Self {
            StubFetcher {
                status: Err(message.to_string()),
                calls: Vec::new(),
            }
        }
    }

    impl KeyProbeFetcher for StubFetcher {
        fn get_status(&mut self, url: &str, headers: &[(String, String)]) -> Result<u16, String> {
            self.calls.push((url.to_string(), headers.to_vec()));
            self.status.clone()
        }
    }

    fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn status_mapping_is_verified_invalid_unverified() {
        let mut ok = StubFetcher::new(200);
        let r = probe_provider_key_with(&mut ok, "openai", "sk-x", None);
        assert_eq!(r.status, KeyProbeStatus::Verified);
        assert_eq!(r.detail, "key accepted by api.openai.com");

        let mut no_content = StubFetcher::new(204);
        assert_eq!(
            probe_provider_key_with(&mut no_content, "openai", "sk-x", None).status,
            KeyProbeStatus::Verified
        );

        for status in [401, 403] {
            let mut bad = StubFetcher::new(status);
            let r = probe_provider_key_with(&mut bad, "openai", "sk-x", None);
            assert_eq!(r.status, KeyProbeStatus::Invalid);
            assert_eq!(
                r.detail,
                format!("rejected by the provider (HTTP {status})")
            );
        }

        for status in [301, 404, 429, 500, 503] {
            let mut other = StubFetcher::new(status);
            let r = probe_provider_key_with(&mut other, "openai", "sk-x", None);
            assert_eq!(r.status, KeyProbeStatus::Unverified);
            assert_eq!(
                r.detail,
                format!("unexpected HTTP {status} from api.openai.com")
            );
        }
    }

    #[test]
    fn a_fetch_error_is_unverified_with_the_error_text() {
        let mut boom = StubFetcher::error("network down");
        let r = probe_provider_key_with(&mut boom, "openai", "k", None);
        assert_eq!(r.status, KeyProbeStatus::Unverified);
        assert_eq!(r.detail, "network down");
    }

    #[test]
    fn every_probe_sends_the_browser_user_agent() {
        let mut f = StubFetcher::new(200);
        probe_provider_key_with(&mut f, "openai", "sk-x", None);
        assert_eq!(header(&f.calls[0].1, "User-Agent"), Some(BROWSER_UA));
    }

    #[test]
    fn a_provider_header_cannot_lose_to_the_default_user_agent() {
        let mut f = StubFetcher::new(200);
        let headers = vec![("user-agent".to_string(), "custom/1".to_string())];
        probe_key_endpoint_with(&mut f, "https://api.openai.com/v1/models", &headers);
        let sent = &f.calls[0].1;
        assert_eq!(header(sent, "User-Agent"), Some("custom/1"));
        assert_eq!(sent.len(), 1);
    }

    #[test]
    fn openai_compatible_probes_the_operators_endpoint_with_bearer_auth() {
        let mut f = StubFetcher::new(200);
        let r = probe_provider_key_with(
            &mut f,
            "openai-compatible",
            "sk-local",
            Some("http://localhost:11434/v1/"),
        );
        assert_eq!(r.status, KeyProbeStatus::Verified);
        assert_eq!(f.calls[0].0, "http://localhost:11434/v1/models");
        assert_eq!(
            header(&f.calls[0].1, "Authorization"),
            Some("Bearer sk-local")
        );
    }

    #[test]
    fn an_unauthenticated_self_hosted_server_is_still_probed_without_auth() {
        let mut f = StubFetcher::new(200);
        let r = probe_provider_key_with(
            &mut f,
            "openai-compatible",
            "",
            Some("http://localhost:11434/v1"),
        );
        assert_eq!(r.status, KeyProbeStatus::Verified);
        assert_eq!(f.calls.len(), 1);
        assert_eq!(header(&f.calls[0].1, "Authorization"), None);
    }

    #[test]
    fn without_a_base_url_nothing_is_guessed_and_nothing_is_fetched() {
        let mut f = StubFetcher::new(200);
        let r = probe_provider_key_with(&mut f, "openai-compatible", "sk-local", None);
        assert_eq!(r.status, KeyProbeStatus::Unverified);
        assert!(r.detail.contains("base URL"), "{}", r.detail);
        assert!(f.calls.is_empty());
    }

    #[test]
    fn phantomops_needs_its_token_even_though_its_endpoint_is_known() {
        let mut f = StubFetcher::new(200);
        let missing = probe_provider_key_with(&mut f, "phantomops", "   ", None);
        assert_eq!(missing.status, KeyProbeStatus::Unverified);
        assert_eq!(missing.detail, "no token to check");
        assert!(f.calls.is_empty());

        let ok = probe_provider_key_with(&mut f, "phantomops", " pok_x ", None);
        assert_eq!(ok.status, KeyProbeStatus::Verified);
        assert_eq!(f.calls[0].0, "https://phantomops.app/api/v1/models");
        assert_eq!(header(&f.calls[0].1, "Authorization"), Some("Bearer pok_x"));
    }

    #[test]
    fn an_explicit_rejection_from_the_endpoint_is_invalid() {
        let mut f = StubFetcher::new(401);
        let r = probe_provider_key_with(&mut f, "phantomops", "pok_bad", None);
        assert_eq!(r.status, KeyProbeStatus::Invalid);
    }

    #[test]
    fn opencode_go_and_zen_probe_their_own_models_endpoint() {
        let mut f = StubFetcher::new(200);
        let r = probe_provider_key_with(&mut f, "opencode-go", "sk-go", None);
        assert_eq!(r.status, KeyProbeStatus::Verified);
        assert_eq!(f.calls[0].0, "https://opencode.ai/inference/go/v1/models");
        assert_eq!(header(&f.calls[0].1, "Authorization"), Some("Bearer sk-go"));

        let mut bad = StubFetcher::new(401);
        assert_eq!(
            probe_provider_key_with(&mut bad, "opencode", "sk-bad", None).status,
            KeyProbeStatus::Invalid
        );
        assert_eq!(bad.calls[0].0, "https://opencode.ai/inference/v1/models");
    }

    #[test]
    fn every_openai_compatible_provider_is_checked_at_its_own_models_endpoint() {
        for (id, base) in OPENAI_COMPATIBLE_BASES {
            let mut ok = StubFetcher::new(200);
            let r = probe_provider_key_with(&mut ok, id, "sk-x", None);
            assert_eq!(r.status, KeyProbeStatus::Verified, "{id}");
            assert_eq!(ok.calls[0].0, format!("{base}/models"), "{id}");
            assert_eq!(
                header(&ok.calls[0].1, "Authorization"),
                Some("Bearer sk-x"),
                "{id}"
            );

            let mut bad = StubFetcher::new(401);
            assert_eq!(
                probe_provider_key_with(&mut bad, id, "sk-bad", None).status,
                KeyProbeStatus::Invalid,
                "{id}"
            );
        }
    }

    #[test]
    fn the_base_table_has_unique_ids_and_https_bases() {
        let mut ids: Vec<&str> = OPENAI_COMPATIBLE_BASES.iter().map(|(id, _)| *id).collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), before, "duplicate provider id");
        for (id, base) in OPENAI_COMPATIBLE_BASES {
            assert!(
                base.starts_with("https://") && !base.ends_with('/'),
                "{id}: {base}"
            );
        }
    }

    #[test]
    fn special_providers_use_their_own_auth_header_shape() {
        let mut f = StubFetcher::new(200);
        probe_provider_key_with(&mut f, "anthropic", "sk-ant", None);
        assert_eq!(f.calls[0].0, "https://api.anthropic.com/v1/models?limit=1");
        assert_eq!(header(&f.calls[0].1, "x-api-key"), Some("sk-ant"));
        assert_eq!(
            header(&f.calls[0].1, "anthropic-version"),
            Some("2023-06-01")
        );
        assert_eq!(header(&f.calls[0].1, "Authorization"), None);

        let mut g = StubFetcher::new(200);
        probe_provider_key_with(&mut g, "google", "gg", None);
        assert_eq!(
            g.calls[0].0,
            "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1"
        );
        assert_eq!(header(&g.calls[0].1, "x-goog-api-key"), Some("gg"));

        // OpenRouter's /models is public — /key is the endpoint that authenticates.
        let mut or = StubFetcher::new(200);
        probe_provider_key_with(&mut or, "openrouter", "sk-or", None);
        assert_eq!(or.calls[0].0, "https://openrouter.ai/api/v1/key");
        assert_eq!(
            header(&or.calls[0].1, "Authorization"),
            Some("Bearer sk-or")
        );

        let mut hf = StubFetcher::new(200);
        probe_provider_key_with(&mut hf, "huggingface", "hf_x", None);
        assert_eq!(hf.calls[0].0, "https://huggingface.co/api/whoami-v2");
        assert_eq!(header(&hf.calls[0].1, "Authorization"), Some("Bearer hf_x"));
    }

    #[test]
    fn an_empty_key_is_never_sent_for_a_catalog_provider() {
        let mut f = StubFetcher::new(200);
        let r = probe_provider_key_with(&mut f, "openai", "   ", None);
        assert_eq!(r.status, KeyProbeStatus::Unverified);
        assert_eq!(r.detail, "no key to check");
        assert!(f.calls.is_empty());

        let mut g = StubFetcher::new(200);
        let r = probe_provider_key_with(&mut g, "anthropic", "", None);
        assert_eq!(r.status, KeyProbeStatus::Unverified);
        assert!(g.calls.is_empty());
    }

    #[test]
    fn an_unknown_provider_has_no_known_check() {
        let mut f = StubFetcher::new(200);
        let r = probe_provider_key_with(&mut f, "no-such-provider", "k", None);
        assert_eq!(r.status, KeyProbeStatus::Unverified);
        assert_eq!(r.detail, "no known check for provider 'no-such-provider'");
        assert!(f.calls.is_empty());
    }

    #[test]
    fn checkable_follows_the_tables_the_probe_dispatches_on() {
        for id in [
            "openai",
            "opencode-go",
            "anthropic",
            "google",
            "openrouter",
            "huggingface",
            "openai-compatible",
            "phantomops",
        ] {
            assert!(provider_key_checkable(id), "{id} should be checkable");
        }
        // Deliberately absent: Ant Ling, Azure, Cloudflare.
        for id in [
            "antigravity",
            "azure-openai-responses",
            "cloudflare",
            "nope",
        ] {
            assert!(!provider_key_checkable(id), "{id} should not be checkable");
        }
        // Derived from the same table, so nothing can be checkable-but-unknown.
        for (id, _) in OPENAI_COMPATIBLE_BASES {
            assert!(provider_key_checkable(id), "{id}");
        }
    }

    #[test]
    fn a_non_default_port_survives_in_the_detail_host() {
        let mut f = StubFetcher::new(200);
        let r = probe_provider_key_with(
            &mut f,
            "openai-compatible",
            "k",
            Some("http://127.0.0.1:8080/v1"),
        );
        assert_eq!(r.detail, "key accepted by 127.0.0.1:8080");

        let mut g = StubFetcher::new(200);
        let r = probe_provider_key_with(
            &mut g,
            "openai-compatible",
            "k",
            Some("https://localhost:8443/v1"),
        );
        assert_eq!(r.detail, "key accepted by localhost:8443");
    }

    #[test]
    fn a_key_with_surrounding_whitespace_is_trimmed_before_sending() {
        let mut f = StubFetcher::new(200);
        probe_provider_key_with(&mut f, "deepseek", "  sk-ds  ", None);
        assert_eq!(header(&f.calls[0].1, "Authorization"), Some("Bearer sk-ds"));
    }

    #[test]
    fn status_strings_match_the_typescript_union() {
        assert_eq!(KeyProbeStatus::Verified.as_str(), "verified");
        assert_eq!(KeyProbeStatus::Invalid.as_str(), "invalid");
        assert_eq!(KeyProbeStatus::Unverified.as_str(), "unverified");
    }
}
