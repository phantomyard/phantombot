//! Vault-backed OAuth client provider for MCP `oauth` servers
//! (`src/mcp/authProvider.ts`).
//!
//! The MCP TypeScript SDK's `OAuthClientProvider` interface is the whole OAuth
//! 2.1 engine: it drives PKCE, RFC 9728 protected-resource-metadata discovery
//! and RFC 7591 dynamic client registration. This module does NOT reimplement
//! any of that. It is exactly the two small things the SDK delegates back out:
//!
//! 1. persistence — where do tokens, the DCR client registration, and the
//!    in-flight PKCE verifier + discovery state live? The per-persona
//!    encrypted vault, so OAuth material is encrypted at rest and travels with
//!    the persona folder, exactly like every other secret.
//! 2. redirect — the authorization URL is recorded for the caller to surface
//!    (the headless/CLI login flow prints it); the callback code is captured
//!    by the loopback listener (`src/mcp/loopback.ts`, R6).
//!
//! Vault row layout under the server's `tokenRef` stem:
//!   `<tokenRef>`                 — OAuthTokens JSON (access + refresh)
//!   `<tokenRef>__CLIENT`         — OAuthClientInformationFull JSON (DCR result)
//!   `<tokenRef>__CLIENT_STATIC`  — user-supplied pre-registered client (skip-DCR)
//!   `<tokenRef>__VERIFIER`       — PKCE code_verifier (in-flight, cleared after use)
//!   `<tokenRef>__DISCOVERY`      — cached OAuthDiscoveryState JSON (latency shortcut)
//!
//! `__CLIENT` vs `__CLIENT_STATIC`: `__CLIENT` holds a client REGISTERED FOR US
//! by the server (DCR) and is disposable — `invalidate_credentials` may wipe it
//! so the SDK re-registers. `__CLIENT_STATIC` holds a client the USER
//! pre-registered in a provider console (Google) and handed us via
//! `mcp add --client-file`; it is DURABLE and never invalidated, so a
//! token-refresh failure re-runs consent WITHOUT falling back to DCR (which
//! the provider would reject). When present it takes precedence, and returning
//! it from `client_information()` is what makes the SDK skip registration
//! entirely.
//!
//! Unrouted until R9 (`mcp login` still hands over to the TypeScript engine
//! today; `mcp add --client-file` writes the static client through this).

use serde_json::{json, Value};

use crate::vault::store::Vault;

/// Suffix appended to a server's `tokenRef` stem for the tokens row (bare stem).
pub const OAUTH_ROW_SUFFIX_TOKENS: &str = "";
/// Suffix for the DCR-registered client row (disposable, invalidatable).
pub const OAUTH_ROW_SUFFIX_CLIENT: &str = "__CLIENT";
/// Suffix for the durable user-supplied client row (skip-DCR).
pub const OAUTH_ROW_SUFFIX_STATIC_CLIENT: &str = "__CLIENT_STATIC";
/// Suffix for the in-flight PKCE code_verifier row.
pub const OAUTH_ROW_SUFFIX_VERIFIER: &str = "__VERIFIER";
/// Suffix for the cached OAuth discovery state row.
pub const OAUTH_ROW_SUFFIX_DISCOVERY: &str = "__DISCOVERY";

/// The default client name advertised in dynamic client registration.
pub const DEFAULT_CLIENT_NAME: &str = "phantombot";

/// The error `codeVerifier()` raises when no PKCE verifier is saved.
pub const MISSING_VERIFIER_ERROR: &str =
    "mcp oauth: no PKCE code_verifier saved — start the login flow again";

/// One of the five vault rows an `oauth` server keeps under its `tokenRef`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthRowKind {
    Tokens,
    Client,
    StaticClient,
    Verifier,
    Discovery,
}

impl OAuthRowKind {
    /// The suffix appended to the `tokenRef` stem (`OAUTH_ROW_SUFFIX`).
    pub fn suffix(self) -> &'static str {
        match self {
            OAuthRowKind::Tokens => OAUTH_ROW_SUFFIX_TOKENS,
            OAuthRowKind::Client => OAUTH_ROW_SUFFIX_CLIENT,
            OAuthRowKind::StaticClient => OAUTH_ROW_SUFFIX_STATIC_CLIENT,
            OAuthRowKind::Verifier => OAUTH_ROW_SUFFIX_VERIFIER,
            OAuthRowKind::Discovery => OAUTH_ROW_SUFFIX_DISCOVERY,
        }
    }

    /// The vault key of this row for a given `tokenRef` stem.
    pub fn key(self, token_ref: &str) -> String {
        oauth_row_key(token_ref, self)
    }
}

