//! The "bring your own endpoint" Pi providers (`src/lib/piCustomProvider.ts`).
//!
//! Two providers whose endpoint is the operator's choice, not a catalogue's:
//!
//!   - `openai-compatible` — any server speaking the OpenAI Chat Completions
//!     API (vLLM, Ollama, llama.cpp, LM Studio, LocalAI, a proxy);
//!   - `phantomops` — the PhantomOps gateway, keyed with the user's personal
//!     API token (`pok_…`), where `phantomops/auto` runs the full phantom
//!     server-side.
//!
//! The endpoint lives in the routing table's `base_url`, which is where the
//! native engine reads it. TypeScript also registered it in pi's `models.json`.

/// Provider ids, as `pi --provider` sees them.
pub const OPENAI_COMPATIBLE_PROVIDER: &str = "openai-compatible";
pub const PHANTOOPS_PROVIDER: &str = "phantomops";

/// The provider's native env var, for host pi and the key probe.
pub const OPENAI_COMPATIBLE_KEY_ENV: &str = "OPENAI_COMPATIBLE_API_KEY";
pub const PHANTOOPS_KEY_ENV: &str = "PHANTOOPS_API_KEY";

/// PhantomOps' gateway base URL — an OpenAI-shaped `/api/v1` root serving
/// `POST /chat/completions` and `GET /models`.
pub const PHANTOOPS_DEFAULT_BASE_URL: &str = "https://phantomops.app/api/v1";

/// The model that runs the FULL phantom server-side. Provider default.
pub const PHANTOOPS_AUTO_MODEL: &str = "phantomops/auto";

/// What a request to an UNAUTHENTICATED endpoint carries as its key.
pub const NO_KEY_PLACEHOLDER: &str = "no-key-required";

/// One custom provider's fixed description (`CustomProviderSpec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomProviderSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub key_env: &'static str,
    /// Does the operator have to supply a base URL? true for openai-compatible,
    /// false for PhantomOps (the gateway endpoint is its default).
    pub needs_base_url: bool,
    pub default_base_url: Option<&'static str>,
    pub default_model: Option<&'static str>,
    pub key_label: &'static str,
    pub hint: &'static str,
}

pub const CUSTOM_PROVIDERS: &[CustomProviderSpec] = &[
    CustomProviderSpec {
        id: OPENAI_COMPATIBLE_PROVIDER,
        label: "OpenAI-Compatible (self-hosted)",
        key_env: OPENAI_COMPATIBLE_KEY_ENV,
        needs_base_url: true,
        default_base_url: None,
        default_model: None,
        key_label: "API key for your endpoint (blank is allowed for an unauthenticated server)",
        hint: "vLLM, Ollama, llama.cpp, LM Studio, LocalAI — you give the base URL",
    },
    CustomProviderSpec {
        id: PHANTOOPS_PROVIDER,
        label: "PhantomOps",
        key_env: PHANTOOPS_KEY_ENV,
        needs_base_url: false,
        default_base_url: Some(PHANTOOPS_DEFAULT_BASE_URL),
        default_model: Some(PHANTOOPS_AUTO_MODEL),
        key_label: "PhantomOps personal API token (pok_…)",
        hint: "your personal token — runs your full phantom on the gateway",
    },
];

/// The spec for a custom provider id, or `None` for a catalog provider.
pub fn custom_provider_spec(id: Option<&str>) -> Option<&'static CustomProviderSpec> {
    let id = id?;
    CUSTOM_PROVIDERS.iter().find(|p| p.id == id)
}

pub fn is_custom_provider(id: Option<&str>) -> bool {
    custom_provider_spec(id).is_some()
}

/// Custom providers that may legitimately run with NO credential: only the
/// self-hosted OpenAI-compatible server. Deliberately an id check, not "does
/// it need a base URL", so a future provider must opt in explicitly.
pub fn custom_provider_allows_keyless(id: Option<&str>) -> bool {
    custom_provider_spec(id).map(|s| s.id) == Some(OPENAI_COMPATIBLE_PROVIDER)
}

