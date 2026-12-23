//! The SDK's `auth()` engine, natively — the `@modelcontextprotocol/sdk/
//! client/auth.js` dependency of `src/mcp/login.ts` (R6).
//!
//! `login.ts` ties three pieces together: the vault-backed provider
//! ([`crate::mcp_auth_provider`]), the loopback redirect listener
//! ([`crate::mcp_loopback`]) and this: the SDK's `auth(provider, options)`
//! orchestrator (PKCE + RFC 9728 protected-resource discovery + RFC 8414 /
//! OpenID provider metadata + RFC 7591 dynamic client registration + the
//! authorization-code / refresh-token grants).
//!
//! What is ported, in the SDK's order:
//!
//! - the cached discovery state shortcut (`provider.discovery_state()`), with
//!   the re-save when an absent half was fetched;
//! - RFC 9728 protected-resource metadata on the MCP server
//!   (`/.well-known/oauth-protected-resource{path}`, 4xx → root fallback, a
//!   transport error swallowed like the SDK's CORS retry);
//! - the authorization server: `authorization_servers[0]`, else the server's
//!   origin; RFC 8414 + OpenID Discovery 1.0 candidates in the SDK's order;
//! - `selectResourceURL` (fragment-stripped server URL, origin+path prefix
//!   check, the exact mismatch wording);
//! - the scope strategy (PRM `scopes_supported`, else the client metadata
//!   scope);
//! - client registration: skip-DCR via a stored client, else RFC 7591 to
//!   `registration_endpoint` (or `/register`);
//! - token exchange for a pasted code (`fetchToken` with the saved verifier),
//!   refresh-token refresh (original refresh token preserved), and finally the
//!   authorization URL (PKCE S256, `response_type=code`, `prompt=consent` for
//!   `offline_access`) saved through `redirect_to_authorization`;
//! - `selectClientAuthMethod`: a DCR hint or the server's supported list, then
//!   `client_secret_basic` (HTTP Basic) / `client_secret_post` / `none`;
//! - the SDK `auth()` retry: `invalid_client` / `unauthorized_client`
//!   invalidate every credential and retry once, `invalid_grant` invalidates
//!   the tokens and retries once; any other error is returned.
//!
//! Recorded divergences from TypeScript:
//! - The SDK validates every metadata/token payload with a Zod schema. Here the
//!   fields the flow reads are checked by hand (a metadata document must be a
//!   JSON object with string `authorization_endpoint` / `token_endpoint`; a
//!   token response must carry string `access_token` / `token_type`); a malformed
//!   payload reports our own message instead of Zod's issue list. Token
//!   responses are stripped to the SDK's fields
//!   (`access_token`, `id_token`, `token_type`, `expires_in`, `scope`,
//!   `refresh_token`) like `OAuthTokensSchema.strip()`. `expires_in` is NOT
//!   coerced (a numeric string stays a string in the saved token object).
//! - SEP-991 URL-based client IDs are not supported: this provider never hands
//!   out a `clientMetadataUrl`, so the branch is unreachable in TypeScript too.
//! - A transport-level failure (no HTTP response) is treated like the SDK's
//!   header-less CORS retry result: no response, so discovery falls back /
//!   continues rather than throwing.
//! - `new URL(x)` parse failures report `url`'s error text, not Bun's.
//! - The authorization URL's query parameters use `searchParams.set`
//!   semantics for the keys the SDK sets (an existing `scope`, `resource`,
//!   etc. on the endpoint is replaced, not duplicated); unrelated params the
//!   endpoint already carries are preserved.

use std::time::Duration;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::mcp_auth_provider::{
    CredentialScope, OAuthVault, VaultOAuthClientProvider, VaultOAuthOptions,
};
use crate::mcp_login::{AuthOutcome, AuthRequest, LoopbackCapture, LoopbackHost, OAuthAuthEngine};
use crate::mcp_loopback;

/// `LATEST_PROTOCOL_VERSION` (`@modelcontextprotocol/sdk` types.js): every
/// metadata discovery request carries it as `MCP-Protocol-Version`.
pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

/// The `response_type` the authorization code flow asks for.
const AUTHORIZATION_CODE_RESPONSE_TYPE: &str = "code";
/// The only PKCE challenge method the SDK will use.
const AUTHORIZATION_CODE_CHALLENGE_METHOD: &str = "S256";

/// How long one metadata/token HTTP request may take.
pub const OAUTH_HTTP_TIMEOUT_MS: u64 = 30_000;

// ─── the HTTP seam ────────────────────────────────────────────────────────────

/// One HTTP request the engine needs to make. `method` is GET or POST; `body`
/// is the form or JSON payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// The HTTP response the engine reads: status code and the body text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

impl HttpResponse {
    /// `response.ok`: 200–299.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// The HTTP client the engine drives. Production is [`ReqwestOAuthHttp`];
/// tests script responses.
pub trait OAuthHttp {
    /// `Err` means no HTTP response at all (connection refused, TLS failure).
    fn send(&mut self, req: &HttpRequest) -> Result<HttpResponse, String>;
}

/// The real client: reqwest on a current-thread runtime, the same TLS stack the
/// rest of the engine uses.
pub struct ReqwestOAuthHttp {
    timeout_ms: u64,
}

impl Default for ReqwestOAuthHttp {
    fn default() -> Self {
        Self {
            timeout_ms: OAUTH_HTTP_TIMEOUT_MS,
        }
    }
}

impl ReqwestOAuthHttp {
    pub fn new(timeout_ms: u64) -> Self {
        Self { timeout_ms }
    }
}

fn install_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

impl OAuthHttp for ReqwestOAuthHttp {
    fn send(&mut self, req: &HttpRequest) -> Result<HttpResponse, String> {
        install_crypto_provider();
        // reqwest's default redirect policy follows redirects like `fetch`
        // does (redirect: "follow"): a well-known, registration or token
        // endpoint answering 301/302/307/308 works exactly as in TypeScript.
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(self.timeout_ms))
            .build()
            .map_err(|e| e.to_string())?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        runtime.block_on(async {
            let method =
                reqwest::Method::from_bytes(req.method.as_bytes()).map_err(|e| e.to_string())?;
            let mut builder = client.request(method, &req.url);
            for (name, value) in &req.headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            if let Some(body) = &req.body {
                builder = builder.body(body.clone());
            }
            let response = builder.send().await.map_err(|e| e.to_string())?;
            let status = response.status().as_u16();
            let body = response.text().await.map_err(|e| e.to_string())?;
            Ok(HttpResponse { status, body })
        })
    }
}

// ─── OAuth error classes ──────────────────────────────────────────────────────

/// The OAuth error classes `parseErrorResponse` can produce. `InvalidClient`,
/// `UnauthorizedClient` and `InvalidGrant` are the three `auth()` retries on;
/// `OAuthOther` is any other registered OAuth error code (rethrown, never
/// retried); `Server` is the SDK's fallback class (unknown code, or a body that
/// is not an OAuth error response at all); `Other` is every non-OAuth failure
/// (discovery, transport, a malformed payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthErrorKind {
    InvalidClient,
    UnauthorizedClient,
    InvalidGrant,
    OAuthOther(String),
    Server,
    Other,
}

/// One failed step: the class the retry logic reads plus the message the CLI
/// prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthFailure {
    pub kind: OAuthErrorKind,
    pub message: String,
}

impl OAuthFailure {
    fn other(message: impl Into<String>) -> Self {
        Self {
            kind: OAuthErrorKind::Other,
            message: message.into(),
        }
    }

    /// Swallowed in the refresh branch: `!(error instanceof OAuthError) ||
    /// error instanceof ServerError`.
    fn is_swallowed_refresh_error(&self) -> bool {
        matches!(self.kind, OAuthErrorKind::Server | OAuthErrorKind::Other)
    }
}

/// The registered OAuth error codes (`OAUTH_ERRORS` in the SDK). Every
/// registered code except `server_error` is a concrete `OAuthError` subclass
/// that is NOT a `ServerError` — so a refresh failure carrying one is
/// rethrown; `server_error` maps to `ServerError` itself and is swallowed into
/// a fresh authorization flow. Unknown codes fall back to `Server`.
fn oauth_error_code_class(code: &str) -> OAuthErrorKind {
    match code {
        "invalid_client" => OAuthErrorKind::InvalidClient,
        "unauthorized_client" => OAuthErrorKind::UnauthorizedClient,
        "invalid_grant" => OAuthErrorKind::InvalidGrant,
        "server_error" => OAuthErrorKind::Server,
        "invalid_request"
        | "unsupported_grant_type"
        | "invalid_scope"
        | "access_denied"
        | "temporarily_unavailable"
        | "unsupported_response_type"
        | "unsupported_token_type"
        | "invalid_token"
        | "method_not_allowed"
        | "too_many_requests"
        | "invalid_client_metadata"
        | "insufficient_scope"
        | "invalid_target" => OAuthErrorKind::OAuthOther(code.to_string()),
        _ => OAuthErrorKind::Server,
    }
}

