//! User-supplied (pre-registered) OAuth client support — the "skip-DCR" path
//! (`src/mcp/oauthClient.ts`).
//!
//! The `oauth` method (authProvider.ts / login.ts) normally lets the SDK
//! register a client on the fly via RFC 7591 Dynamic Client Registration (DCR).
//! Some providers — Google's remote MCP servers most notably — REJECT DCR
//! outright ("Incompatible auth server: does not support dynamic client
//! registration"). For those, the user pre-registers an OAuth client in the
//! provider's console and downloads a `credentials.json`. We ingest that once,
//! store the client_id / client_secret in the persona vault, and the provider
//! hands them straight to the SDK — which then SKIPS registration entirely
//! (auth.js: DCR only runs when `provider.clientInformation()` returns
//! undefined).
//!
//! This module is pure parsing/shaping: no vault, no network, no SDK calls. The
//! CLI (`mcp add --client-file`) does the vault write; login.ts consumes it.
//!
//! Note: serde_json's default map sorts keys, so `to_client_information`'s
//! object serialises with sorted keys rather than the TypeScript insertion
//! order (client_id, redirect_uris, grant_types, response_types,
//! token_endpoint_auth_method, client_secret).

use serde_json::{json, Map, Value};

/// The two fields we extract from a downloaded OAuth-client credentials file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedOAuthClient {
    pub client_id: String,
    /// Absent for "public"/installed clients that ship no secret.
    pub client_secret: Option<String>,
}

/// Parse a Google Cloud "OAuth client" `credentials.json`. Google wraps the
/// client under `installed` (Desktop-app type) or `web` (Web-app type); some
/// tools export a flat object. We accept all three, and any provider whose
/// download uses the same client_id/client_secret shape — this is not
/// Google-specific, it just matches the common console-download format.
pub fn parse_oauth_client_file(raw: &str) -> Result<ParsedOAuthClient, String> {
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|e| format!("credentials file is not valid JSON: {e}"))?;
    let obj = match &parsed {
        Value::Object(m) => m,
        _ => {
            return Err(
                "credentials file must be a JSON object (an OAuth client download)".to_string(),
            )
        }
    };
    // `obj.installed ?? obj.web ?? obj`: `??` only skips null/undefined, so a
    // present-but-non-object section is the error below, not a fall-through.
    let non_null = |key: &str| obj.get(key).filter(|v| !v.is_null());
    let inner_raw = non_null("installed")
        .or_else(|| non_null("web"))
        .unwrap_or(&parsed);
    let inner = match inner_raw {
        Value::Object(m) => m,
        _ => {
            return Err("credentials file: 'installed'/'web' section must be an object".to_string())
        }
    };

    let client_id = match inner.get("client_id") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        _ => {
            return Err(
                "credentials file has no client_id — expected a downloaded OAuth client JSON \
                 (Google Cloud Console → Credentials → OAuth client ID → Download JSON)"
                    .to_string(),
            )
        }
    };
    let client_secret = match inner.get("client_secret") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    };

    Ok(ParsedOAuthClient {
        client_id,
        client_secret,
    })
}