/// Providers whose wizard asks for NO model selector at all (PhantomOps).
pub fn uses_auto_routing(id: Option<&str>) -> bool {
    custom_provider_spec(id).map(|s| s.id) == Some(PHANTOOPS_PROVIDER)
}

/// The stored endpoint a wizard may REUSE for the provider it is configuring.
/// `[harnesses.pi.routing].base_url` belongs to the provider it was configured
/// with, so a provider SWITCH drops it and starts from the new provider's own
/// default (or collects a fresh endpoint).
pub fn stored_base_url_for_provider(
    provider: Option<&str>,
    current_provider: Option<&str>,
    stored_base_url: Option<&str>,
) -> Option<String> {
    if provider.unwrap_or("") != current_provider.unwrap_or("") {
        return None;
    }
    stored_base_url.map(|s| s.to_string())
}

fn has_http_scheme(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Normalise an operator-entered base URL: strip the suffixes pi appends
/// itself (`/chat/completions`, `/completions`, `/models`) and any trailing
/// slash; require an explicit http(s) scheme and a host.
pub fn normalize_base_url(raw: Option<&str>) -> Result<String, String> {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.is_empty() {
        return Err("a base URL is required".to_string());
    }
    if !has_http_scheme(trimmed) {
        return Err(
            "the base URL must start with http:// or https:// (e.g. http://localhost:11434/v1)"
                .to_string(),
        );
    }
    let mut value = trimmed.trim_end_matches('/').to_string();
    for suffix in ["/chat/completions", "/completions", "/models"] {
        if value.to_ascii_lowercase().ends_with(suffix) {
            let cut = value.len() - suffix.len();
            value = value[..cut].trim_end_matches('/').to_string();
            break;
        }
    }
    // `/^https?:\/\/[^/]/i`: a host character right after the scheme.
    let lower = value.to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        &value["https://".len()..]
    } else if lower.starts_with("http://") {
        &value["http://".len()..]
    } else {
        return Err(format!("'{trimmed}' is not a usable base URL"));
    };
    if rest.is_empty() || rest.starts_with('/') {
        return Err(format!("'{trimmed}' is not a usable base URL"));
    }
    Ok(value)
}

/// The hostname of an `http://` URL, the way WHATWG `new URL(...).hostname`
/// answers for the inputs we care about: `None` when it does not parse.
fn http_hostname(url: &str) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("http://") {
        return None;
    }
    let after = &url["http://".len()..];
    let authority_end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let authority = &after[..authority_end];
    let hostport = match authority.rfind('@') {
        Some(i) => &authority[i + 1..],
        None => authority,
    };
    if hostport.is_empty() {
        return None;
    }
    let host = if let Some(stripped) = hostport.strip_prefix('[') {
        // IPv6 literal: keep the brackets like WHATWG hostname does.
        let end = stripped.find(']')?;
        format!("[{}]", &stripped[..end])
    } else {
        match hostport.find(':') {
            Some(i) => hostport[..i].to_string(),
            None => hostport.to_string(),
        }
    };
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// Prompt-copy warning for a plain-`http` endpoint beyond loopback: once a key
/// is configured the wizard sends it as a Bearer header, and plain http puts
/// it on the wire unencrypted. Never blocks and never rewrites the URL.
pub fn plaintext_key_warning(base_url: &str) -> Option<String> {
    if !base_url.to_ascii_lowercase().starts_with("http://") {
        return None;
    }
    let host = http_hostname(base_url)?;
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let loopback = host == "localhost"
        || host.ends_with(".localhost")
        || host == "::1"
        || host.starts_with("127.");
    if loopback {
        return None;
    }
    Some(format!(
        "{base_url} is plain http — an API key sent to it travels unencrypted. Prefer https:// unless this link is trusted."
    ))
}