/// `parseErrorResponse(input)`: the `{error, error_description, error_uri}`
/// body mapped to its class, else a `ServerError` carrying the raw body.
fn parse_error_response(status: u16, body: &str) -> OAuthFailure {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let obj = parsed.as_ref().and_then(Value::as_object);
    let error = obj.and_then(|m| m.get("error")).and_then(Value::as_str);
    let description = obj
        .and_then(|m| m.get("error_description"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match error {
        Some(code) => OAuthFailure {
            kind: oauth_error_code_class(code),
            // `new errorClass(error_description || '', error_uri)` — the
            // message is the description, empty when absent.
            message: description.to_string(),
        },
        None => OAuthFailure {
            kind: OAuthErrorKind::Server,
            message: format!(
                "HTTP {status}: Invalid OAuth error response: not an OAuth error object. Raw body: {body}"
            ),
        },
    }
}

// ─── PKCE ─────────────────────────────────────────────────────────────────────

/// `pkce-challenge`'s default verifier: 43 characters drawn from
/// `A-Za-z0-9-._~` with rejection sampling (the SDK's `random(43)`).
pub fn pkce_code_verifier() -> String {
    const MASK: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~";
    const CUTOFF: u8 = (256 - (256 % 66)) as u8;
    let mut out = String::with_capacity(43);
    while out.len() < 43 {
        let b: u8 = rand::random();
        if b < CUTOFF {
            out.push(MASK[(b % 66) as usize] as char);
        }
    }
    out
}

/// `generateChallenge`: base64url(SHA-256(verifier)) without padding.
pub fn code_challenge_for(verifier: &str) -> String {
    use base64::Engine as _;
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// `pkceChallenge()`: the default `(code_verifier, code_challenge)` pair.
pub fn pkce_challenge_pair() -> (String, String) {
    let verifier = pkce_code_verifier();
    let challenge = code_challenge_for(&verifier);
    (verifier, challenge)
}

// ─── URL helpers (RFC 9728 / RFC 8414 discovery) ──────────────────────────────

/// `buildWellKnownPath(prefix, pathname)`: the well-known segment followed by
/// the pathname (a trailing slash stripped so there is never a double slash).
fn build_well_known_path(prefix: &str, pathname: &str) -> String {
    let path = pathname.strip_suffix('/').unwrap_or(pathname);
    format!("/.well-known/{prefix}{path}")
}

/// `new URL(path, origin)` for an absolute path: the origin plus that path.
fn url_at_origin_origin(base: &Url) -> String {
    base.origin().ascii_serialization()
}

fn with_path(origin: &str, path: &str) -> String {
    format!("{origin}{path}")
}

/// `resourceUrlFromServerUrl`: the server URL with its fragment removed.
pub fn resource_url_from_server_url(server_url: &str) -> Result<String, OAuthFailure> {
    let mut url = Url::parse(server_url)
        .map_err(|e| OAuthFailure::other(format!("invalid server URL: {e}")))?;
    url.set_fragment(None);
    Ok(url.to_string())
}

/// `checkResourceAllowed({requestedResource, configuredResource})`: same origin,
/// and the requested path starts with the configured path (compared with a
/// trailing slash so `/api` never matches `/api123`).
pub fn check_resource_allowed(requested: &str, configured: &str) -> Result<bool, OAuthFailure> {
    let requested = Url::parse(requested)
        .map_err(|e| OAuthFailure::other(format!("invalid resource URL: {e}")))?;
    let configured = Url::parse(configured)
        .map_err(|e| OAuthFailure::other(format!("invalid configured resource URL: {e}")))?;
    if requested.origin() != configured.origin() {
        return Ok(false);
    }
    if requested.path().len() < configured.path().len() {
        return Ok(false);
    }
    let slash = |p: &str| {
        if p.ends_with('/') {
            p.to_string()
        } else {
            format!("{p}/")
        }
    };
    Ok(slash(requested.path()).starts_with(&slash(configured.path())))
}

// ─── discovery ────────────────────────────────────────────────────────────────

fn get_metadata(
    http: &mut impl OAuthHttp,
    url: &str,
    protocol_version: &str,
    accept_json: bool,
) -> Option<HttpResponse> {
    let mut headers = vec![(
        "MCP-Protocol-Version".to_string(),
        protocol_version.to_string(),
    )];
    if accept_json {
        headers.push(("Accept".to_string(), "application/json".to_string()));
    }
    // `fetchWithCorsRetry`: a transport error leaves no response at all, which
    // the callers treat as "endpoint not usable".
    http.send(&HttpRequest {
        method: "GET",
        url: url.to_string(),
        headers,
        body: None,
    })
    .ok()
}

/// `shouldAttemptFallback(response, pathname)`: no response, or any 4xx while
/// not already at the root.
fn should_attempt_fallback(response: &Option<HttpResponse>, pathname: &str) -> bool {
    match response {
        None => true,
        Some(r) => (400..500).contains(&r.status) && pathname != "/",
    }
}

/// `discoverMetadataWithFallback`: the path-aware well-known URL, then (on a
/// 4xx or no response, off the root) the root one. `metadata_url` overrides
/// the path-aware attempt (a cached `resource_metadata` URL).
fn discover_metadata_with_fallback(
    http: &mut impl OAuthHttp,
    server_url: &str,
    well_known_type: &str,
    metadata_url: Option<&str>,
    protocol_version: &str,
) -> Result<Option<HttpResponse>, OAuthFailure> {
    let issuer = Url::parse(server_url)
        .map_err(|e| OAuthFailure::other(format!("invalid server URL: {e}")))?;
    let pathname = issuer.path().to_string();
    let url = if let Some(mu) = metadata_url {
        Url::parse(mu)
            .map_err(|e| OAuthFailure::other(format!("invalid resource metadata URL: {e}")))?
            .to_string()
    } else {
        // `new URL(wellKnownPath, issuer)` — the well-known segment hangs off
        // the origin, and `url.search = issuer.search` keeps the query.
        let mut u = Url::parse(&with_path(
            &url_at_origin_origin(&issuer),
            &build_well_known_path(well_known_type, &pathname),
        ))
        .map_err(|e| OAuthFailure::other(format!("invalid metadata URL: {e}")))?;
        u.set_query(issuer.query());
        u.to_string()
    };
    let mut response = get_metadata(http, &url, protocol_version, false);
    if metadata_url.is_none() && should_attempt_fallback(&response, &pathname) {
        let root = with_path(
            &url_at_origin_origin(&issuer),
            &format!("/.well-known/{well_known_type}"),
        );
        response = get_metadata(http, &root, protocol_version, false);
    }
    Ok(response)
}

/// `discoverOAuthProtectedResourceMetadata`: the RFC 9728 document. A 404 (or
/// no response) is an error — the caller (`discoverOAuthServerInfo`) swallows
/// it and falls back to treating the server URL as the authorization server.
pub fn discover_oauth_protected_resource_metadata(
    http: &mut impl OAuthHttp,
    server_url: &str,
    resource_metadata_url: Option<&str>,
    protocol_version: &str,
) -> Result<Value, OAuthFailure> {
    let response = discover_metadata_with_fallback(
        http,
        server_url,
        "oauth-protected-resource",
        resource_metadata_url,
        protocol_version,
    )?;
    let Some(response) = response else {
        return Err(OAuthFailure::other(
            "Resource server does not implement OAuth 2.0 Protected Resource Metadata.",
        ));
    };
    if response.status == 404 {
        return Err(OAuthFailure::other(
            "Resource server does not implement OAuth 2.0 Protected Resource Metadata.",
        ));
    }
    if !response.ok() {
        return Err(OAuthFailure::other(format!(
            "HTTP {} trying to load well-known OAuth protected resource metadata.",
            response.status
        )));
    }
    let value: Value = serde_json::from_str(&response.body).map_err(|e| {
        OAuthFailure::other(format!(
            "invalid OAuth protected resource metadata: not JSON ({e})"
        ))
    })?;
    if !value.is_object() {
        return Err(OAuthFailure::other(
            "invalid OAuth protected resource metadata: not a JSON object",
        ));
    }
    // `OAuthProtectedResourceMetadataSchema` (SDK): `resource` is required and
    // must be a URL string; `authorization_servers`, when present, is an array
    // of URL strings. A document that fails that parse is an error here, so
    // `discover_oauth_server_info` swallows it and continues without resource
    // metadata (the origin as authorization server), like the SDK's catch.
    if !value
        .get("resource")
        .and_then(Value::as_str)
        .is_some_and(|s| Url::parse(s).is_ok())
    {
        return Err(OAuthFailure::other(
            "invalid OAuth protected resource metadata: 'resource' must be a URL string",
        ));
    }
    if let Some(servers) = value.get("authorization_servers") {
        let valid = servers.as_array().is_some_and(|arr| {
            arr.iter()
                .all(|s| s.as_str().is_some_and(|u| Url::parse(u).is_ok()))
        });
        if !valid {
            return Err(OAuthFailure::other(
                "invalid OAuth protected resource metadata: 'authorization_servers' must be an array of URL strings",
            ));
        }
    }
    Ok(value)
}

/// `buildDiscoveryUrls`: the RFC 8414 + OpenID Discovery 1.0 candidates in the
/// SDK's priority order — at the root, RFC 8414 then OIDC; with a path, RFC
/// 8414 (well-known before the path), OIDC before the path, then OIDC after it.
pub fn build_discovery_urls(
    authorization_server_url: &str,
) -> Result<Vec<(String, &'static str)>, OAuthFailure> {
    let url = Url::parse(authorization_server_url)
        .map_err(|e| OAuthFailure::other(format!("invalid authorization server URL: {e}")))?;
    let origin = url.origin().ascii_serialization();
    let pathname = url.path();
    if pathname == "/" {
        return Ok(vec![
            (
                with_path(&origin, "/.well-known/oauth-authorization-server"),
                "oauth",
            ),
            (
                with_path(&origin, "/.well-known/openid-configuration"),
                "oidc",
            ),
        ]);
    }
    let path = pathname.strip_suffix('/').unwrap_or(pathname);
    Ok(vec![
        (
            with_path(
                &origin,
                &format!("/.well-known/oauth-authorization-server{path}"),
            ),
            "oauth",
        ),
        (
            with_path(&origin, &format!("/.well-known/openid-configuration{path}")),
            "oidc",
        ),
        (
            with_path(&origin, &format!("{path}/.well-known/openid-configuration")),
            "oidc",
        ),
    ])
}

/// A metadata document the flow will read endpoints from: a JSON object whose
/// `authorization_endpoint` / `token_endpoint` are strings (the fields every
/// authorization step uses).
fn validate_auth_server_metadata(value: Value) -> Result<Value, OAuthFailure> {
    let obj = value
        .as_object()
        .ok_or_else(|| OAuthFailure::other("invalid OAuth metadata: not a JSON object"))?;
    if !obj
        .get("authorization_endpoint")
        .is_some_and(Value::is_string)
    {
        return Err(OAuthFailure::other(
            "invalid OAuth metadata: 'authorization_endpoint' must be a URL string",
        ));
    }
    if !obj.get("token_endpoint").is_some_and(Value::is_string) {
        return Err(OAuthFailure::other(
            "invalid OAuth metadata: 'token_endpoint' must be a URL string",
        ));
    }
    Ok(value)
}

/// `discoverAuthorizationServerMetadata`: the candidates in order; a 4xx or a
/// transport failure moves on, a 5xx throws, the first JSON document wins.
pub fn discover_authorization_server_metadata(
    http: &mut impl OAuthHttp,
    authorization_server_url: &str,
    protocol_version: &str,
) -> Result<Option<Value>, OAuthFailure> {
    for (endpoint, kind) in build_discovery_urls(authorization_server_url)? {
        let Some(response) = get_metadata(http, &endpoint, protocol_version, true) else {
            continue;
        };
        if !response.ok() {
            if (400..500).contains(&response.status) {
                continue;
            }
            let label = if kind == "oauth" {
                "OAuth"
            } else {
                "OpenID provider"
            };
            return Err(OAuthFailure::other(format!(
                "HTTP {} trying to load {label} metadata from {endpoint}",
                response.status
            )));
        }
        let value: Value = serde_json::from_str(&response.body).map_err(|e| {
            OAuthFailure::other(format!("invalid {kind} metadata from {endpoint}: {e}"))
        })?;
        return validate_auth_server_metadata(value).map(Some);
    }
    Ok(None)
}

/// `discoverOAuthServerInfo`: RFC 9728 on the MCP server (errors swallowed) for
/// `authorization_servers[0]`, else the server's origin; then the authorization
/// server's metadata.
pub struct ServerInfo {
    pub authorization_server_url: String,
    pub authorization_server_metadata: Option<Value>,
    pub resource_metadata: Option<Value>,
}

pub fn discover_oauth_server_info(
    http: &mut impl OAuthHttp,
    server_url: &str,
    resource_metadata_url: Option<&str>,
    protocol_version: &str,
) -> Result<ServerInfo, OAuthFailure> {
    let mut resource_metadata = None;
    let mut authorization_server_url = None;
    if let Ok(metadata) = discover_oauth_protected_resource_metadata(
        http,
        server_url,
        resource_metadata_url,
        protocol_version,
    ) {
        if let Some(first) = metadata
            .get("authorization_servers")
            .and_then(Value::as_array)
            .and_then(|servers| servers.first())
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            authorization_server_url = Some(first.to_string());
        }
        resource_metadata = Some(metadata);
    }
    let authorization_server_url = match authorization_server_url {
        Some(url) => url,
        None => {
            // `String(new URL('/', serverUrl))` — the origin, with its slash.
            let url = Url::parse(server_url)
                .map_err(|e| OAuthFailure::other(format!("invalid server URL: {e}")))?;
            format!("{}/", url.origin().ascii_serialization())
        }
    };
    let authorization_server_metadata =
        discover_authorization_server_metadata(http, &authorization_server_url, protocol_version)?;
    Ok(ServerInfo {
        authorization_server_url,
        authorization_server_metadata,
        resource_metadata,
    })
}

// ─── client authentication (RFC 6749 §2.3) ───────────────────────────────────

/// `selectClientAuthMethod`: a valid DCR-returned method the server supports,
/// else the RFC 8414 default (`client_secret_basic` when a secret exists), else
/// the priority order basic → post → none.
pub fn select_client_auth_method(
    client_information: &Value,
    supported_methods: &[String],
) -> String {
    let has_secret = client_information
        .get("client_secret")
        .is_some_and(|v| !v.is_null());
    let hinted = client_information
        .get("token_endpoint_auth_method")
        .and_then(Value::as_str)
        .filter(|m| matches!(*m, "client_secret_basic" | "client_secret_post" | "none"));
    if let Some(method) = hinted {
        if supported_methods.is_empty() || supported_methods.iter().any(|m| m == method) {
            return method.to_string();
        }
    }
    let has = |m: &str| supported_methods.iter().any(|s| s == m);
    if supported_methods.is_empty() {
        return if has_secret {
            "client_secret_basic".to_string()
        } else {
            "none".to_string()
        };
    }
    if has_secret && has("client_secret_basic") {
        return "client_secret_basic".to_string();
    }
    if has_secret && has("client_secret_post") {
        return "client_secret_post".to_string();
    }
    if has("none") {
        return "none".to_string();
    }
    if has_secret {
        "client_secret_post".to_string()
    } else {
        "none".to_string()
    }
}

fn form_encode(pairs: &[(String, String)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish()
}

// ─── the engine ───────────────────────────────────────────────────────────────

/// The live `auth()` engine: the vault-backed provider plus the HTTP client.
pub struct LiveOAuthAuthEngine<'a, V: OAuthVault, H: OAuthHttp> {
    vault: &'a mut V,
    http: H,
    protocol_version: &'static str,
}

impl<'a, V: OAuthVault, H: OAuthHttp> LiveOAuthAuthEngine<'a, V, H> {
    pub fn new(vault: &'a mut V, http: H) -> Self {
        Self {
            vault,
            http,
            protocol_version: LATEST_PROTOCOL_VERSION,
        }
    }

    /// Override the `MCP-Protocol-Version` header (tests pin it).
    pub fn with_protocol_version(mut self, version: &'static str) -> Self {
        self.protocol_version = version;
        self
    }

    fn auth_internal(&mut self, req: &AuthRequest<'_>) -> Result<AuthOutcome, OAuthFailure> {
        let Self {
            vault,
            http,
            protocol_version,
        } = self;
        let protocol_version = *protocol_version;
        let opts = VaultOAuthOptions {
            token_ref: req.token_ref.to_string(),
            redirect_url: req.redirect_url.to_string(),
            scopes: req.scopes.map(|s| s.to_vec()),
            client_name: None,
        };
        let mut provider = VaultOAuthClientProvider::new(&mut **vault, opts);

        let cached_state = provider.discovery_state().map_err(OAuthFailure::other)?;
        let mut resource_metadata: Option<Value>;
        let mut resource_metadata_url: Option<String> = None;
        let authorization_server_url: String;
        let mut metadata: Option<Value>;
        let mut fetched_metadata = false;
        let mut fetched_resource_metadata = false;

        let cached_auth_server = cached_state
            .as_ref()
            .and_then(|s| s.get("authorizationServerUrl"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(cached) = cached_auth_server {
            let state = cached_state.as_ref().expect("cached state present");
            resource_metadata_url = state
                .get("resourceMetadataUrl")
                .and_then(Value::as_str)
                .map(str::to_string);
            let cached_rm = state
                .get("resourceMetadata")
                .filter(|v| !v.is_null())
                .cloned();
            let cached_metadata = state
                .get("authorizationServerMetadata")
                .filter(|v| !v.is_null())
                .cloned();
            authorization_server_url = cached;
            resource_metadata = cached_rm.clone();
            metadata = cached_metadata.clone();
            if metadata.is_none() {
                metadata = discover_authorization_server_metadata(
                    http,
                    &authorization_server_url,
                    protocol_version,
                )?;
                fetched_metadata = true;
            }
            if resource_metadata.is_none() {
                if let Ok(rm) = discover_oauth_protected_resource_metadata(
                    http,
                    req.server_url,
                    resource_metadata_url.as_deref(),
                    protocol_version,
                ) {
                    resource_metadata = Some(rm);
                    fetched_resource_metadata = true;
                }
            }
            if fetched_metadata || fetched_resource_metadata {
                provider.save_discovery_state(&discovery_state_json(
                    &authorization_server_url,
                    resource_metadata_url.as_deref(),
                    resource_metadata.as_ref(),
                    metadata.as_ref(),
                ));
            }
        } else {
            let info = discover_oauth_server_info(
                http,
                req.server_url,
                resource_metadata_url.as_deref(),
                protocol_version,
            )?;
            authorization_server_url = info.authorization_server_url;
            metadata = info.authorization_server_metadata;
            resource_metadata = info.resource_metadata;
            provider.save_discovery_state(&discovery_state_json(
                &authorization_server_url,
                resource_metadata_url.as_deref(),
                resource_metadata.as_ref(),
                metadata.as_ref(),
            ));
        }

        // selectResourceURL
        let resource = select_resource_url(req.server_url, resource_metadata.as_ref())?;

        // Scope selection strategy (SEP-835): PRM scopes_supported, else the
        // client metadata scope (the login flow passes no WWW-Authenticate scope).
        let client_metadata = provider.client_metadata();
        let prm_scope = resource_metadata
            .as_ref()
            .and_then(|m| m.get("scopes_supported"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|s| !s.is_empty());
        let resolved_scope = prm_scope.or_else(|| client_metadata.scope.clone());

        // Client registration.
        let client_information = match provider.client_information().map_err(OAuthFailure::other)? {
            Some(info) => info,
            None => {
                if req.authorization_code.is_some() {
                    return Err(OAuthFailure::other(
                        "Existing OAuth client information is required when exchanging an authorization code",
                    ));
                }
                let info = register_client(
                    http,
                    &authorization_server_url,
                    metadata.as_ref(),
                    &client_metadata,
                    resolved_scope.as_deref(),
                )?;
                provider.save_client_information(&info);
                info
            }
        };

        // Authorization code exchange.
        if let Some(code) = req.authorization_code {
            let verifier = provider.code_verifier().map_err(OAuthFailure::other)?;
            let params = vec![
                ("grant_type".to_string(), "authorization_code".to_string()),
                ("code".to_string(), code.to_string()),
                ("code_verifier".to_string(), verifier),
                (
                    "redirect_uri".to_string(),
                    provider.redirect_url().to_string(),
                ),
            ];
            let tokens = execute_token_request(
                http,
                &authorization_server_url,
                metadata.as_ref(),
                params,
                Some(&client_information),
                resource.as_deref(),
            )?;
            provider.save_tokens(&tokens);
            return Ok(AuthOutcome::Authorized);
        }

        // Refresh, when a refresh token is stored.
        let tokens = provider.tokens().map_err(OAuthFailure::other)?;
        if let Some(refresh_token) = tokens
            .as_ref()
            .and_then(|t| t.get("refresh_token"))
            .and_then(Value::as_str)
        {
            let params = vec![
                ("grant_type".to_string(), "refresh_token".to_string()),
                ("refresh_token".to_string(), refresh_token.to_string()),
            ];
            match execute_token_request(
                http,
                &authorization_server_url,
                metadata.as_ref(),
                params,
                Some(&client_information),
                resource.as_deref(),
            ) {
                Ok(mut new_tokens) => {
                    // `{ refresh_token: refreshToken, ...tokens }`: the original
                    // refresh token survives when the server does not rotate it.
                    if let Some(obj) = new_tokens.as_object_mut() {
                        if !obj.get("refresh_token").is_some_and(Value::is_string) {
                            obj.insert(
                                "refresh_token".to_string(),
                                Value::String(refresh_token.to_string()),
                            );
                        }
                    }
                    provider.save_tokens(&new_tokens);
                    return Ok(AuthOutcome::Authorized);
                }
                Err(failure) => {
                    if !failure.is_swallowed_refresh_error() {
                        return Err(failure);
                    }
                    // Otherwise log it out and start a new authorization flow.
                }
            }
        }

        // Start a new authorization flow: the authorization URL with PKCE.
        let (authorization_url, code_verifier) = start_authorization(
            &authorization_server_url,
            metadata.as_ref(),
            &client_information,
            provider.redirect_url(),
            resolved_scope.as_deref(),
            resource.as_deref(),
        )?;
        provider.save_code_verifier(&code_verifier);
        provider.redirect_to_authorization(&authorization_url);
        let authorization_url = provider.recorded_authorization_url().map(str::to_string);
        Ok(AuthOutcome::Redirect { authorization_url })
    }

    fn invalidate(&mut self, token_ref: &str, redirect_url: &str, scope: CredentialScope) {
        let opts = VaultOAuthOptions {
            token_ref: token_ref.to_string(),
            redirect_url: redirect_url.to_string(),
            scopes: None,
            client_name: None,
        };
        let mut provider = VaultOAuthClientProvider::new(&mut *self.vault, opts);
        provider.invalidate_credentials(scope);
    }
}

impl<'a, V: OAuthVault, H: OAuthHttp> OAuthAuthEngine for LiveOAuthAuthEngine<'a, V, H> {
    fn auth(&mut self, req: AuthRequest<'_>) -> Result<AuthOutcome, String> {
        match self.auth_internal(&req) {
            Ok(outcome) => Ok(outcome),
            Err(failure) => {
                // `auth()`'s recoverable-error retry: invalidate, then try once
                // more; anything else is returned as-is.
                let retry_scope = match failure.kind {
                    OAuthErrorKind::InvalidClient | OAuthErrorKind::UnauthorizedClient => {
                        Some(CredentialScope::All)
                    }
                    OAuthErrorKind::InvalidGrant => Some(CredentialScope::Tokens),
                    _ => None,
                };
                match retry_scope {
                    Some(scope) => {
                        self.invalidate(req.token_ref, req.redirect_url, scope);
                        self.auth_internal(&req).map_err(|f| f.message)
                    }
                    None => Err(failure.message),
                }
            }
        }
    }
}

/// `sourceCode`-free subset used for the ``clientMetadata`` DCR body.
/// `clientMetadata` is a `{...clientMetadata}-free subset used for the DCR body.
fn discovery_state_json(
    authorization_server_url: &str,
    resource_metadata_url: Option<&str>,
    resource_metadata: Option<&Value>,
    authorization_server_metadata: Option<&Value>,
) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "authorizationServerUrl".to_string(),
        Value::String(authorization_server_url.to_string()),
    );
    if let Some(url) = resource_metadata_url {
        obj.insert(
            "resourceMetadataUrl".to_string(),
            Value::String(url.to_string()),
        );
    }
    if let Some(rm) = resource_metadata {
        obj.insert("resourceMetadata".to_string(), rm.clone());
    }
    if let Some(meta) = authorization_server_metadata {
        obj.insert("authorizationServerMetadata".to_string(), meta.clone());
    }
    Value::Object(obj)
}

/// `selectResourceURL`: the fragment-stripped server URL is the requested
/// resource; a metadata `resource` must match it (same origin, path prefix) and
/// wins as the resource to send; absent metadata → no resource param.
fn select_resource_url(
    server_url: &str,
    resource_metadata: Option<&Value>,
) -> Result<Option<String>, OAuthFailure> {
    let default_resource = resource_url_from_server_url(server_url)?;
    let Some(metadata) = resource_metadata else {
        return Ok(None);
    };
    let Some(configured) = metadata.get("resource").and_then(Value::as_str) else {
        return Err(OAuthFailure::other(
            "invalid OAuth protected resource metadata: 'resource' must be a URL string",
        ));
    };
    if !check_resource_allowed(&default_resource, configured)? {
        return Err(OAuthFailure::other(format!(
            "Protected resource {configured} does not match expected {default_resource} (or origin)"
        )));
    }
    let url = Url::parse(configured)
        .map_err(|e| OAuthFailure::other(format!("invalid resource URL: {e}")))?;
    Ok(Some(url.to_string()))
}

/// `registerClient`: RFC 7591 dynamic client registration at
/// `registration_endpoint` (or `/register`).
fn register_client(
    http: &mut impl OAuthHttp,
    authorization_server_url: &str,
    metadata: Option<&Value>,
    client_metadata: &crate::mcp_auth_provider::OAuthClientMetadata,
    scope: Option<&str>,
) -> Result<Value, OAuthFailure> {
    let registration_url = match metadata {
        Some(meta) => match meta.get("registration_endpoint").and_then(Value::as_str) {
            Some(url) => url.to_string(),
            None => {
                return Err(OAuthFailure::other(
                    "Incompatible auth server: does not support dynamic client registration",
                ))
            }
        },
        None => {
            let base = Url::parse(authorization_server_url).map_err(|e| {
                OAuthFailure::other(format!("invalid authorization server URL: {e}"))
            })?;
            base.join("/register")
                .map_err(|e| OAuthFailure::other(format!("invalid registration URL: {e}")))?
                .to_string()
        }
    };
    let mut body = client_metadata.to_json();
    if let (Some(map), Some(scope)) = (body.as_object_mut(), scope) {
        map.insert("scope".to_string(), Value::String(scope.to_string()));
    }
    let response = http
        .send(&HttpRequest {
            method: "POST",
            url: registration_url,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: Some(body.to_string()),
        })
        .map_err(OAuthFailure::other)?;
    if !response.ok() {
        return Err(parse_error_response(response.status, &response.body));
    }
    let info: Value = serde_json::from_str(&response.body)
        .map_err(|e| OAuthFailure::other(format!("invalid client registration response: {e}")))?;
    if !info.get("client_id").is_some_and(Value::is_string) {
        return Err(OAuthFailure::other(
            "invalid client registration response: 'client_id' must be a string",
        ));
    }
    Ok(info)
}

/// `startAuthorization`: the authorization URL with PKCE S256, the client id,
/// the redirect URL, the scope and the resource; saves nothing (the caller
/// stores the verifier first).
fn start_authorization(
    authorization_server_url: &str,
    metadata: Option<&Value>,
    client_information: &Value,
    redirect_url: &str,
    scope: Option<&str>,
    resource: Option<&str>,
) -> Result<(String, String), OAuthFailure> {
    let mut authorization_url = match metadata {
        Some(meta) => {
            let endpoint = meta
                .get("authorization_endpoint")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    OAuthFailure::other(
                        "invalid OAuth metadata: 'authorization_endpoint' must be a URL string",
                    )
                })?;
            let url = Url::parse(endpoint)
                .map_err(|e| OAuthFailure::other(format!("invalid authorization endpoint: {e}")))?;
            let response_types = meta
                .get("response_types_supported")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .any(|t| t == AUTHORIZATION_CODE_RESPONSE_TYPE)
                })
                .unwrap_or(false);
            if !response_types {
                return Err(OAuthFailure::other(format!(
                    "Incompatible auth server: does not support response type {AUTHORIZATION_CODE_RESPONSE_TYPE}"
                )));
            }
            if let Some(methods) = meta.get("code_challenge_methods_supported") {
                let supports_s256 = methods
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .any(|m| m == AUTHORIZATION_CODE_CHALLENGE_METHOD)
                    })
                    .unwrap_or(false);
                if !supports_s256 {
                    return Err(OAuthFailure::other(format!(
                        "Incompatible auth server: does not support code challenge method {AUTHORIZATION_CODE_CHALLENGE_METHOD}"
                    )));
                }
            }
            url
        }
        None => {
            let base = Url::parse(authorization_server_url).map_err(|e| {
                OAuthFailure::other(format!("invalid authorization server URL: {e}"))
            })?;
            base.join("/authorize")
                .map_err(|e| OAuthFailure::other(format!("invalid authorization URL: {e}")))?
        }
    };

    let client_id = client_information
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            OAuthFailure::other("invalid client information: 'client_id' must be a string")
        })?;
    let (code_verifier, code_challenge) = pkce_challenge_pair();
    {
        // `authorizationUrl.searchParams.set(...)` overwrites: drop any
        // pre-existing pairs for the keys the SDK sets before appending them
        // (`prompt` is the one SDK `append`).
        const SET_KEYS: [&str; 7] = [
            "response_type",
            "client_id",
            "code_challenge",
            "code_challenge_method",
            "redirect_uri",
            "scope",
            "resource",
        ];
        let kept: Vec<(String, String)> = authorization_url
            .query_pairs()
            .filter(|(k, _)| !SET_KEYS.contains(&k.as_ref()))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let mut pairs = authorization_url.query_pairs_mut();
        pairs.clear();
        for (k, v) in &kept {
            pairs.append_pair(k, v);
        }
        pairs.append_pair("response_type", AUTHORIZATION_CODE_RESPONSE_TYPE);
        pairs.append_pair("client_id", client_id);
        pairs.append_pair("code_challenge", &code_challenge);
        pairs.append_pair("code_challenge_method", AUTHORIZATION_CODE_CHALLENGE_METHOD);
        pairs.append_pair("redirect_uri", redirect_url);
        if let Some(scope) = scope {
            pairs.append_pair("scope", scope);
            if scope.split(' ').any(|s| s == "offline_access") {
                pairs.append_pair("prompt", "consent");
            }
        }
        if let Some(resource) = resource {
            pairs.append_pair("resource", resource);
        }
    }
    Ok((authorization_url.to_string(), code_verifier))
}