/// Vault key of one OAuth row for a `tokenRef` stem.
pub fn oauth_row_key(token_ref: &str, kind: OAuthRowKind) -> String {
    format!("{token_ref}{}", kind.suffix())
}

/// Vault key of the durable user-supplied client row for a given `tokenRef`
/// stem (`staticClientVaultKey`).
pub fn static_client_vault_key(token_ref: &str) -> String {
    oauth_row_key(token_ref, OAuthRowKind::StaticClient)
}

/// The vault surface the provider needs (`Pick<Vault, "get" | "set" | "unset">`).
/// A missing row is `None`; a row that will not decrypt counts as missing.
pub trait OAuthVault {
    fn get(&self, name: &str) -> Option<String>;
    fn set(&mut self, name: &str, value: &str);
    fn unset(&mut self, name: &str);
}

impl OAuthVault for Vault {
    fn get(&self, name: &str) -> Option<String> {
        // A row that fails to decrypt is not a value (same as an unreadable
        // entry in native_key_copy).
        Vault::get(self, name).ok().flatten().and_then(|r| r.ok())
    }

    fn set(&mut self, name: &str, value: &str) {
        let _ = Vault::set(self, name, value);
    }

    fn unset(&mut self, name: &str) {
        let _ = Vault::unset(self, name);
    }
}

/// Persist a user-supplied pre-registered client (from `mcp add --client-file`)
/// into the durable `__CLIENT_STATIC` vault row (`writeStaticClient`). Written
/// once at registration; consumed by `client_information()` at login time.
pub fn write_static_client<V: OAuthVault>(vault: &mut V, token_ref: &str, info: &Value) {
    vault.set(&static_client_vault_key(token_ref), &info.to_string());
}

/// `VaultOAuthOptions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultOAuthOptions {
    /// The server's `tokenRef` stem (from its registry entry).
    pub token_ref: String,
    /// redirect_uri registered with the auth server — the loopback listener URL.
    pub redirect_url: String,
    /// Scopes to request, space-joined into client metadata.
    pub scopes: Option<Vec<String>>,
    /// Client name advertised in DCR. Defaults to `"phantombot"`.
    pub client_name: Option<String>,
}

/// `OAuthClientMetadata` (§2 of RFC 7591) as the SDK sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthClientMetadata {
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    pub grant_types: Vec<String>,
    pub response_types: Vec<String>,
    pub token_endpoint_auth_method: String,
    /// Space-joined scopes; absent when none were configured.
    pub scope: Option<String>,
}

impl OAuthClientMetadata {
    /// The wire JSON object (field names as the SDK serialises them).
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "client_name": self.client_name,
            "redirect_uris": self.redirect_uris,
            "grant_types": self.grant_types,
            "response_types": self.response_types,
            "token_endpoint_auth_method": self.token_endpoint_auth_method,
        });
        if let (Some(map), Some(scope)) = (obj.as_object_mut(), &self.scope) {
            map.insert("scope".to_string(), Value::String(scope.clone()));
        }
        obj
    }
}

/// Scope names accepted by `invalidateCredentials`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialScope {
    All,
    Client,
    Tokens,
    Verifier,
    Discovery,
}

/// Parse a stored JSON row the way TS `JSON.parse` does, failing loudly on a
/// corrupt row (the error names the vault key, never the value).
fn parse_json_row(key: &str, raw: &str) -> Result<Value, String> {
    serde_json::from_str(raw).map_err(|err| format!("vault row {key}: invalid JSON: {err}"))
}

/// OAuthClientProvider whose persistence is the persona vault. Construct one
/// per login/connection with the server's `tokenRef`.
pub struct VaultOAuthClientProvider<'a, V: OAuthVault> {
    vault: &'a mut V,
    opts: VaultOAuthOptions,
    /// The last authorization URL handed to `redirect_to_authorization` — the
    /// headless/CLI default records it so `mcp login` can surface it.
    authorization_url: Option<String>,
}