/// Shape a `ParsedOAuthClient` into the `OAuthClientInformationFull` the SDK
/// expects back from `provider.clientInformation()`. Returning this
/// (non-undefined) is exactly what makes the SDK skip DCR.
///
/// - `redirect_uris` is left empty on purpose: the SDK drives the authorization
///   request from `provider.redirectUrl` (the live loopback listener), not from
///   this field, so we don't pin a port here.
/// - `token_endpoint_auth_method` picks how the token exchange authenticates:
///   a confidential client (has a secret) uses `client_secret_post`; a public
///   client uses `none`. `selectClientAuthMethod()` in the SDK honours this.
pub fn to_client_information(parsed: &ParsedOAuthClient) -> Value {
    let mut info = Map::new();
    info.insert("client_id".into(), Value::String(parsed.client_id.clone()));
    info.insert("redirect_uris".into(), json!([]));
    info.insert(
        "grant_types".into(),
        json!(["authorization_code", "refresh_token"]),
    );
    info.insert("response_types".into(), json!(["code"]));
    info.insert(
        "token_endpoint_auth_method".into(),
        Value::String(
            if parsed.client_secret.is_some() {
                "client_secret_post"
            } else {
                "none"
            }
            .to_string(),
        ),
    );
    if let Some(secret) = &parsed.client_secret {
        info.insert("client_secret".into(), Value::String(secret.clone()));
    }
    Value::Object(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_google_installed_client() {
        let raw = r#"{
            "installed": {
                "client_id": "cid-123.apps.googleusercontent.com",
                "client_secret": "GOCSPX-secret",
                "redirect_uris": ["http://localhost"]
            }
        }"#;
        let parsed = parse_oauth_client_file(raw).unwrap();
        assert_eq!(parsed.client_id, "cid-123.apps.googleusercontent.com");
        assert_eq!(parsed.client_secret.as_deref(), Some("GOCSPX-secret"));
    }

    #[test]
    fn parses_a_google_web_client_and_a_flat_object() {
        let web =
            parse_oauth_client_file(r#"{"web":{"client_id":"w","client_secret":"s"}}"#).unwrap();
        assert_eq!(web.client_id, "w");
        assert_eq!(web.client_secret.as_deref(), Some("s"));

        let flat = parse_oauth_client_file(r#"{"client_id":"f"}"#).unwrap();
        assert_eq!(flat.client_id, "f");
        assert_eq!(flat.client_secret, None);
    }

    #[test]
    fn installed_wins_over_web_and_null_falls_through() {
        let both =
            parse_oauth_client_file(r#"{"installed":{"client_id":"a"},"web":{"client_id":"b"}}"#)
                .unwrap();
        assert_eq!(both.client_id, "a");

        let null_installed =
            parse_oauth_client_file(r#"{"installed":null,"web":{"client_id":"b"}}"#).unwrap();
        assert_eq!(null_installed.client_id, "b");
    }

    #[test]
    fn a_public_client_has_no_secret() {
        let parsed =
            parse_oauth_client_file(r#"{"installed":{"client_id":"pub","client_secret":"   "}}"#)
                .unwrap();
        assert_eq!(parsed.client_id, "pub");
        assert_eq!(parsed.client_secret, None);
    }

    #[test]
    fn invalid_json_names_the_credentials_file() {
        let err = parse_oauth_client_file("{not json").unwrap_err();
        assert!(
            err.starts_with("credentials file is not valid JSON: "),
            "{err}"
        );
    }

    #[test]
    fn non_object_documents_are_rejected() {
        for raw in ["[]", "null", "\"text\"", "3"] {
            let err = parse_oauth_client_file(raw).unwrap_err();
            assert_eq!(
                err,
                "credentials file must be a JSON object (an OAuth client download)"
            );
        }
    }

    #[test]
    fn a_non_object_section_is_rejected_not_skipped() {
        let err =
            parse_oauth_client_file(r#"{"installed":"oops","web":{"client_id":"b"}}"#).unwrap_err();
        assert_eq!(
            err,
            "credentials file: 'installed'/'web' section must be an object"
        );
        let err = parse_oauth_client_file(r#"{"web":[1,2]}"#).unwrap_err();
        assert_eq!(
            err,
            "credentials file: 'installed'/'web' section must be an object"
        );
    }

    #[test]
    fn missing_or_blank_client_id_is_rejected() {
        for raw in [
            r#"{"installed":{}}"#,
            r#"{"installed":{"client_id":""}}"#,
            r#"{"installed":{"client_id":"  "}}"#,
            r#"{"installed":{"client_id":42}}"#,
        ] {
            let err = parse_oauth_client_file(raw).unwrap_err();
            assert!(
                err.starts_with("credentials file has no client_id — "),
                "{err}"
            );
        }
    }

    #[test]
    fn confidential_client_shapes_to_client_secret_post() {
        let parsed = ParsedOAuthClient {
            client_id: "cid".into(),
            client_secret: Some("sec".into()),
        };
        let info = to_client_information(&parsed);
        assert_eq!(info["client_id"], "cid");
        assert_eq!(info["client_secret"], "sec");
        assert_eq!(info["token_endpoint_auth_method"], "client_secret_post");
        assert_eq!(info["redirect_uris"], json!([]));
        assert_eq!(
            info["grant_types"],
            json!(["authorization_code", "refresh_token"])
        );
        assert_eq!(info["response_types"], json!(["code"]));
    }

    #[test]
    fn public_client_shapes_to_none_without_a_secret() {
        let parsed = ParsedOAuthClient {
            client_id: "cid".into(),
            client_secret: None,
        };
        let info = to_client_information(&parsed);
        assert_eq!(info["token_endpoint_auth_method"], "none");
        assert!(info.get("client_secret").is_none());
        assert_eq!(
            info.as_object().unwrap().len(),
            5,
            "public client info carries exactly the five fields"
        );
    }
}