/// The base URL a custom provider should use, given the operator's stored
/// value. An operator value always wins; PhantomOps falls back to its default;
/// `None` means "not configured yet", never a guess.
pub fn resolve_custom_provider_base_url(id: &str, stored: Option<&str>) -> Option<String> {
    let spec = custom_provider_spec(Some(id))?;
    if let Some(stored) = stored {
        if !stored.trim().is_empty() {
            return normalize_base_url(Some(stored)).ok();
        }
    }
    spec.default_base_url.map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_providers_are_recognised_and_carry_their_own_key_env_var() {
        assert_eq!(
            custom_provider_spec(Some(OPENAI_COMPATIBLE_PROVIDER))
                .unwrap()
                .key_env,
            OPENAI_COMPATIBLE_KEY_ENV
        );
        assert_eq!(
            custom_provider_spec(Some(PHANTOOPS_PROVIDER))
                .unwrap()
                .key_env,
            PHANTOOPS_KEY_ENV
        );
        assert!(is_custom_provider(Some(PHANTOOPS_PROVIDER)));
        assert!(!is_custom_provider(Some("openrouter")));
        assert!(!is_custom_provider(None));
    }

    #[test]
    fn only_phantomops_has_a_default_endpoint_and_a_default_model() {
        let po = custom_provider_spec(Some(PHANTOOPS_PROVIDER)).unwrap();
        assert!(!po.needs_base_url);
        assert_eq!(po.default_base_url, Some(PHANTOOPS_DEFAULT_BASE_URL));
        assert_eq!(po.default_model, Some("phantomops/auto"));
        let oc = custom_provider_spec(Some(OPENAI_COMPATIBLE_PROVIDER)).unwrap();
        assert!(oc.needs_base_url);
        assert_eq!(oc.default_base_url, None);
    }

    #[test]
    fn normalize_keeps_a_clean_endpoint_as_typed() {
        assert_eq!(
            normalize_base_url(Some("http://localhost:11434/v1")),
            Ok("http://localhost:11434/v1".into())
        );
    }

    #[test]
    fn normalize_strips_trailing_slashes() {
        assert_eq!(
            normalize_base_url(Some("http://localhost:11434/v1/")),
            Ok("http://localhost:11434/v1".into())
        );
        assert_eq!(
            normalize_base_url(Some("https://box.lan/v1///")),
            Ok("https://box.lan/v1".into())
        );
    }

    #[test]
    fn normalize_strips_a_pasted_completion_or_models_path() {
        for raw in [
            "https://box.lan/v1/chat/completions",
            "https://box.lan/v1/models/",
            "https://box.lan/v1/completions",
        ] {
            assert_eq!(
                normalize_base_url(Some(raw)),
                Ok("https://box.lan/v1".into()),
                "{raw}"
            );
        }
    }

    #[test]
    fn normalize_requires_an_explicit_scheme() {
        let bare = normalize_base_url(Some("localhost:11434/v1")).unwrap_err();
        assert!(bare.contains("http://"), "{bare}");
        assert!(normalize_base_url(Some("box.lan/v1")).is_err());
    }

    #[test]
    fn normalize_rejects_blank_and_scheme_only_input() {
        assert!(normalize_base_url(None).is_err());
        assert!(normalize_base_url(Some("   ")).is_err());
        assert!(normalize_base_url(Some("https://")).is_err());
    }

    #[test]
    fn https_never_warns() {
        assert_eq!(plaintext_key_warning("https://box.lan/v1"), None);
    }

    #[test]
    fn plain_http_on_loopback_is_fine() {
        assert_eq!(plaintext_key_warning("http://localhost:11434/v1"), None);
        assert_eq!(plaintext_key_warning("http://127.0.0.1:8080/v1"), None);
        assert_eq!(plaintext_key_warning("http://[::1]:8080/v1"), None);
    }

    #[test]
    fn plain_http_beyond_loopback_warns_the_key_travels_unencrypted() {
        let warn = plaintext_key_warning("http://10.0.0.5:8000/v1").unwrap();
        assert!(warn.contains("unencrypted"), "{warn}");
        assert!(plaintext_key_warning("http://inference.example/v1")
            .unwrap()
            .contains("unencrypted"));
    }

    #[test]
    fn an_unparseable_url_warns_nothing() {
        assert_eq!(plaintext_key_warning("not a url"), None);
        assert_eq!(plaintext_key_warning("http://"), None);
    }

    #[test]
    fn resolve_operator_value_wins_over_the_provider_default() {
        assert_eq!(
            resolve_custom_provider_base_url(PHANTOOPS_PROVIDER, Some("https://dev.box/api/v1/")),
            Some("https://dev.box/api/v1".into())
        );
    }

    #[test]
    fn resolve_phantomops_falls_back_to_the_gateway_when_nothing_is_stored() {
        assert_eq!(
            resolve_custom_provider_base_url(PHANTOOPS_PROVIDER, None),
            Some(PHANTOOPS_DEFAULT_BASE_URL.into())
        );
        assert_eq!(
            resolve_custom_provider_base_url(PHANTOOPS_PROVIDER, Some("  ")),
            Some(PHANTOOPS_DEFAULT_BASE_URL.into())
        );
    }

    #[test]
    fn resolve_openai_compatible_has_no_default() {
        assert_eq!(
            resolve_custom_provider_base_url(OPENAI_COMPATIBLE_PROVIDER, None),
            None
        );
    }

    #[test]
    fn resolve_unusable_stored_value_is_unconfigured_never_guessed() {
        assert_eq!(
            resolve_custom_provider_base_url(OPENAI_COMPATIBLE_PROVIDER, Some("localhost:8000")),
            None
        );
    }

    #[test]
    fn resolve_catalog_providers_have_no_base_url_notion() {
        assert_eq!(
            resolve_custom_provider_base_url("openrouter", Some("https://x")),
            None
        );
    }

    #[test]
    fn stored_base_url_is_reused_while_the_provider_is_unchanged() {
        let stored = "http://old-inference.example/v1";
        assert_eq!(
            stored_base_url_for_provider(
                Some(OPENAI_COMPATIBLE_PROVIDER),
                Some(OPENAI_COMPATIBLE_PROVIDER),
                Some(stored)
            ),
            Some(stored.to_string())
        );
    }

    #[test]
    fn stored_base_url_is_dropped_on_a_provider_switch() {
        let stored = "http://old-inference.example/v1";
        let dropped = stored_base_url_for_provider(
            Some(PHANTOOPS_PROVIDER),
            Some(OPENAI_COMPATIBLE_PROVIDER),
            Some(stored),
        );
        assert_eq!(dropped, None);
        assert_eq!(
            resolve_custom_provider_base_url(PHANTOOPS_PROVIDER, dropped.as_deref()),
            Some(PHANTOOPS_DEFAULT_BASE_URL.into())
        );
    }

    #[test]
    fn stored_base_url_is_dropped_switching_away_to_none_or_a_catalogue_provider() {
        let stored = "http://old-inference.example/v1";
        assert_eq!(
            stored_base_url_for_provider(Some(""), Some(OPENAI_COMPATIBLE_PROVIDER), Some(stored)),
            None
        );
        assert_eq!(
            stored_base_url_for_provider(
                Some("openrouter"),
                Some(OPENAI_COMPATIBLE_PROVIDER),
                Some(stored)
            ),
            None
        );
    }

    #[test]
    fn no_provider_before_and_after_counts_as_unchanged() {
        assert_eq!(stored_base_url_for_provider(None, None, None), None);
        assert_eq!(stored_base_url_for_provider(Some(""), None, None), None);
    }

    #[test]
    fn only_the_self_hosted_provider_may_run_keyless() {
        assert!(custom_provider_allows_keyless(Some(
            OPENAI_COMPATIBLE_PROVIDER
        )));
        assert!(!custom_provider_allows_keyless(Some(PHANTOOPS_PROVIDER)));
    }

    #[test]
    fn catalogue_providers_and_no_provider_are_never_keyless() {
        assert!(!custom_provider_allows_keyless(Some("openrouter")));
        assert!(!custom_provider_allows_keyless(None));
        assert!(!custom_provider_allows_keyless(Some("")));
    }

    #[test]
    fn phantomops_uses_auto_routing() {
        assert!(uses_auto_routing(Some(PHANTOOPS_PROVIDER)));
        assert!(!uses_auto_routing(Some(OPENAI_COMPATIBLE_PROVIDER)));
        assert!(!uses_auto_routing(None));
    }
}