impl<'a, V: OAuthVault> VaultOAuthClientProvider<'a, V> {
    pub fn new(vault: &'a mut V, opts: VaultOAuthOptions) -> Self {
        Self {
            vault,
            opts,
            authorization_url: None,
        }
    }

    /// The registered redirect_uri (the loopback listener URL).
    pub fn redirect_url(&self) -> &str {
        &self.opts.redirect_url
    }

    /// The client metadata advertised in dynamic client registration.
    pub fn client_metadata(&self) -> OAuthClientMetadata {
        let scopes = self
            .opts
            .scopes
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|s| s.join(" "));
        OAuthClientMetadata {
            client_name: self
                .opts
                .client_name
                .clone()
                .unwrap_or_else(|| DEFAULT_CLIENT_NAME.to_string()),
            redirect_uris: vec![self.opts.redirect_url.clone()],
            grant_types: vec![
                "authorization_code".to_string(),
                "refresh_token".to_string(),
            ],
            response_types: vec!["code".to_string()],
            token_endpoint_auth_method: "none".to_string(),
            scope: scopes,
        }
    }

    /// The client registration the SDK should use.
    ///
    /// Prefers a user-supplied, pre-registered client (skip-DCR). Returning a
    /// value here is precisely what makes the SDK bypass RFC 7591 dynamic
    /// client registration — the fix for providers (Google) that reject DCR.
    /// This durable row survives `invalidate_credentials`, so token-refresh
    /// failures re-run consent instead of attempting DCR again.
    pub fn client_information(&self) -> Result<Option<Value>, String> {
        let static_key = self.row(OAuthRowKind::StaticClient);
        if let Some(raw) = self.vault.get(&static_key) {
            return parse_json_row(&static_key, &raw).map(Some);
        }
        let key = self.row(OAuthRowKind::Client);
        match self.vault.get(&key) {
            Some(raw) => parse_json_row(&key, &raw).map(Some),
            None => Ok(None),
        }
    }

    /// True when a user-supplied pre-registered client is stored (skip-DCR
    /// active).
    pub fn has_static_client(&self) -> bool {
        self.vault
            .get(&self.row(OAuthRowKind::StaticClient))
            .is_some()
    }

    /// Persist the DCR-registered client (`saveClientInformation`).
    pub fn save_client_information(&mut self, info: &Value) {
        self.vault
            .set(&self.row(OAuthRowKind::Client), &info.to_string());
    }

    /// The stored OAuth tokens, if any.
    pub fn tokens(&self) -> Result<Option<Value>, String> {
        let key = self.row(OAuthRowKind::Tokens);
        match self.vault.get(&key) {
            Some(raw) => parse_json_row(&key, &raw).map(Some),
            None => Ok(None),
        }
    }

    /// Persist the tokens and clear the spent single-use verifier.
    pub fn save_tokens(&mut self, tokens: &Value) {
        self.vault
            .set(&self.row(OAuthRowKind::Tokens), &tokens.to_string());
        // The verifier is single-use; once tokens land it is spent.
        self.vault.unset(&self.row(OAuthRowKind::Verifier));
    }

    /// Record the authorization URL issued by the SDK
    /// (`redirectToAuthorization`). The CLI surfaces
    /// [`Self::recorded_authorization_url`] to the operator.
    pub fn redirect_to_authorization(&mut self, authorization_url: &str) {
        self.authorization_url = Some(authorization_url.to_string());
    }

    /// The last recorded authorization URL, if a redirect was issued.
    pub fn recorded_authorization_url(&self) -> Option<&str> {
        self.authorization_url.as_deref()
    }

    /// Persist the in-flight PKCE code_verifier.
    pub fn save_code_verifier(&mut self, code_verifier: &str) {
        self.vault
            .set(&self.row(OAuthRowKind::Verifier), code_verifier);
    }

    /// The saved PKCE code_verifier; a missing one is a loud error (the login
    /// flow must be started again).
    pub fn code_verifier(&self) -> Result<String, String> {
        match self.vault.get(&self.row(OAuthRowKind::Verifier)) {
            Some(v) => Ok(v),
            None => Err(MISSING_VERIFIER_ERROR.to_string()),
        }
    }

    /// Cache the OAuth discovery state (a latency shortcut only).
    pub fn save_discovery_state(&mut self, state: &Value) {
        self.vault
            .set(&self.row(OAuthRowKind::Discovery), &state.to_string());
    }

    /// The cached OAuth discovery state, if any.
    pub fn discovery_state(&self) -> Result<Option<Value>, String> {
        let key = self.row(OAuthRowKind::Discovery);
        match self.vault.get(&key) {
            Some(raw) => parse_json_row(&key, &raw).map(Some),
            None => Ok(None),
        }
    }

    /// Wipe stored OAuth material for the given scope. `staticClient` is NEVER
    /// touched here: the user-supplied client registration is durable.
    pub fn invalidate_credentials(&mut self, scope: CredentialScope) {
        let all = scope == CredentialScope::All;
        if all || scope == CredentialScope::Tokens {
            self.vault.unset(&self.row(OAuthRowKind::Tokens));
        }
        if all || scope == CredentialScope::Client {
            self.vault.unset(&self.row(OAuthRowKind::Client));
        }
        if all || scope == CredentialScope::Verifier {
            self.vault.unset(&self.row(OAuthRowKind::Verifier));
        }
        if all || scope == CredentialScope::Discovery {
            self.vault.unset(&self.row(OAuthRowKind::Discovery));
        }
    }

    fn row(&self, kind: OAuthRowKind) -> String {
        oauth_row_key(&self.opts.token_ref, kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct FakeVault {
        rows: BTreeMap<String, String>,
        sets: usize,
    }

    impl OAuthVault for FakeVault {
        fn get(&self, name: &str) -> Option<String> {
            self.rows.get(name).cloned()
        }
        fn set(&mut self, name: &str, value: &str) {
            self.sets += 1;
            self.rows.insert(name.to_string(), value.to_string());
        }
        fn unset(&mut self, name: &str) {
            self.rows.remove(name);
        }
    }

    fn opts() -> VaultOAuthOptions {
        VaultOAuthOptions {
            token_ref: "mcp_github".to_string(),
            redirect_url: "http://127.0.0.1:4444/callback".to_string(),
            scopes: None,
            client_name: None,
        }
    }

    fn provider(vault: &mut FakeVault) -> VaultOAuthClientProvider<'_, FakeVault> {
        VaultOAuthClientProvider::new(vault, opts())
    }

    #[test]
    fn row_suffixes_match_the_ts_layout() {
        assert_eq!(OAUTH_ROW_SUFFIX_TOKENS, "");
        assert_eq!(OAUTH_ROW_SUFFIX_CLIENT, "__CLIENT");
        assert_eq!(OAUTH_ROW_SUFFIX_STATIC_CLIENT, "__CLIENT_STATIC");
        assert_eq!(OAUTH_ROW_SUFFIX_VERIFIER, "__VERIFIER");
        assert_eq!(OAUTH_ROW_SUFFIX_DISCOVERY, "__DISCOVERY");
    }

    #[test]
    fn row_keys_are_the_stem_plus_suffix() {
        assert_eq!(oauth_row_key("t", OAuthRowKind::Tokens), "t");
        assert_eq!(oauth_row_key("t", OAuthRowKind::Client), "t__CLIENT");
        assert_eq!(
            oauth_row_key("t", OAuthRowKind::StaticClient),
            "t__CLIENT_STATIC"
        );
        assert_eq!(oauth_row_key("t", OAuthRowKind::Verifier), "t__VERIFIER");
        assert_eq!(oauth_row_key("t", OAuthRowKind::Discovery), "t__DISCOVERY");
        assert_eq!(static_client_vault_key("t"), "t__CLIENT_STATIC");
        assert_eq!(OAuthRowKind::Verifier.key("t"), "t__VERIFIER");
    }

    #[test]
    fn client_metadata_defaults_match_the_ts_shape() {
        let mut vault = FakeVault::default();
        let p = provider(&mut vault);
        let meta = p.client_metadata();
        assert_eq!(meta.client_name, "phantombot");
        assert_eq!(meta.redirect_uris, vec!["http://127.0.0.1:4444/callback"]);
        assert_eq!(
            meta.grant_types,
            vec!["authorization_code", "refresh_token"]
        );
        assert_eq!(meta.response_types, vec!["code"]);
        assert_eq!(meta.token_endpoint_auth_method, "none");
        assert_eq!(meta.scope, None);
        assert_eq!(p.redirect_url(), "http://127.0.0.1:4444/callback");
    }

    #[test]
    fn client_metadata_joins_scopes_and_uses_the_custom_name() {
        let mut vault = FakeVault::default();
        let mut o = opts();
        o.client_name = Some("my-client".to_string());
        o.scopes = Some(vec!["read".to_string(), "write".to_string()]);
        let p = VaultOAuthClientProvider::new(&mut vault, o);
        let meta = p.client_metadata();
        assert_eq!(meta.client_name, "my-client");
        assert_eq!(meta.scope.as_deref(), Some("read write"));
        let json = meta.to_json();
        assert_eq!(json["scope"], "read write");
        assert_eq!(json["client_name"], "my-client");
        assert_eq!(json["token_endpoint_auth_method"], "none");
    }

    #[test]
    fn empty_scopes_omit_the_scope_field() {
        let mut vault = FakeVault::default();
        let mut o = opts();
        o.scopes = Some(vec![]);
        let p = VaultOAuthClientProvider::new(&mut vault, o);
        let meta = p.client_metadata();
        assert_eq!(meta.scope, None);
        assert!(meta.to_json().get("scope").is_none());
    }

    #[test]
    fn client_information_is_none_without_any_row() {
        let mut vault = FakeVault::default();
        let p = provider(&mut vault);
        assert_eq!(p.client_information().unwrap(), None);
        assert!(!p.has_static_client());
    }

    #[test]
    fn save_client_information_round_trips_into_the_client_row() {
        let mut vault = FakeVault::default();
        let mut p = provider(&mut vault);
        let info = json!({"client_id": "abc", "client_secret": "s"});
        p.save_client_information(&info);
        assert_eq!(p.client_information().unwrap(), Some(info.clone()));
        assert_eq!(
            vault.rows.get("mcp_github__CLIENT"),
            Some(&info.to_string())
        );
    }

    #[test]
    fn the_static_client_takes_precedence_over_the_dcr_client() {
        let mut vault = FakeVault::default();
        {
            let mut p = provider(&mut vault);
            p.save_client_information(&json!({"client_id": "dcr"}));
        }
        write_static_client(&mut vault, "mcp_github", &json!({"client_id": "static"}));
        {
            let p = provider(&mut vault);
            assert!(p.has_static_client());
            let info = p.client_information().unwrap().unwrap();
            assert_eq!(info["client_id"], "static");
        }
        assert_eq!(
            vault.rows.get(&static_client_vault_key("mcp_github")),
            Some(&json!({"client_id": "static"}).to_string())
        );
    }

    #[test]
    fn tokens_round_trip_and_saving_tokens_clears_the_verifier() {
        let mut vault = FakeVault::default();
        let mut p = provider(&mut vault);
        assert_eq!(p.tokens().unwrap(), None);
        p.save_code_verifier("verifier-1");
        assert_eq!(p.code_verifier().unwrap(), "verifier-1");
        let tokens = json!({"access_token": "a", "refresh_token": "r"});
        p.save_tokens(&tokens);
        assert_eq!(p.tokens().unwrap(), Some(tokens.clone()));
        assert_eq!(p.code_verifier().unwrap_err(), MISSING_VERIFIER_ERROR);
        drop(p);
        assert_eq!(vault.rows.get("mcp_github"), Some(&tokens.to_string()));
        assert!(!vault.rows.contains_key("mcp_github__VERIFIER"));
        let p = provider(&mut vault);
        assert_eq!(p.code_verifier().unwrap_err(), MISSING_VERIFIER_ERROR);
    }

    #[test]
    fn code_verifier_without_a_saved_verifier_is_a_loud_error() {
        let mut vault = FakeVault::default();
        let p = provider(&mut vault);
        assert_eq!(
            p.code_verifier().unwrap_err(),
            "mcp oauth: no PKCE code_verifier saved — start the login flow again"
        );
    }

    #[test]
    fn discovery_state_round_trips() {
        let mut vault = FakeVault::default();
        let mut p = provider(&mut vault);
        assert_eq!(p.discovery_state().unwrap(), None);
        let state = json!({"authorizationServerMetadata": {"issuer": "https://x"}});
        p.save_discovery_state(&state);
        assert_eq!(p.discovery_state().unwrap(), Some(state));
    }

    #[test]
    fn redirect_to_authorization_records_the_url() {
        let mut vault = FakeVault::default();
        let mut p = provider(&mut vault);
        assert_eq!(p.recorded_authorization_url(), None);
        p.redirect_to_authorization("https://auth.example/authorize?x=1");
        assert_eq!(
            p.recorded_authorization_url(),
            Some("https://auth.example/authorize?x=1")
        );
    }

    #[test]
    fn invalidate_all_wipes_the_four_ephemeral_rows_but_keeps_the_static_client() {
        let mut vault = FakeVault::default();
        {
            let mut p = provider(&mut vault);
            p.save_tokens(&json!({"access_token": "a"}));
            p.save_client_information(&json!({"client_id": "dcr"}));
            p.save_code_verifier("v");
            p.save_discovery_state(&json!({"k": 1}));
        }
        write_static_client(&mut vault, "mcp_github", &json!({"client_id": "static"}));
        {
            let mut p = provider(&mut vault);
            p.invalidate_credentials(CredentialScope::All);
            assert_eq!(p.tokens().unwrap(), None);
            assert_eq!(
                p.client_information().unwrap(),
                Some(json!({"client_id": "static"}))
            );
            assert!(p.has_static_client());
        }
        assert_eq!(
            vault.rows.keys().cloned().collect::<Vec<_>>(),
            vec!["mcp_github__CLIENT_STATIC".to_string()]
        );
    }

    #[test]
    fn invalidate_scope_only_clears_its_own_row() {
        let mut vault = FakeVault::default();
        let mut p = provider(&mut vault);
        p.save_tokens(&json!({"access_token": "a"}));
        p.save_client_information(&json!({"client_id": "dcr"}));
        p.save_discovery_state(&json!({"k": 1}));

        p.invalidate_credentials(CredentialScope::Tokens);
        assert_eq!(p.tokens().unwrap(), None);
        assert!(p.client_information().unwrap().is_some());
        assert!(p.discovery_state().unwrap().is_some());

        p.invalidate_credentials(CredentialScope::Client);
        assert!(p.client_information().unwrap().is_none());
        assert!(p.discovery_state().unwrap().is_some());

        p.invalidate_credentials(CredentialScope::Discovery);
        assert!(p.discovery_state().unwrap().is_none());
        assert!(vault.rows.is_empty());
    }

    #[test]
    fn invalidate_verifier_clears_the_pkce_verifier() {
        let mut vault = FakeVault::default();
        let mut p = provider(&mut vault);
        p.save_code_verifier("verifier-1");
        p.invalidate_credentials(CredentialScope::Verifier);
        assert_eq!(p.code_verifier().unwrap_err(), MISSING_VERIFIER_ERROR);
        assert!(vault.rows.is_empty());
    }

    #[test]
    fn a_corrupt_stored_row_is_a_loud_error_naming_the_vault_key() {
        let mut vault = FakeVault::default();
        vault
            .rows
            .insert("mcp_github".to_string(), "{not json".to_string());
        vault
            .rows
            .insert("mcp_github__DISCOVERY".to_string(), "nope".to_string());
        vault
            .rows
            .insert("mcp_github__CLIENT".to_string(), "[bad".to_string());
        let p = provider(&mut vault);
        assert!(p.tokens().unwrap_err().contains("mcp_github"));
        assert!(p.discovery_state().unwrap_err().contains("__DISCOVERY"));
        let err = p.client_information().unwrap_err();
        assert!(err.contains("mcp_github__CLIENT"));
        // The error never echoes the stored value.
        assert!(!err.contains("[bad"));
    }

    #[test]
    fn write_static_client_uses_the_static_key() {
        let mut vault = FakeVault::default();
        write_static_client(&mut vault, "stem", &json!({"client_id": "c"}));
        assert_eq!(
            vault.rows.get("stem__CLIENT_STATIC"),
            Some(&json!({"client_id": "c"}).to_string())
        );
    }
}
