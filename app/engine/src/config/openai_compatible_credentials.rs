//! Finding the credential for an OpenAI-compatible endpoint
//! (`src/lib/openAICompatibleCredentials.ts`, and the credential-name helpers
//! it borrows from `src/lib/voice.ts`).
//!
//! One endpoint credential can come from several vault names: the name the
//! voice endpoint was configured with, the shared embeddings name, the
//! endpoint-native name (`PHANTOMBOT_OPENAI_API_KEY` for OpenAI,
//! `OPENROUTER_API_KEY` for OpenRouter) and the generic fallback. Reads only
//! the requested persona's vault (through the injected lookup) and never
//! returns a value for the caller to log unnecessarily: the value is returned
//! only so the caller can write it to its own slot.

use crate::js::trim;

/// `ENV_KEY_FOR_PROVIDER["openai-compatible"]` (`src/lib/voice.ts`).
pub const ENV_OPENAI_COMPATIBLE_API_KEY: &str = "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY";
/// `openAICompatibleKeyEnv` for `api.openai.com`.
pub const OPENAI_API_KEY_ENV: &str = "PHANTOMBOT_OPENAI_API_KEY";
/// `openAICompatibleKeyEnv` for `openrouter.ai`.
pub const OPENROUTER_API_KEY_ENV: &str = "OPENROUTER_API_KEY";

/// A credential found for an OpenAI-compatible endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredOpenAICompatibleCredential {
    pub name: String,
    pub value: String,
    /// Found only in legacy/current config and must be copied into the vault.
    pub needs_write: bool,
}

/// The resolved voice section the lookup consults
/// (`config.voice?.openaiCompatible`), when the voice provider is
/// `openai-compatible`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceEndpointConfig<'a> {
    pub base_url: &'a str,
    pub key_env: &'a str,
}

/// The resolved embeddings section the lookup consults
/// (`config.embeddings`, when `provider === "openai-compatible"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddingsEndpointConfig<'a> {
    pub provider: Option<&'a str>,
    pub base_url: &'a str,
    pub api_key: Option<&'a str>,
}

/// `normalizeOpenAICompatibleBaseUrl`: JS `trim()` then strip trailing `/`.
pub fn normalize_openai_compatible_base_url(value: &str) -> String {
    trim(value).trim_end_matches('/').to_string()
}

/// The hostname of an `http`/`https` URL, as WHATWG `new URL(...).hostname`
/// answers it (`None` when it does not parse). Lowercased, userinfo stripped,
/// port stripped, IPv6 kept in brackets.
fn url_hostname(url: &str) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        &url["https://".len()..]
    } else if lower.starts_with("http://") {
        &url["http://".len()..]
    } else {
        return None;
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let hostport = match authority.rfind('@') {
        Some(i) => &authority[i + 1..],
        None => authority,
    };
    if hostport.is_empty() {
        return None;
    }
    let host = if let Some(stripped) = hostport.strip_prefix('[') {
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

/// `openAICompatibleProviderLabel`: the display label for an endpoint's host.
pub fn openai_compatible_provider_label(base_url: &str) -> &'static str {
    let host = url_hostname(&normalize_openai_compatible_base_url(base_url));
    match host.as_deref() {
        Some("api.openai.com") => "OpenAI",
        Some("openrouter.ai") => "OpenRouter",
        _ => "OpenAI-compatible endpoint",
    }
}

/// `openAICompatibleKeyEnv`: the preferred vault name for a newly entered
/// endpoint credential.
pub fn openai_compatible_key_env(base_url: &str) -> &'static str {
    label_key_env(openai_compatible_provider_label(base_url))
}

fn label_key_env(label: &str) -> &'static str {
    match label {
        "OpenAI" => OPENAI_API_KEY_ENV,
        "OpenRouter" => OPENROUTER_API_KEY_ENV,
        _ => ENV_OPENAI_COMPATIBLE_API_KEY,
    }
}