/// Strip a token response to the SDK's `OAuthTokensSchema` fields (`.strip()`),
/// requiring the two the schema requires.
fn strip_token_response(value: Value) -> Result<Value, OAuthFailure> {
    let obj = value
        .as_object()
        .ok_or_else(|| OAuthFailure::other("invalid OAuth token response: not a JSON object"))?;
    if !obj.get("access_token").is_some_and(Value::is_string) {
        return Err(OAuthFailure::other(
            "invalid OAuth token response: 'access_token' must be a string",
        ));
    }
    if !obj.get("token_type").is_some_and(Value::is_string) {
        return Err(OAuthFailure::other(
            "invalid OAuth token response: 'token_type' must be a string",
        ));
    }
    let mut out = Map::new();
    for key in [
        "access_token",
        "id_token",
        "token_type",
        "expires_in",
        "scope",
        "refresh_token",
    ] {
        if let Some(v) = obj.get(key) {
            out.insert(key.to_string(), v.clone());
        }
    }
    Ok(Value::Object(out))
}

/// `executeTokenRequest`: the POST to `token_endpoint` (or `/token`) with the
/// client authentication `selectClientAuthMethod` picked.
fn execute_token_request(
    http: &mut impl OAuthHttp,
    authorization_server_url: &str,
    metadata: Option<&Value>,
    mut params: Vec<(String, String)>,
    client_information: Option<&Value>,
    resource: Option<&str>,
) -> Result<Value, OAuthFailure> {
    let token_url = match metadata
        .and_then(|m| m.get("token_endpoint"))
        .and_then(Value::as_str)
    {
        Some(url) => url.to_string(),
        None => {
            let base = Url::parse(authorization_server_url).map_err(|e| {
                OAuthFailure::other(format!("invalid authorization server URL: {e}"))
            })?;
            base.join("/token")
                .map_err(|e| OAuthFailure::other(format!("invalid token URL: {e}")))?
                .to_string()
        }
    };
    let mut headers = vec![
        (
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        ),
        ("Accept".to_string(), "application/json".to_string()),
    ];
    if let Some(resource) = resource {
        params.push(("resource".to_string(), resource.to_string()));
    }
    if let Some(info) = client_information {
        let supported: Vec<String> = metadata
            .and_then(|m| m.get("token_endpoint_auth_methods_supported"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let method = select_client_auth_method(info, &supported);
        let client_id = info
            .get("client_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                OAuthFailure::other("invalid client information: 'client_id' must be a string")
            })?;
        let client_secret = info
            .get("client_secret")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        match method.as_str() {
            "client_secret_basic" => {
                let secret = client_secret.ok_or_else(|| {
                    OAuthFailure::other(
                        "client_secret_basic authentication requires a client_secret",
                    )
                })?;
                use base64::Engine as _;
                let creds = base64::engine::general_purpose::STANDARD
                    .encode(format!("{client_id}:{secret}"));
                headers.push(("Authorization".to_string(), format!("Basic {creds}")));
            }
            "client_secret_post" => {
                params.push(("client_id".to_string(), client_id.to_string()));
                if let Some(secret) = client_secret {
                    params.push(("client_secret".to_string(), secret.to_string()));
                }
            }
            _ => {
                params.push(("client_id".to_string(), client_id.to_string()));
            }
        }
    }
    let response = http
        .send(&HttpRequest {
            method: "POST",
            url: token_url,
            headers,
            body: Some(form_encode(&params)),
        })
        .map_err(OAuthFailure::other)?;
    if !response.ok() {
        return Err(parse_error_response(response.status, &response.body));
    }
    let tokens: Value = serde_json::from_str(&response.body)
        .map_err(|e| OAuthFailure::other(format!("invalid OAuth token response: {e}")))?;
    strip_token_response(tokens)
}

// ─── the loopback host ────────────────────────────────────────────────────────

/// `LoopbackHost` over the real ephemeral 127.0.0.1 listener
/// ([`crate::mcp_loopback::start_loopback_capture`]).
pub struct LiveLoopbackHost;

struct NativeLoopbackCapture {
    capture: mcp_loopback::LoopbackCapture,
}

impl LoopbackCapture for NativeLoopbackCapture {
    fn redirect_url(&self) -> &str {
        self.capture.redirect_url()
    }

    fn wait_for_code(&mut self, wait_ms: u64) -> Result<String, String> {
        self.capture.wait_for_code(wait_ms)
    }

    fn close(&mut self) {
        self.capture.close();
    }
}

impl LoopbackHost for LiveLoopbackHost {
    fn start_loopback(&mut self) -> Result<Box<dyn LoopbackCapture + '_>, String> {
        let capture = mcp_loopback::start_loopback_capture(mcp_loopback::DEFAULT_CALLBACK_PATH)?;
        Ok(Box::new(NativeLoopbackCapture { capture }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    /// A scripted HTTP client: responses are popped by (method, url) and
    /// recorded requests are kept for assertions.
    #[derive(Default)]
    struct FakeHttp {
        /// (method, url) → queued responses, in order.
        scripted: HashMap<(String, String), Vec<Result<HttpResponse, String>>>,
        requests: Vec<HttpRequest>,
    }

    impl FakeHttp {
        fn on(mut self, method: &str, url: &str, response: HttpResponse) -> Self {
            self.scripted
                .entry((method.to_string(), url.to_string()))
                .or_default()
                .push(Ok(response));
            self
        }

        fn on_err(mut self, method: &str, url: &str) -> Self {
            self.scripted
                .entry((method.to_string(), url.to_string()))
                .or_default()
                .push(Err("connection refused".to_string()));
            self
        }

        fn json_ok(self, method: &str, url: &str, value: Value) -> Self {
            self.on(
                method,
                url,
                HttpResponse {
                    status: 200,
                    body: value.to_string(),
                },
            )
        }

        fn find(&self, method: &str, url: &str) -> Option<&HttpRequest> {
            self.requests
                .iter()
                .find(|r| r.method == method && r.url == url)
        }
    }

    impl OAuthHttp for FakeHttp {
        fn send(&mut self, req: &HttpRequest) -> Result<HttpResponse, String> {
            self.requests.push(req.clone());
            let key = (req.method.to_string(), req.url.clone());
            match self.scripted.get_mut(&key) {
                Some(queue) if !queue.is_empty() => queue.remove(0),
                _ => Err(format!("unscripted request: {} {}", req.method, req.url)),
            }
        }
    }

    #[derive(Default)]
    struct FakeVault {
        rows: HashMap<String, String>,
    }

    impl OAuthVault for FakeVault {
        fn get(&self, name: &str) -> Option<String> {
            self.rows.get(name).cloned()
        }
        fn set(&mut self, name: &str, value: &str) {
            self.rows.insert(name.to_string(), value.to_string());
        }
        fn unset(&mut self, name: &str) {
            self.rows.remove(name);
        }
    }

    fn oauth_request(auth_code: Option<&str>) -> AuthRequest<'_> {
        AuthRequest {
            server_url: "https://mcp.example/mcp",
            token_ref: "MCP_X_OAUTH",
            redirect_url: "http://127.0.0.1:9999/callback",
            scopes: None,
            authorization_code: auth_code,
        }
    }

    /// The reference discovery script: PRM → auth-server metadata → DCR.
    fn discovery_server(token_ref_scopes: Option<Value>) -> FakeHttp {
        let prm_url = "https://mcp.example/.well-known/oauth-protected-resource/mcp";
        let meta_url = "https://auth.example/.well-known/oauth-authorization-server";
        let mut prm = json!({
            "resource": "https://mcp.example/mcp",
            "authorization_servers": ["https://auth.example"],
            "scopes_supported": ["read", "write"],
        });
        if let Some(s) = token_ref_scopes {
            prm["scopes_supported"] = s;
        }
        FakeHttp::default()
            .json_ok("GET", prm_url, prm)
            .json_ok(
                "GET",
                meta_url,
                json!({
                    "issuer": "https://auth.example",
                    "authorization_endpoint": "https://auth.example/authorize",
                    "token_endpoint": "https://auth.example/token",
                    "registration_endpoint": "https://auth.example/register",
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"],
                }),
            )
            .json_ok(
                "POST",
                "https://auth.example/register",
                json!({
                    "client_id": "dcr-client-1",
                    "redirect_uris": ["http://127.0.0.1:9999/callback"],
                    "token_endpoint_auth_method": "none",
                }),
            )
    }

    #[test]
    fn pkce_pair_matches_the_sdk_shape() {
        let (verifier, challenge) = pkce_challenge_pair();
        assert_eq!(verifier.len(), 43);
        assert!(verifier
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c)));
        assert_eq!(challenge, code_challenge_for(&verifier));
        assert!(!challenge.contains('='));
        // RFC 7636 appendix B vector.
        assert_eq!(
            code_challenge_for("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_ne!(verifier, pkce_challenge_pair().0);
    }

    #[test]
    fn discovery_runs_prm_then_auth_server_metadata_then_dcr_and_returns_the_authorization_url() {
        let http = discovery_server(None);
        let mut vault = FakeVault::default();
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        let outcome = engine.auth(oauth_request(None)).unwrap();
        let AuthOutcome::Redirect {
            authorization_url: Some(url),
        } = outcome
        else {
            panic!("expected a redirect with a URL");
        };
        // The PRM path and the auth-server metadata were both requested with
        // the protocol header; the metadata GET carries Accept: application/json.
        let http = engine.http;
        let prm = http
            .find(
                "GET",
                "https://mcp.example/.well-known/oauth-protected-resource/mcp",
            )
            .expect("PRM request");
        assert!(prm.headers.contains(&(
            "MCP-Protocol-Version".into(),
            LATEST_PROTOCOL_VERSION.into()
        )));
        let meta = http
            .find(
                "GET",
                "https://auth.example/.well-known/oauth-authorization-server",
            )
            .expect("metadata request");
        assert!(meta
            .headers
            .contains(&("Accept".into(), "application/json".into())));

        // DCR body: the client metadata plus the PRM-resolved scope.
        let reg = http.find("POST", "https://auth.example/register").unwrap();
        let body: Value = serde_json::from_str(reg.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["client_name"], "phantombot");
        assert_eq!(body["redirect_uris"][0], "http://127.0.0.1:9999/callback");
        assert_eq!(body["scope"], "read write"); // PRM scopes_supported wins

        // The authorization URL: PKCE S256 + response_type + client_id + the
        // resource the PRM named.
        let parsed = Url::parse(&url).unwrap();
        let q: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            parsed.origin().ascii_serialization(),
            "https://auth.example"
        );
        assert_eq!(parsed.path(), "/authorize");
        assert_eq!(q.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(q.get("client_id").map(String::as_str), Some("dcr-client-1"));
        assert_eq!(
            q.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(
            q.get("redirect_uri").map(String::as_str),
            Some("http://127.0.0.1:9999/callback")
        );
        assert_eq!(
            q.get("resource").map(String::as_str),
            Some("https://mcp.example/mcp")
        );
        assert_eq!(q.get("scope").map(String::as_str), Some("read write"));
        assert!(!q.contains_key("prompt"));
        // The saved verifier hashes to the challenge on the URL.
        let verifier = VaultOAuthClientProvider::new(
            &mut vault,
            VaultOAuthOptions {
                token_ref: "MCP_X_OAUTH".into(),
                redirect_url: "http://127.0.0.1:9999/callback".into(),
                scopes: None,
                client_name: None,
            },
        )
        .code_verifier()
        .unwrap();
        assert_eq!(code_challenge_for(&verifier), q["code_challenge"]);
    }

    #[test]
    fn a_pasted_code_exchanges_for_tokens_with_the_saved_verifier_and_strips_the_response() {
        // Seed: discovery cached, DCR client stored, PKCE verifier stored.
        let mut vault = FakeVault::default();
        {
            let mut provider = VaultOAuthClientProvider::new(
                &mut vault,
                VaultOAuthOptions {
                    token_ref: "MCP_X_OAUTH".into(),
                    redirect_url: "http://127.0.0.1:9999/callback".into(),
                    scopes: None,
                    client_name: None,
                },
            );
            provider.save_discovery_state(&json!({
                "authorizationServerUrl": "https://auth.example",
                "authorizationServerMetadata": {
                    "issuer": "https://auth.example",
                    "authorization_endpoint": "https://auth.example/authorize",
                    "token_endpoint": "https://auth.example/token",
                    "response_types_supported": ["code"],
                },
                "resourceMetadata": {"resource": "https://mcp.example/mcp"},
            }));
            provider.save_client_information(&json!({
                "client_id": "dcr-client-1",
                "token_endpoint_auth_method": "none",
            }));
            provider.save_code_verifier("the-saved-verifier");
        }
        let http = FakeHttp::default().json_ok(
            "POST",
            "https://auth.example/token",
            json!({
                "access_token": "AT",
                "token_type": "Bearer",
                "expires_in": 3600,
                "refresh_token": "RT",
                "unknown_field": "stripped",
            }),
        );
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        let outcome = engine.auth(oauth_request(Some("the-code"))).unwrap();
        assert_eq!(outcome, AuthOutcome::Authorized);
        let http = engine.http;
        let token_req = http.find("POST", "https://auth.example/token").unwrap();
        assert!(token_req.headers.contains(&(
            "Content-Type".into(),
            "application/x-www-form-urlencoded".into()
        )));
        let form: HashMap<String, String> =
            url::form_urlencoded::parse(token_req.body.as_deref().unwrap().as_bytes())
                .into_owned()
                .collect();
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], "the-code");
        assert_eq!(form["code_verifier"], "the-saved-verifier");
        assert_eq!(form["redirect_uri"], "http://127.0.0.1:9999/callback");
        assert_eq!(form["client_id"], "dcr-client-1");
        assert_eq!(form["resource"], "https://mcp.example/mcp");
        // Stored tokens: stripped to the SDK's fields, verifier spent.
        let provider = VaultOAuthClientProvider::new(
            &mut vault,
            VaultOAuthOptions {
                token_ref: "MCP_X_OAUTH".into(),
                redirect_url: "http://127.0.0.1:9999/callback".into(),
                scopes: None,
                client_name: None,
            },
        );
        let tokens = provider.tokens().unwrap().unwrap();
        assert_eq!(tokens["access_token"], "AT");
        assert_eq!(tokens["refresh_token"], "RT");
        assert!(tokens.get("unknown_field").is_none());
        assert!(provider.code_verifier().is_err());
    }

    #[test]
    fn a_cached_discovery_state_skips_the_well_known_fetches() {
        let mut vault = FakeVault::default();
        {
            let mut provider = VaultOAuthClientProvider::new(
                &mut vault,
                VaultOAuthOptions {
                    token_ref: "MCP_X_OAUTH".into(),
                    redirect_url: "http://127.0.0.1:9999/callback".into(),
                    scopes: None,
                    client_name: None,
                },
            );
            provider.save_discovery_state(&json!({
                "authorizationServerUrl": "https://auth.example",
                "authorizationServerMetadata": {
                    "authorization_endpoint": "https://auth.example/authorize",
                    "token_endpoint": "https://auth.example/token",
                    "response_types_supported": ["code"],
                },
                "resourceMetadata": {
                    "resource": "https://mcp.example/mcp",
                },
            }));
            provider.save_client_information(&json!({ "client_id": "c1" }));
        }
        let http = FakeHttp::default();
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        let outcome = engine.auth(oauth_request(None)).unwrap();
        assert!(matches!(outcome, AuthOutcome::Redirect { .. }));
        assert!(engine.http.requests.is_empty(), "no discovery fetches");
    }

    #[test]
    fn a_404_protected_resource_metadata_falls_back_to_the_server_origin_as_authorization_server() {
        let prm_url = "https://mcp.example/.well-known/oauth-protected-resource/mcp";
        let root_prm = "https://mcp.example/.well-known/oauth-protected-resource";
        let http = FakeHttp::default()
            .on(
                "GET",
                prm_url,
                HttpResponse {
                    status: 404,
                    body: String::new(),
                },
            )
            .on(
                "GET",
                root_prm,
                HttpResponse {
                    status: 404,
                    body: String::new(),
                },
            )
            // The server URL is the authorization server: root candidates tried.
            .on(
                "GET",
                "https://mcp.example/.well-known/oauth-authorization-server",
                HttpResponse {
                    status: 404,
                    body: String::new(),
                },
            )
            .json_ok(
                "GET",
                "https://mcp.example/.well-known/openid-configuration",
                json!({
                    "issuer": "https://mcp.example",
                    "authorization_endpoint": "https://mcp.example/authorize",
                    "token_endpoint": "https://mcp.example/token",
                    "registration_endpoint": "https://mcp.example/register",
                    "response_types_supported": ["code"],
                }),
            )
            .json_ok(
                "POST",
                "https://mcp.example/register",
                json!({ "client_id": "c2" }),
            );
        let mut vault = FakeVault::default();
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        let AuthOutcome::Redirect {
            authorization_url: Some(url),
        } = engine.auth(oauth_request(None)).unwrap()
        else {
            panic!("expected redirect");
        };
        assert!(url.starts_with("https://mcp.example/authorize?"));
        // No resource param: there was no PRM document.
        assert!(!url.contains("resource="));
        assert!(engine
            .http
            .find(
                "GET",
                "https://mcp.example/.well-known/openid-configuration"
            )
            .is_some());
    }

    #[test]
    fn a_path_aware_auth_server_tries_the_sdk_candidates_in_order() {
        // The auth server is https://auth.example/tenant: RFC 8414 before the
        // path, OIDC before the path, then OIDC after it — the first 2xx wins.
        let http = FakeHttp::default()
            .json_ok(
                "GET",
                "https://mcp.example/.well-known/oauth-protected-resource/mcp",
                json!({"resource": "https://mcp.example/mcp", "authorization_servers": ["https://auth.example/tenant"], "scopes_supported": ["read"]}),
            )
            .on(
                "GET",
                "https://auth.example/.well-known/oauth-authorization-server/tenant",
                HttpResponse { status: 404, body: String::new() },
            )
            .on(
                "GET",
                "https://auth.example/.well-known/openid-configuration/tenant",
                HttpResponse { status: 404, body: String::new() },
            )
            .json_ok(
                "GET",
                "https://auth.example/tenant/.well-known/openid-configuration",
                json!({
                    "issuer": "https://auth.example/tenant",
                    "authorization_endpoint": "https://auth.example/tenant/auth",
                    "token_endpoint": "https://auth.example/tenant/tok",
                    "registration_endpoint": "https://auth.example/tenant/reg",
                    "response_types_supported": ["code"],
                }),
            )
            .json_ok("POST", "https://auth.example/tenant/reg", json!({"client_id": "c3"}));
        let mut vault = FakeVault::default();
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        let AuthOutcome::Redirect {
            authorization_url: Some(url),
        } = engine.auth(oauth_request(None)).unwrap()
        else {
            panic!("expected redirect");
        };
        assert!(url.starts_with("https://auth.example/tenant/auth?"));
        let gets: Vec<&str> = engine
            .http
            .requests
            .iter()
            .filter(|r| r.method == "GET")
            .map(|r| r.url.as_str())
            .collect();
        assert_eq!(
            gets,
            vec![
                "https://mcp.example/.well-known/oauth-protected-resource/mcp",
                "https://auth.example/.well-known/oauth-authorization-server/tenant",
                "https://auth.example/.well-known/openid-configuration/tenant",
                "https://auth.example/tenant/.well-known/openid-configuration",
            ]
        );
        // With no authorization-server metadata the registration goes to
        // /register off the authorization server URL.
        assert!(engine
            .http
            .find("POST", "https://auth.example/tenant/reg")
            .is_some());
    }

    #[test]
    fn a_resource_mismatch_refuses_the_flow_with_the_sdk_wording() {
        let http = FakeHttp::default().json_ok(
            "GET",
            "https://mcp.example/.well-known/oauth-protected-resource/mcp",
            json!({"resource": "https://other.example/mcp", "authorization_servers": ["https://auth.example"]}),
        );
        let mut vault = FakeVault::default();
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        let err = engine.auth(oauth_request(None)).unwrap_err();
        assert_eq!(
            err,
            "Protected resource https://other.example/mcp does not match expected https://mcp.example/mcp (or origin)"
        );
    }

    #[test]
    fn a_transport_failure_on_discovery_is_swallowed_like_the_sdk_cors_retry() {
        // No HTTP response at all from the PRM probes: the SDK's CORS retry
        // yields no response, so discovery is treated as unsupported and the
        // server's origin becomes the authorization server.
        let http = FakeHttp::default()
            .on_err(
                "GET",
                "https://mcp.example/.well-known/oauth-protected-resource/mcp",
            )
            .on_err(
                "GET",
                "https://mcp.example/.well-known/oauth-protected-resource",
            )
            .json_ok(
                "GET",
                "https://mcp.example/.well-known/oauth-authorization-server",
                json!({
                    "authorization_endpoint": "https://mcp.example/authorize",
                    "token_endpoint": "https://mcp.example/token",
                    "registration_endpoint": "https://mcp.example/register",
                    "response_types_supported": ["code"],
                }),
            )
            .json_ok(
                "POST",
                "https://mcp.example/register",
                json!({"client_id": "c9"}),
            );
        let mut vault = FakeVault::default();
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        let AuthOutcome::Redirect {
            authorization_url: Some(url),
        } = engine.auth(oauth_request(None)).unwrap()
        else {
            panic!("expected redirect");
        };
        assert!(url.starts_with("https://mcp.example/authorize?"));
        assert!(url.contains("client_id=c9"));
        assert!(!url.contains("resource="));
    }

    #[test]
    fn an_auth_server_without_dcr_fails_with_the_skip_dcr_wording() {
        let http = FakeHttp::default()
            .json_ok(
                "GET",
                "https://mcp.example/.well-known/oauth-protected-resource/mcp",
                json!({"resource": "https://mcp.example/mcp", "authorization_servers": ["https://auth.example"]}),
            )
            .json_ok(
                "GET",
                "https://auth.example/.well-known/oauth-authorization-server",
                json!({
                    "authorization_endpoint": "https://auth.example/authorize",
                    "token_endpoint": "https://auth.example/token",
                    "response_types_supported": ["code"],
                }),
            );
        let mut vault = FakeVault::default();
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        let err = engine.auth(oauth_request(None)).unwrap_err();
        assert_eq!(
            err,
            "Incompatible auth server: does not support dynamic client registration"
        );
    }

    #[test]
    fn a_stored_static_client_skips_dcr_and_authenticates_with_basic_when_it_has_a_secret() {
        let mut vault = FakeVault::default();
        crate::mcp_auth_provider::write_static_client(
            &mut vault,
            "MCP_X_OAUTH",
            &json!({ "client_id": "google-client", "client_secret": "s3cret" }),
        );
        let http = FakeHttp::default()
            .json_ok(
                "GET",
                "https://mcp.example/.well-known/oauth-protected-resource/mcp",
                json!({"resource": "https://mcp.example/mcp", "authorization_servers": ["https://auth.example"]}),
            )
            .json_ok(
                "GET",
                "https://auth.example/.well-known/oauth-authorization-server",
                json!({
                    "authorization_endpoint": "https://auth.example/authorize",
                    "token_endpoint": "https://auth.example/token",
                    "response_types_supported": ["code"],
                    "token_endpoint_auth_methods_supported": ["client_secret_basic"],
                }),
            )
            .json_ok(
                "POST",
                "https://auth.example/token",
                json!({"access_token": "AT", "token_type": "Bearer"}),
            );
        // Seed a verifier so the code exchange has one.
        vault.set(
            &crate::mcp_auth_provider::oauth_row_key(
                "MCP_X_OAUTH",
                crate::mcp_auth_provider::OAuthRowKind::Verifier,
            ),
            "v1",
        );
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        engine.auth(oauth_request(Some("code-1"))).unwrap();
        // No DCR was attempted.
        assert!(engine
            .http
            .find("POST", "https://auth.example/register")
            .is_none());
        let token_req = engine
            .http
            .find("POST", "https://auth.example/token")
            .unwrap();
        let expected = {
            use base64::Engine as _;
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode("google-client:s3cret")
            )
        };
        assert!(token_req
            .headers
            .contains(&("Authorization".to_string(), expected)));
        let form: HashMap<String, String> =
            url::form_urlencoded::parse(token_req.body.as_deref().unwrap().as_bytes())
                .into_owned()
                .collect();
        assert!(!form.contains_key("client_secret"));
        assert!(!form.contains_key("client_id"));
    }

    #[test]
    fn a_refresh_token_is_exchanged_and_preserved_when_the_server_does_not_rotate_it() {
        let mut vault = FakeVault::default();
        {
            let mut provider = VaultOAuthClientProvider::new(
                &mut vault,
                VaultOAuthOptions {
                    token_ref: "MCP_X_OAUTH".into(),
                    redirect_url: "http://127.0.0.1:9999/callback".into(),
                    scopes: None,
                    client_name: None,
                },
            );
            provider.save_discovery_state(&json!({
                "authorizationServerUrl": "https://auth.example",
                "authorizationServerMetadata": {
                    "authorization_endpoint": "https://auth.example/authorize",
                    "token_endpoint": "https://auth.example/token",
                    "response_types_supported": ["code"],
                },
                "resourceMetadata": {"resource": "https://mcp.example/mcp"},
            }));
            provider.save_client_information(&json!({"client_id": "c1"}));
            provider.save_tokens(
                &json!({"access_token": "old", "token_type": "Bearer", "refresh_token": "RT"}),
            );
        }
        let http = FakeHttp::default().json_ok(
            "POST",
            "https://auth.example/token",
            json!({"access_token": "new-at", "token_type": "Bearer"}),
        );
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        let outcome = engine.auth(oauth_request(None)).unwrap();
        assert_eq!(outcome, AuthOutcome::Authorized);
        let token_req = engine
            .http
            .find("POST", "https://auth.example/token")
            .unwrap();
        let form: HashMap<String, String> =
            url::form_urlencoded::parse(token_req.body.as_deref().unwrap().as_bytes())
                .into_owned()
                .collect();
        assert_eq!(form["grant_type"], "refresh_token");
        assert_eq!(form["refresh_token"], "RT");
        let provider = VaultOAuthClientProvider::new(
            &mut vault,
            VaultOAuthOptions {
                token_ref: "MCP_X_OAUTH".into(),
                redirect_url: "http://127.0.0.1:9999/callback".into(),
                scopes: None,
                client_name: None,
            },
        );
        let tokens = provider.tokens().unwrap().unwrap();
        assert_eq!(tokens["access_token"], "new-at");
        assert_eq!(tokens["refresh_token"], "RT"); // preserved
    }

    #[test]
    fn an_invalid_client_error_invalidates_everything_and_retries_once() {
        let mut vault = FakeVault::default();
        {
            let mut provider = VaultOAuthClientProvider::new(
                &mut vault,
                VaultOAuthOptions {
                    token_ref: "MCP_X_OAUTH".into(),
                    redirect_url: "http://127.0.0.1:9999/callback".into(),
                    scopes: None,
                    client_name: None,
                },
            );
            provider.save_discovery_state(&json!({
                "authorizationServerUrl": "https://auth.example",
                "authorizationServerMetadata": {
                    "authorization_endpoint": "https://auth.example/authorize",
                    "token_endpoint": "https://auth.example/token",
                    "registration_endpoint": "https://auth.example/register",
                    "response_types_supported": ["code"],
                },
                "resourceMetadata": {"resource": "https://mcp.example/mcp"},
            }));
            provider.save_client_information(&json!({"client_id": "stale"}));
            provider.save_tokens(
                &json!({"access_token": "old", "token_type": "Bearer", "refresh_token": "RT"}),
            );
        }
        // First attempt: the refresh is rejected with invalid_client. The SDK
        // retry invalidates EVERY credential (discovery, client, tokens,
        // verifier), so the second attempt re-discovers, registers a new client
        // and starts a fresh authorization flow.
        let http = FakeHttp::default()
            .on(
                "POST",
                "https://auth.example/token",
                HttpResponse {
                    status: 401,
                    body: json!({"error": "invalid_client", "error_description": "client gone"}).to_string(),
                },
            )
            .json_ok(
                "GET",
                "https://mcp.example/.well-known/oauth-protected-resource/mcp",
                json!({"resource": "https://mcp.example/mcp", "authorization_servers": ["https://auth.example"]}),
            )
            .json_ok(
                "GET",
                "https://auth.example/.well-known/oauth-authorization-server",
                json!({
                    "authorization_endpoint": "https://auth.example/authorize",
                    "token_endpoint": "https://auth.example/token",
                    "registration_endpoint": "https://auth.example/register",
                    "response_types_supported": ["code"],
                }),
            )
            .json_ok("POST", "https://auth.example/register", json!({"client_id": "fresh"}));
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        let outcome = engine.auth(oauth_request(None)).unwrap();
        let AuthOutcome::Redirect {
            authorization_url: Some(url),
        } = outcome
        else {
            panic!("expected a fresh authorization flow after the retry");
        };
        assert!(url.contains("client_id=fresh"));
        // Two token attempts (refresh, rejected) — then the retry never
        // refreshed again because the tokens were invalidated.
        let token_posts = engine
            .http
            .requests
            .iter()
            .filter(|r| r.method == "POST" && r.url == "https://auth.example/token")
            .count();
        assert_eq!(token_posts, 1);
        // The client row was replaced by the new registration.
        let provider = VaultOAuthClientProvider::new(
            &mut vault,
            VaultOAuthOptions {
                token_ref: "MCP_X_OAUTH".into(),
                redirect_url: "http://127.0.0.1:9999/callback".into(),
                scopes: None,
                client_name: None,
            },
        );
        assert_eq!(
            provider.client_information().unwrap().unwrap()["client_id"],
            "fresh"
        );
        assert!(provider.tokens().unwrap().is_none());
    }

    #[test]
    fn an_invalid_grant_on_refresh_only_invalidates_the_tokens_and_starts_a_new_flow() {
        let mut vault = FakeVault::default();
        {
            let mut provider = VaultOAuthClientProvider::new(
                &mut vault,
                VaultOAuthOptions {
                    token_ref: "MCP_X_OAUTH".into(),
                    redirect_url: "http://127.0.0.1:9999/callback".into(),
                    scopes: None,
                    client_name: None,
                },
            );
            provider.save_discovery_state(&json!({
                "authorizationServerUrl": "https://auth.example",
                "authorizationServerMetadata": {
                    "authorization_endpoint": "https://auth.example/authorize",
                    "token_endpoint": "https://auth.example/token",
                    "response_types_supported": ["code"],
                },
                "resourceMetadata": {"resource": "https://mcp.example/mcp"},
            }));
            provider.save_client_information(&json!({"client_id": "c1"}));
            provider.save_tokens(
                &json!({"access_token": "old", "token_type": "Bearer", "refresh_token": "RT"}),
            );
        }
        let http = FakeHttp::default().on(
            "POST",
            "https://auth.example/token",
            HttpResponse {
                status: 400,
                body: json!({"error": "invalid_grant", "error_description": "revoked"}).to_string(),
            },
        );
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        let AuthOutcome::Redirect {
            authorization_url: Some(url),
        } = engine.auth(oauth_request(None)).unwrap()
        else {
            panic!("expected a fresh authorization flow");
        };
        // Client + discovery survive; only the tokens are gone.
        assert!(url.contains("client_id=c1"));
        assert_eq!(
            engine.http.requests.len(),
            1,
            "no re-discovery on invalid_grant"
        );
        let provider = VaultOAuthClientProvider::new(
            &mut vault,
            VaultOAuthOptions {
                token_ref: "MCP_X_OAUTH".into(),
                redirect_url: "http://127.0.0.1:9999/callback".into(),
                scopes: None,
                client_name: None,
            },
        );
        assert!(provider.tokens().unwrap().is_none());
        assert!(provider.client_information().unwrap().is_some());
    }

    #[test]
    fn select_client_auth_method_follows_the_sdk_priority_order() {
        let public = json!({"client_id": "c"});
        let secret = json!({"client_id": "c", "client_secret": "s"});
        assert_eq!(select_client_auth_method(&public, &[]), "none");
        assert_eq!(
            select_client_auth_method(&secret, &[]),
            "client_secret_basic"
        );
        assert_eq!(
            select_client_auth_method(&secret, &["client_secret_post".into()]),
            "client_secret_post"
        );
        assert_eq!(
            select_client_auth_method(&secret, &["none".into(), "client_secret_post".into()]),
            "client_secret_post"
        );
        assert_eq!(select_client_auth_method(&public, &["none".into()]), "none");
        // A valid DCR hint the server lists wins over the secret.
        let hinted = json!({"client_id": "c", "client_secret": "s", "token_endpoint_auth_method": "client_secret_post"});
        assert_eq!(
            select_client_auth_method(
                &hinted,
                &["client_secret_basic".into(), "client_secret_post".into()]
            ),
            "client_secret_post"
        );
        // A hint the server does NOT list is ignored.
        assert_eq!(
            select_client_auth_method(&hinted, &["client_secret_basic".into()]),
            "client_secret_basic"
        );
    }

    #[test]
    fn discovery_urls_match_the_sdk_order() {
        let root = build_discovery_urls("https://auth.example").unwrap();
        assert_eq!(
            root,
            vec![
                (
                    "https://auth.example/.well-known/oauth-authorization-server".to_string(),
                    "oauth"
                ),
                (
                    "https://auth.example/.well-known/openid-configuration".to_string(),
                    "oidc"
                ),
            ]
        );
        let pathed = build_discovery_urls("https://auth.example/tenant/").unwrap();
        assert_eq!(
            pathed,
            vec![
                (
                    "https://auth.example/.well-known/oauth-authorization-server/tenant"
                        .to_string(),
                    "oauth"
                ),
                (
                    "https://auth.example/.well-known/openid-configuration/tenant".to_string(),
                    "oidc"
                ),
                (
                    "https://auth.example/tenant/.well-known/openid-configuration".to_string(),
                    "oidc"
                ),
            ]
        );
    }

    #[test]
    fn well_known_paths_and_resource_matching_mirror_the_sdk() {
        assert_eq!(
            build_well_known_path("oauth-protected-resource", "/mcp"),
            "/.well-known/oauth-protected-resource/mcp"
        );
        assert_eq!(
            build_well_known_path("oauth-protected-resource", "/"),
            "/.well-known/oauth-protected-resource"
        );
        assert_eq!(
            resource_url_from_server_url("https://mcp.example/x?a=1#frag").unwrap(),
            "https://mcp.example/x?a=1"
        );
        assert!(
            check_resource_allowed("https://mcp.example/api/users", "https://mcp.example/api")
                .unwrap()
        );
        assert!(
            !check_resource_allowed("https://mcp.example/api123", "https://mcp.example/api")
                .unwrap()
        );
        assert!(
            !check_resource_allowed("https://other.example/api", "https://mcp.example/api")
                .unwrap()
        );
    }

    #[test]
    fn token_errors_classify_into_the_retry_and_swallow_buckets() {
        let invalid_client = parse_error_response(
            401,
            r#"{"error":"invalid_client","error_description":"nope"}"#,
        );
        assert_eq!(invalid_client.kind, OAuthErrorKind::InvalidClient);
        assert_eq!(invalid_client.message, "nope");
        let invalid_grant = parse_error_response(400, r#"{"error":"invalid_grant"}"#);
        assert_eq!(invalid_grant.kind, OAuthErrorKind::InvalidGrant);
        assert_eq!(invalid_grant.message, "");
        let access_denied = parse_error_response(400, r#"{"error":"access_denied"}"#);
        assert_eq!(
            access_denied.kind,
            OAuthErrorKind::OAuthOther("access_denied".into())
        );
        assert!(!access_denied.is_swallowed_refresh_error());
        let unknown = parse_error_response(400, r#"{"error":"weird_new_code"}"#);
        assert_eq!(unknown.kind, OAuthErrorKind::Server);
        assert!(unknown.is_swallowed_refresh_error());
        let raw = parse_error_response(500, "<html>oops</html>");
        assert_eq!(raw.kind, OAuthErrorKind::Server);
        assert!(raw
            .message
            .contains("HTTP 500: Invalid OAuth error response"));
        assert!(raw.message.contains("Raw body: <html>oops</html>"));
    }

    #[test]
    fn an_offline_access_scope_adds_prompt_consent() {
        let metadata = json!({
            "authorization_endpoint": "https://auth.example/authorize",
            "token_endpoint": "https://auth.example/token",
            "response_types_supported": ["code"],
        });
        let (url, _) = start_authorization(
            "https://auth.example",
            Some(&metadata),
            &json!({"client_id": "c1"}),
            "http://127.0.0.1:1/callback",
            Some("read offline_access"),
            None,
        )
        .unwrap();
        assert!(url.contains("prompt=consent"));
        assert!(url.contains("scope=read+offline_access"));
    }

    #[test]
    fn a_server_without_pkce_support_is_rejected_like_the_sdk() {
        let metadata = json!({
            "authorization_endpoint": "https://auth.example/authorize",
            "token_endpoint": "https://auth.example/token",
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["plain"],
        });
        let err = start_authorization(
            "https://auth.example",
            Some(&metadata),
            &json!({"client_id": "c1"}),
            "http://127.0.0.1:1/callback",
            None,
            None,
        )
        .err()
        .unwrap();
        assert_eq!(
            err.message,
            "Incompatible auth server: does not support code challenge method S256"
        );
        let no_code = json!({
            "authorization_endpoint": "https://auth.example/authorize",
            "token_endpoint": "https://auth.example/token",
            "response_types_supported": ["token"],
        });
        let err = start_authorization(
            "https://auth.example",
            Some(&no_code),
            &json!({"client_id": "c1"}),
            "http://127.0.0.1:1/callback",
            None,
            None,
        )
        .err()
        .unwrap();
        assert_eq!(
            err.message,
            "Incompatible auth server: does not support response type code"
        );
    }

    #[test]
    fn server_error_is_swallowed_and_every_other_registered_code_is_rethrown() {
        // SDK OAUTH_ERRORS: `server_error` is `ServerError` itself, so the
        // refresh branch swallows it into a fresh authorization flow.
        let server = parse_error_response(500, r#"{"error":"server_error"}"#);
        assert_eq!(server.kind, OAuthErrorKind::Server);
        assert!(server.is_swallowed_refresh_error());
        // The remaining registered codes are concrete OAuthError subclasses,
        // not ServerError: a refresh carrying one is rethrown.
        for code in [
            "unsupported_response_type",
            "unsupported_token_type",
            "invalid_token",
            "method_not_allowed",
            "too_many_requests",
            "invalid_client_metadata",
            "insufficient_scope",
            "invalid_target",
        ] {
            let err = parse_error_response(400, &json!({ "error": code }).to_string());
            assert_eq!(
                err.kind,
                OAuthErrorKind::OAuthOther(code.to_string()),
                "{code}"
            );
            assert!(!err.is_swallowed_refresh_error(), "{code} must be rethrown");
        }
    }

    #[test]
    fn a_malformed_protected_resource_metadata_document_falls_back_to_the_origin() {
        // A 200 PRM that fails the SDK schema (here `resource` is not a URL)
        // is an error, swallowed by `discover_oauth_server_info` so the server
        // origin becomes the authorization server with no resource param.
        let prm_url = "https://mcp.example/.well-known/oauth-protected-resource/mcp";
        let malformed_cases = [
            json!({}),
            json!({ "resource": "not-a-url" }),
            json!({ "resource": "https://mcp.example/mcp", "authorization_servers": ["nope"] }),
            json!({ "resource": "https://mcp.example/mcp", "authorization_servers": [7] }),
        ];
        for case in malformed_cases {
            let mut http = FakeHttp::default().json_ok("GET", prm_url, case.clone());
            let err = discover_oauth_protected_resource_metadata(
                &mut http,
                "https://mcp.example/mcp",
                None,
                LATEST_PROTOCOL_VERSION,
            )
            .err()
            .unwrap_or_else(|| panic!("expected an error for {case}"));
            assert!(
                err.message
                    .contains("invalid OAuth protected resource metadata"),
                "{case}: {}",
                err.message
            );
        }
        let http = FakeHttp::default()
            .json_ok("GET", prm_url, json!({ "resource": "not-a-url" }))
            .on(
                "GET",
                "https://mcp.example/.well-known/oauth-authorization-server",
                HttpResponse {
                    status: 404,
                    body: String::new(),
                },
            )
            .json_ok(
                "GET",
                "https://mcp.example/.well-known/openid-configuration",
                json!({
                    "issuer": "https://mcp.example",
                    "authorization_endpoint": "https://mcp.example/authorize",
                    "token_endpoint": "https://mcp.example/token",
                    "registration_endpoint": "https://mcp.example/register",
                    "response_types_supported": ["code"],
                }),
            )
            .json_ok(
                "POST",
                "https://mcp.example/register",
                json!({ "client_id": "c2" }),
            );
        let mut vault = FakeVault::default();
        let mut engine = LiveOAuthAuthEngine::new(&mut vault, http);
        let AuthOutcome::Redirect {
            authorization_url: Some(url),
        } = engine.auth(oauth_request(None)).unwrap()
        else {
            panic!("expected redirect");
        };
        assert!(url.starts_with("https://mcp.example/authorize?"));
        assert!(!url.contains("resource="));
    }

    #[test]
    fn start_authorization_overwrites_prefilled_query_params_like_search_params_set() {
        let metadata = json!({
            "authorization_endpoint": "https://auth.example/authorize?scope=old&resource=https://old.example&prompt=none&keep=1",
            "token_endpoint": "https://auth.example/token",
            "response_types_supported": ["code"],
        });
        let (url, _) = start_authorization(
            "https://auth.example",
            Some(&metadata),
            &json!({"client_id": "c1"}),
            "http://127.0.0.1:1/callback",
            Some("read offline_access"),
            Some("https://new.example/mcp"),
        )
        .unwrap();
        let parsed = Url::parse(&url).unwrap();
        let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        let values = |key: &str| {
            pairs
                .iter()
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>()
        };
        // `searchParams.set` replaces: the endpoint's prefilled values are gone.
        assert_eq!(values("scope"), vec!["read offline_access"]);
        assert_eq!(values("resource"), vec!["https://new.example/mcp"]);
        assert_eq!(values("response_type"), vec!["code"]);
        assert_eq!(values("client_id"), vec!["c1"]);
        assert_eq!(values("redirect_uri"), vec!["http://127.0.0.1:1/callback"]);
        assert_eq!(values("code_challenge_method"), vec!["S256"]);
        // Unrelated params stay, and `prompt` is appended like the SDK does.
        assert_eq!(values("keep"), vec!["1"]);
        assert_eq!(values("prompt"), vec!["none", "consent"]);
    }

    #[test]
    fn reqwest_oauth_http_follows_redirects_like_fetch() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                if req.starts_with("GET /start ") {
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    );
                } else {
                    let body = "{\"ok\":true}";
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                }
            }
        });
        let mut http = ReqwestOAuthHttp::new(5_000);
        let res = http
            .send(&HttpRequest {
                method: "GET",
                url: format!("http://127.0.0.1:{port}/start"),
                headers: vec![],
                body: None,
            })
            .unwrap();
        assert_eq!(res.status, 200);
        assert_eq!(res.body, "{\"ok\":true}");
        handle.join().unwrap();
    }
}