/// `openAICompatibleCredentialCandidates`: candidate vault names, ordered
/// from the endpoint-native name to generic, deduplicated in first-seen order.
pub fn openai_compatible_credential_candidates(base_url: &str) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = vec![];
    for name in [
        openai_compatible_key_env(base_url),
        ENV_OPENAI_COMPATIBLE_API_KEY,
    ] {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// `findOpenAICompatibleCredential`: find a credential whose configured
/// endpoint matches `base_url`.
///
/// `get_secret` is `getPersonaSecretStrict(config, name, persona)` — the
/// persona's own vault value, opening an existing vault only. The lookup never
/// logs the value.
pub fn find_openai_compatible_credential(
    voice: Option<&VoiceEndpointConfig<'_>>,
    embeddings: Option<&EmbeddingsEndpointConfig<'_>>,
    base_url: &str,
    mut get_secret: impl FnMut(&str) -> Option<String>,
) -> Option<StoredOpenAICompatibleCredential> {
    let normalized = normalize_openai_compatible_base_url(base_url);
    let mut names: Vec<&str> = openai_compatible_credential_candidates(&normalized);
    if let Some(voice) = voice {
        if normalize_openai_compatible_base_url(voice.base_url) == normalized {
            names.insert(0, voice.key_env);
        }
    }
    let embeddings_openai_compatible =
        embeddings.filter(|e| e.provider == Some("openai-compatible"));
    if let Some(embedding) = embeddings_openai_compatible {
        if normalize_openai_compatible_base_url(embedding.base_url) == normalized {
            names.insert(0, ENV_OPENAI_COMPATIBLE_API_KEY);
        }
    }
    // `new Set(names)` — dedupe keeping the first (most specific) position.
    let mut seen: Vec<&str> = vec![];
    for name in names {
        if seen.contains(&name) {
            continue;
        }
        seen.push(name);
        if let Some(value) = get_secret(name) {
            if !value.is_empty() {
                return Some(StoredOpenAICompatibleCredential {
                    name: name.to_string(),
                    value,
                    needs_write: false,
                });
            }
        }
    }
    // Legacy/current config: the embeddings section's own apiKey, which must
    // then be copied into the vault under the shared name.
    if let Some(embedding) = embeddings_openai_compatible {
        if let Some(api_key) = embedding.api_key {
            if !api_key.is_empty()
                && normalize_openai_compatible_base_url(embedding.base_url) == normalized
            {
                return Some(StoredOpenAICompatibleCredential {
                    name: ENV_OPENAI_COMPATIBLE_API_KEY.to_string(),
                    value: api_key.to_string(),
                    needs_write: true,
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_like_the_ts_helper() {
        assert_eq!(
            normalize_openai_compatible_base_url("  https://api.openai.com/v1/// "),
            "https://api.openai.com/v1"
        );
        assert_eq!(normalize_openai_compatible_base_url("http://x"), "http://x");
        assert_eq!(normalize_openai_compatible_base_url(""), "");
    }

    #[test]
    fn provider_labels_match_the_host() {
        assert_eq!(
            openai_compatible_provider_label("https://api.openai.com/v1"),
            "OpenAI"
        );
        assert_eq!(
            openai_compatible_provider_label("  https://API.OPENAI.COM/v1/ "),
            "OpenAI"
        );
        assert_eq!(
            openai_compatible_provider_label("https://api.openai.com:443/v1"),
            "OpenAI"
        );
        assert_eq!(
            openai_compatible_provider_label("https://openrouter.ai/api/v1"),
            "OpenRouter"
        );
        assert_eq!(
            openai_compatible_provider_label("http://localhost:11434/v1"),
            "OpenAI-compatible endpoint"
        );
        assert_eq!(
            openai_compatible_provider_label("not a url"),
            "OpenAI-compatible endpoint"
        );
        assert_eq!(
            openai_compatible_provider_label(""),
            "OpenAI-compatible endpoint"
        );
        assert_eq!(
            openai_compatible_provider_label("https://user@api.openai.com/v1"),
            "OpenAI"
        );
        assert_eq!(
            openai_compatible_provider_label("https://[::1]:8080/v1"),
            "OpenAI-compatible endpoint"
        );
    }

    #[test]
    fn key_env_and_candidates_follow_the_host() {
        assert_eq!(
            openai_compatible_key_env("https://api.openai.com/v1"),
            OPENAI_API_KEY_ENV
        );
        assert_eq!(
            openai_compatible_key_env("https://openrouter.ai/api/v1"),
            OPENROUTER_API_KEY_ENV
        );
        assert_eq!(
            openai_compatible_key_env("https://my-host.example/v1"),
            ENV_OPENAI_COMPATIBLE_API_KEY
        );
        assert_eq!(
            openai_compatible_credential_candidates("https://api.openai.com/v1"),
            vec![OPENAI_API_KEY_ENV, ENV_OPENAI_COMPATIBLE_API_KEY]
        );
        assert_eq!(
            openai_compatible_credential_candidates("https://openrouter.ai/api/v1"),
            vec![OPENROUTER_API_KEY_ENV, ENV_OPENAI_COMPATIBLE_API_KEY]
        );
        // Deduped: a custom host's env name IS the generic one.
        assert_eq!(
            openai_compatible_credential_candidates("https://my-host.example/v1"),
            vec![ENV_OPENAI_COMPATIBLE_API_KEY]
        );
    }

    #[test]
    fn finds_the_native_name_for_openai_and_openrouter() {
        let tried = std::cell::RefCell::new(vec![]);
        let got = find_openai_compatible_credential(None, None, "https://api.openai.com/v1", |n| {
            tried.borrow_mut().push(n.to_string());
            if n == OPENAI_API_KEY_ENV {
                Some("sk-openai".into())
            } else {
                None
            }
        });
        assert_eq!(
            got,
            Some(StoredOpenAICompatibleCredential {
                name: OPENAI_API_KEY_ENV.into(),
                value: "sk-openai".into(),
                needs_write: false,
            })
        );
        assert_eq!(*tried.borrow(), vec![OPENAI_API_KEY_ENV.to_string()]);

        let got =
            find_openai_compatible_credential(None, None, "https://openrouter.ai/api/v1", |n| {
                (n == OPENROUTER_API_KEY_ENV).then(|| "sk-or".into())
            });
        assert_eq!(got.unwrap().name, OPENROUTER_API_KEY_ENV);
    }

    #[test]
    fn falls_back_to_the_generic_name_for_custom_hosts() {
        let tried = std::cell::RefCell::new(vec![]);
        let got = find_openai_compatible_credential(None, None, "https://llm.internal/v1/", |n| {
            tried.borrow_mut().push(n.to_string());
            (n == ENV_OPENAI_COMPATIBLE_API_KEY).then(|| "sk-local".into())
        });
        let got = got.unwrap();
        assert_eq!(got.name, ENV_OPENAI_COMPATIBLE_API_KEY);
        assert!(!got.needs_write);
        assert_eq!(
            *tried.borrow(),
            vec![ENV_OPENAI_COMPATIBLE_API_KEY.to_string()]
        );
    }

    #[test]
    fn an_empty_secret_is_not_a_credential() {
        let got =
            find_openai_compatible_credential(None, None, "https://api.openai.com/v1", |_| {
                Some(String::new())
            });
        assert_eq!(got, None);
    }

    #[test]
    fn tries_the_voice_key_env_first_when_the_endpoint_matches() {
        let tried = std::cell::RefCell::new(vec![]);
        let voice = VoiceEndpointConfig {
            base_url: "https://api.openai.com/v1/",
            key_env: "MY_VOICE_KEY",
        };
        let got = find_openai_compatible_credential(
            Some(&voice),
            None,
            "https://api.openai.com/v1",
            |n| {
                tried.borrow_mut().push(n.to_string());
                (n == "MY_VOICE_KEY").then(|| "sk-voice".into())
            },
        );
        let got = got.unwrap();
        assert_eq!(got.name, "MY_VOICE_KEY");
        assert_eq!(*tried.borrow(), vec!["MY_VOICE_KEY".to_string()]);
    }

    #[test]
    fn a_voice_endpoint_on_another_host_does_not_change_the_order() {
        let voice = VoiceEndpointConfig {
            base_url: "https://other.example/v1",
            key_env: "MY_VOICE_KEY",
        };
        let tried = std::cell::RefCell::new(vec![]);
        let _ = find_openai_compatible_credential(
            Some(&voice),
            None,
            "https://api.openai.com/v1",
            |n| {
                tried.borrow_mut().push(n.to_string());
                None
            },
        );
        assert_eq!(
            *tried.borrow(),
            vec![
                OPENAI_API_KEY_ENV.to_string(),
                ENV_OPENAI_COMPATIBLE_API_KEY.to_string()
            ]
        );
    }

    #[test]
    fn embeddings_take_the_front_and_the_voice_name_stays_second() {
        let voice = VoiceEndpointConfig {
            base_url: "https://api.openai.com/v1",
            key_env: "MY_VOICE_KEY",
        };
        let embeddings = EmbeddingsEndpointConfig {
            provider: Some("openai-compatible"),
            base_url: "https://api.openai.com/v1",
            api_key: None,
        };
        let tried = std::cell::RefCell::new(vec![]);
        let _ = find_openai_compatible_credential(
            Some(&voice),
            Some(&embeddings),
            "https://api.openai.com/v1",
            |n| {
                tried.borrow_mut().push(n.to_string());
                None
            },
        );
        // TS unshifts voice first, then embeddings — deduped.
        assert_eq!(
            *tried.borrow(),
            vec![
                ENV_OPENAI_COMPATIBLE_API_KEY.to_string(),
                "MY_VOICE_KEY".to_string(),
                OPENAI_API_KEY_ENV.to_string(),
            ]
        );
    }

    #[test]
    fn embeddings_only_apply_when_the_provider_is_openai_compatible() {
        let embeddings = EmbeddingsEndpointConfig {
            provider: Some("gemini"),
            base_url: "https://api.openai.com/v1",
            api_key: Some("sk-legacy"),
        };
        let tried = std::cell::RefCell::new(vec![]);
        let got = find_openai_compatible_credential(
            None,
            Some(&embeddings),
            "https://api.openai.com/v1",
            |n| {
                tried.borrow_mut().push(n.to_string());
                None
            },
        );
        assert_eq!(got, None);
        assert_eq!(
            *tried.borrow(),
            vec![
                OPENAI_API_KEY_ENV.to_string(),
                ENV_OPENAI_COMPATIBLE_API_KEY.to_string()
            ]
        );
    }

    #[test]
    fn legacy_embeddings_api_key_is_returned_with_needs_write() {
        let embeddings = EmbeddingsEndpointConfig {
            provider: Some("openai-compatible"),
            base_url: "https://api.openai.com/v1/",
            api_key: Some("sk-legacy"),
        };
        let got = find_openai_compatible_credential(
            None,
            Some(&embeddings),
            "https://api.openai.com/v1",
            |_| None,
        );
        assert_eq!(
            got,
            Some(StoredOpenAICompatibleCredential {
                name: ENV_OPENAI_COMPATIBLE_API_KEY.into(),
                value: "sk-legacy".into(),
                needs_write: true,
            })
        );
    }

    #[test]
    fn a_vault_value_wins_over_the_legacy_embeddings_api_key() {
        let embeddings = EmbeddingsEndpointConfig {
            provider: Some("openai-compatible"),
            base_url: "https://api.openai.com/v1",
            api_key: Some("sk-legacy"),
        };
        let got = find_openai_compatible_credential(
            None,
            Some(&embeddings),
            "https://api.openai.com/v1",
            |n| (n == ENV_OPENAI_COMPATIBLE_API_KEY).then(|| "sk-vault".into()),
        );
        let got = got.unwrap();
        assert_eq!(got.value, "sk-vault");
        assert!(!got.needs_write);
    }

    #[test]
    fn legacy_embeddings_key_for_a_different_endpoint_is_ignored() {
        let embeddings = EmbeddingsEndpointConfig {
            provider: Some("openai-compatible"),
            base_url: "https://other.example/v1",
            api_key: Some("sk-legacy"),
        };
        let got = find_openai_compatible_credential(
            None,
            Some(&embeddings),
            "https://api.openai.com/v1",
            |_| None,
        );
        assert_eq!(got, None);
    }

    #[test]
    fn an_empty_legacy_key_is_not_returned() {
        let embeddings = EmbeddingsEndpointConfig {
            provider: Some("openai-compatible"),
            base_url: "https://api.openai.com/v1",
            api_key: Some(""),
        };
        let got = find_openai_compatible_credential(
            None,
            Some(&embeddings),
            "https://api.openai.com/v1",
            |_| None,
        );
        assert_eq!(got, None);
    }
}
