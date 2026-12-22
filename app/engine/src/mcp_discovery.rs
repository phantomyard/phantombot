//! MCP server discovery from a pasted setup link (`src/mcp/discovery.ts`).
//!
//! Best-effort reconnaissance: given a URL the operator pasted ("Learn More",
//! a setup doc), fetch it, probe any MCP endpoint, and hand the agent a
//! structured suggestion — likely transport, which of the three auth methods
//! applies, scopes spotted, and the one setup step to relay to the user. The
//! agent reviews it, calls `mcp add`, and asks for the one credential. If
//! nothing conclusive is found the result says so and the agent declines
//! rather than half-configuring. Read-only; no secrets.
//!
//! Unrouted until R9 (`mcp add --discover` hands over to the TypeScript
//! engine today).

use std::time::Duration;

use regex::Regex;

/// Default fetch/probe budget (`timeoutSignal(8000)`).
pub const DISCOVERY_TIMEOUT_MS: u64 = 8_000;

/// `SuggestedAuth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestedAuth {
    Env,
    Header,
    Oauth,
    None,
    Unknown,
}

impl SuggestedAuth {
    pub fn as_str(&self) -> &'static str {
        match self {
            SuggestedAuth::Env => "env",
            SuggestedAuth::Header => "header",
            SuggestedAuth::Oauth => "oauth",
            SuggestedAuth::None => "none",
            SuggestedAuth::Unknown => "unknown",
        }
    }
}

/// `DiscoverySuggestion`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoverySuggestion {
    /// `"stdio"` / `"http"` when determinable.
    pub transport: Option<String>,
    /// stdio: the launch command spotted (e.g. `npx`).
    pub command: Option<String>,
    /// stdio: the args spotted.
    pub args: Option<Vec<String>>,
    /// http: the MCP endpoint URL.
    pub url: Option<String>,
    pub auth: SuggestedAuth,
    /// OAuth scopes spotted in the doc, if any.
    pub scopes: Option<Vec<String>>,
    /// Notes + the setup step the agent should relay.
    pub notes: Vec<String>,
    /// True when enough was found to draft a registration.
    pub actionable: bool,
}

/// One HTTP answer: `{status?, wwwAuthenticate?, error?}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub status: Option<u16>,
    pub www_authenticate: Option<String>,
    pub error: Option<String>,
}

impl ProbeResult {
    fn status(status: u16, www_authenticate: Option<String>) -> Self {
        ProbeResult {
            status: Some(status),
            www_authenticate,
            error: None,
        }
    }

    fn failure(message: impl Into<String>) -> Self {
        ProbeResult {
            status: None,
            www_authenticate: None,
            error: Some(message.into()),
        }
    }
}

/// The network seam: the two fetches discovery makes.
pub trait DiscoveryFetcher {
    /// `fetch(url, {method: "POST", headers: {accept: "application/json, text/event-stream"}})`
    fn probe(&mut self, url: &str, timeout_ms: u64) -> ProbeResult;
    /// `fetch(url, {headers: {accept: "text/html,text/markdown,*/*"}})` → body text.
    fn fetch_text(&mut self, url: &str, timeout_ms: u64) -> Result<String, String>;
}

/// The real fetch: one reqwest request per call, rustls via ring.
pub struct LiveDiscoveryFetcher;

impl LiveDiscoveryFetcher {
    fn client(timeout_ms: u64) -> Result<reqwest::Client, String> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .build()
            .map_err(|e| e.to_string())
    }

    fn block<F>(fut: F, timeout_ms: u64) -> Result<reqwest::Response, String>
    where
        F: std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async {
            fut.await.map_err(|e| {
                if e.is_timeout() {
                    format!("timed out after {timeout_ms}ms")
                } else {
                    e.to_string()
                }
            })
        })
    }
}

impl DiscoveryFetcher for LiveDiscoveryFetcher {
    fn probe(&mut self, url: &str, timeout_ms: u64) -> ProbeResult {
        let client = match LiveDiscoveryFetcher::client(timeout_ms) {
            Ok(c) => c,
            Err(e) => return ProbeResult::failure(e),
        };
        let req = client
            .post(url)
            .header("accept", "application/json, text/event-stream");
        match LiveDiscoveryFetcher::block(req.send(), timeout_ms) {
            Ok(res) => {
                let www = res
                    .headers()
                    .get("www-authenticate")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                ProbeResult::status(res.status().as_u16(), www)
            }
            Err(e) => ProbeResult::failure(e),
        }
    }

    fn fetch_text(&mut self, url: &str, timeout_ms: u64) -> Result<String, String> {
        let client = LiveDiscoveryFetcher::client(timeout_ms)?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async {
            let res = client
                .get(url)
                .header("accept", "text/html,text/markdown,*/*")
                .send()
                .await
                .map_err(|e| {
                    if e.is_timeout() {
                        format!("timed out after {timeout_ms}ms")
                    } else {
                        e.to_string()
                    }
                })?;
            res.text().await.map_err(|e| e.to_string())
        })
    }
}

/// `probeHttpEndpoint`: a bare POST with no body is enough to see the auth
/// posture — MCP servers reject unauthenticated calls with 401 +
/// `WWW-Authenticate` (RFC 9728).
pub fn probe_http_endpoint_with(
    fetcher: &mut dyn DiscoveryFetcher,
    url: &str,
    timeout_ms: u64,
) -> ProbeResult {
    fetcher.probe(url, timeout_ms)
}

/// [`probe_http_endpoint_with`] against the live network.
pub fn probe_http_endpoint(url: &str, timeout_ms: u64) -> ProbeResult {
    probe_http_endpoint_with(&mut LiveDiscoveryFetcher, url, timeout_ms)
}

/// `\bAPI[_ -]?KEY\b|access token|personal access token`, case-insensitive.
fn mentions_api_key(body: &str) -> bool {
    Regex::new(r"(?i)\bAPI[_ -]?KEY\b|access token|personal access token")
        .unwrap()
        .is_match(body)
}

/// `\boauth\b|authorize|authorization server|sign in with`, case-insensitive.
fn mentions_oauth(body: &str) -> bool {
    Regex::new(r"(?i)\boauth\b|authorize|authorization server|sign in with")
        .unwrap()
        .is_match(body)
}

/// `/\/(mcp|sse)(\/|$)/i.test(pathname)`.
fn looks_like_endpoint(pathname: &str) -> bool {
    let lower = pathname.to_ascii_lowercase();
    for marker in ["/mcp", "/sse"] {
        let mut from = 0;
        while let Some(idx) = lower[from..].find(marker) {
            let end = from + idx + marker.len();
            if end == lower.len() || lower[end..].starts_with('/') {
                return true;
            }
            from = from + idx + 1;
        }
    }
    false
}

/// `/(bearer|oauth|resource_metadata)/i`.
fn challenge_is_oauth(header: &str) -> bool {
    Regex::new(r"(?i)bearer|oauth|resource_metadata")
        .unwrap()
        .is_match(header)
}

/// The `npx …` launch command the docs mention, if any.
fn find_npx(body: &str) -> Option<String> {
    Regex::new(r"(?i)npx\s+(-y\s+)?[@a-z0-9/._-]+(\s+[@a-z0-9/._-]+)*")
        .unwrap()
        .find(body)
        .map(|m| m.as_str().to_string())
}

/// The remote MCP endpoint the docs mention, if any.
fn find_endpoint(body: &str) -> Option<String> {
    Regex::new(r#"(?i)https?://[^\s"'<>)]+/(?:mcp|sse)(?:[^\s"'<>)]*)"#)
        .unwrap()
        .find(body)
        .map(|m| m.as_str().to_string())
}

/// `discoverFromUrl`: analyse a pasted URL. Never fails — on any error it
/// returns an unactionable suggestion with the reason in `notes`.
pub fn discover_from_url_with(
    fetcher: &mut dyn DiscoveryFetcher,
    raw_url: &str,
    timeout_ms: u64,
) -> DiscoverySuggestion {
    let mut notes: Vec<String> = Vec::new();
    let url = match reqwest::Url::parse(raw_url) {
        Ok(u) => u,
        Err(_) => {
            return DiscoverySuggestion {
                transport: None,
                command: None,
                args: None,
                url: None,
                auth: SuggestedAuth::Unknown,
                scopes: None,
                notes: vec![format!("'{raw_url}' is not a valid URL")],
                actionable: false,
            }
        }
    };
    let href = url.as_str().to_string();

    // If the path smells like an MCP endpoint, treat the URL itself as the
    // server.
    if looks_like_endpoint(url.path()) {
        let probe = probe_http_endpoint_with(fetcher, &href, timeout_ms);
        if probe.status == Some(401) || probe.www_authenticate.is_some() {
            let header = probe.www_authenticate.clone().unwrap_or_default();
            let oauth = challenge_is_oauth(&header);
            notes.push(if oauth {
                "Endpoint returned 401 with an OAuth challenge → use --oauth and run `mcp login`."
                    .to_string()
            } else {
                "Endpoint requires a token → use --header with a bearer token the user generates."
                    .to_string()
            });
            return DiscoverySuggestion {
                transport: Some("http".to_string()),
                command: None,
                args: None,
                url: Some(href),
                auth: if oauth {
                    SuggestedAuth::Oauth
                } else {
                    SuggestedAuth::Header
                },
                scopes: None,
                notes,
                actionable: true,
            };
        }
        if let Some(status) = probe.status {
            if status < 400 {
                notes.push(
                    "Endpoint answered without auth → register as http with --url and no auth."
                        .to_string(),
                );
                return DiscoverySuggestion {
                    transport: Some("http".to_string()),
                    command: None,
                    args: None,
                    url: Some(href),
                    auth: SuggestedAuth::None,
                    scopes: None,
                    notes,
                    actionable: true,
                };
            }
        }
        let why = probe
            .status
            .map(|s| s.to_string())
            .or(probe.error)
            .unwrap_or_else(|| "no response".to_string());
        notes.push(format!("Probe inconclusive ({why})."));
    }

    // Otherwise fetch the doc and scan for install/auth hints.
    let body = match fetcher.fetch_text(&href, timeout_ms) {
        Ok(text) => text.chars().take(200_000).collect::<String>(),
        Err(e) => {
            notes.push(format!("Could not fetch the page: {e}"));
            return DiscoverySuggestion {
                transport: None,
                command: None,
                args: None,
                url: None,
                auth: SuggestedAuth::Unknown,
                scopes: None,
                notes,
                actionable: false,
            };
        }
    };

    let npx = find_npx(&body);
    let endpoint = find_endpoint(&body);
    let api_key = mentions_api_key(&body);
    let oauth = mentions_oauth(&body);

    if let Some(npx) = npx {
        let parts: Vec<String> = npx.split_whitespace().map(|s| s.to_string()).collect();
        notes.push(format!(
            "Found a stdio launch command in the docs: `{npx}`."
        ));
        if api_key {
            notes.push(
                "Docs mention an API key → use --env-secret and ask the user to paste it."
                    .to_string(),
            );
        }
        return DiscoverySuggestion {
            transport: Some("stdio".to_string()),
            command: parts.first().cloned(),
            args: Some(parts[1..].to_vec()),
            url: None,
            auth: if api_key {
                SuggestedAuth::Env
            } else {
                SuggestedAuth::None
            },
            scopes: None,
            notes,
            actionable: true,
        };
    }

    if let Some(endpoint) = endpoint {
        notes.push(format!(
            "Found a remote MCP endpoint in the docs: {endpoint}."
        ));
        let auth = if oauth {
            SuggestedAuth::Oauth
        } else if api_key {
            SuggestedAuth::Header
        } else {
            SuggestedAuth::Unknown
        };
        if auth == SuggestedAuth::Unknown {
            notes.push(
                "Could not tell the auth method from the docs — probe with `mcp status` after adding, or ask the user."
                    .to_string(),
            );
        }
        return DiscoverySuggestion {
            transport: Some("http".to_string()),
            command: None,
            args: None,
            url: Some(endpoint),
            auth,
            scopes: None,
            notes,
            actionable: auth != SuggestedAuth::Unknown,
        };
    }

    notes.push(
        "Couldn't find a stdio command or a remote MCP endpoint on this page. Ask the user for the server's setup details, or treat it as unsupported."
            .to_string(),
    );
    DiscoverySuggestion {
        transport: None,
        command: None,
        args: None,
        url: None,
        auth: SuggestedAuth::Unknown,
        scopes: None,
        notes,
        actionable: false,
    }
}

/// [`discover_from_url_with`] against the live network.
pub fn discover_from_url(raw_url: &str, timeout_ms: u64) -> DiscoverySuggestion {
    discover_from_url_with(&mut LiveDiscoveryFetcher, raw_url, timeout_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubFetcher {
        probe_result: ProbeResult,
        page: Result<String, String>,
        calls: Vec<String>,
    }

    impl StubFetcher {
        fn new() -> Self {
            StubFetcher {
                probe_result: ProbeResult::failure("unused"),
                page: Err("unused".to_string()),
                calls: Vec::new(),
            }
        }

        fn with_probe(mut self, status: u16, www: Option<&str>) -> Self {
            self.probe_result = ProbeResult::status(status, www.map(|s| s.to_string()));
            self
        }

        fn with_probe_error(mut self, msg: &str) -> Self {
            self.probe_result = ProbeResult::failure(msg);
            self
        }

        fn with_page(mut self, body: &str) -> Self {
            self.page = Ok(body.to_string());
            self
        }

        fn with_page_error(mut self, msg: &str) -> Self {
            self.page = Err(msg.to_string());
            self
        }
    }

    impl DiscoveryFetcher for StubFetcher {
        fn probe(&mut self, url: &str, _timeout_ms: u64) -> ProbeResult {
            self.calls.push(format!("POST {url}"));
            self.probe_result.clone()
        }

        fn fetch_text(&mut self, url: &str, _timeout_ms: u64) -> Result<String, String> {
            self.calls.push(format!("GET {url}"));
            self.page.clone()
        }
    }

    #[test]
    fn invalid_url_is_unactionable_with_the_ts_note() {
        let mut f = StubFetcher::new();
        let s = discover_from_url_with(&mut f, "not a url", 8000);
        assert_eq!(s.auth, SuggestedAuth::Unknown);
        assert!(!s.actionable);
        assert_eq!(s.notes, vec!["'not a url' is not a valid URL"]);
        assert!(f.calls.is_empty());
    }

    #[test]
    fn mcp_endpoint_401_with_bearer_challenge_suggests_oauth() {
        let mut f = StubFetcher::new().with_probe(401, Some("Bearer resource_metadata=\"x\""));
        let s = discover_from_url_with(&mut f, "https://example.com/mcp", 8000);
        assert_eq!(s.transport.as_deref(), Some("http"));
        assert_eq!(s.url.as_deref(), Some("https://example.com/mcp"));
        assert_eq!(s.auth, SuggestedAuth::Oauth);
        assert!(s.actionable);
        assert_eq!(
            s.notes,
            vec![
                "Endpoint returned 401 with an OAuth challenge → use --oauth and run `mcp login`."
            ]
        );
        assert_eq!(f.calls, vec!["POST https://example.com/mcp"]);
    }

    #[test]
    fn mcp_endpoint_401_without_oauth_keyword_suggests_header() {
        let mut f = StubFetcher::new().with_probe(401, None);
        let s = discover_from_url_with(&mut f, "https://example.com/sse", 8000);
        assert_eq!(s.transport.as_deref(), Some("http"));
        assert_eq!(s.auth, SuggestedAuth::Header);
        assert!(s.actionable);
        assert_eq!(
            s.notes,
            vec![
                "Endpoint requires a token → use --header with a bearer token the user generates."
            ]
        );
    }

    #[test]
    fn www_authenticate_alone_counts_as_a_challenge() {
        let mut f = StubFetcher::new().with_probe(200, Some("Basic realm=\"x\""));
        let s = discover_from_url_with(&mut f, "https://example.com/mcp/", 8000);
        assert_eq!(s.auth, SuggestedAuth::Header);
        assert!(s.actionable);
    }

    #[test]
    fn endpoint_answering_without_auth_is_none() {
        let mut f = StubFetcher::new().with_probe(200, None);
        let s = discover_from_url_with(&mut f, "https://example.com/api/mcp", 8000);
        assert_eq!(s.transport.as_deref(), Some("http"));
        assert_eq!(s.auth, SuggestedAuth::None);
        assert!(s.actionable);
        assert_eq!(
            s.notes,
            vec!["Endpoint answered without auth → register as http with --url and no auth."]
        );
    }

    #[test]
    fn inconclusive_probe_falls_through_to_the_doc_scan() {
        let mut f = StubFetcher::new()
            .with_probe(500, None)
            .with_page("<html>nothing here</html>");
        let s = discover_from_url_with(&mut f, "https://example.com/mcp", 8000);
        assert_eq!(s.notes[0], "Probe inconclusive (500).");
        assert_eq!(s.auth, SuggestedAuth::Unknown);
        assert!(!s.actionable);
        assert_eq!(f.calls.len(), 2);
    }

    #[test]
    fn probe_error_text_is_used_when_there_is_no_status() {
        let mut f = StubFetcher::new()
            .with_probe_error("timed out after 8000ms")
            .with_page("plain page");
        let s = discover_from_url_with(&mut f, "https://example.com/mcp", 8000);
        assert_eq!(s.notes[0], "Probe inconclusive (timed out after 8000ms).");
    }

    #[test]
    fn doc_fetch_failure_is_unactionable() {
        let mut f = StubFetcher::new().with_page_error("connection refused");
        let s = discover_from_url_with(&mut f, "https://example.com/docs", 8000);
        assert_eq!(s.auth, SuggestedAuth::Unknown);
        assert!(!s.actionable);
        assert_eq!(
            s.notes,
            vec!["Could not fetch the page: connection refused"]
        );
    }

    #[test]
    fn npx_command_in_docs_with_api_key_suggests_env() {
        let mut f = StubFetcher::new().with_page(
            "<p>Run <code>npx -y @modelcontextprotocol/server-github</code> and paste your API key</p>",
        );
        let s = discover_from_url_with(&mut f, "https://example.com/setup", 8000);
        assert_eq!(s.transport.as_deref(), Some("stdio"));
        assert_eq!(s.command.as_deref(), Some("npx"));
        assert_eq!(
            s.args,
            Some(vec![
                "-y".to_string(),
                "@modelcontextprotocol/server-github".to_string()
            ])
        );
        assert_eq!(s.auth, SuggestedAuth::Env);
        assert!(s.actionable);
        assert_eq!(
            s.notes,
            vec![
                "Found a stdio launch command in the docs: `npx -y @modelcontextprotocol/server-github`.",
                "Docs mention an API key → use --env-secret and ask the user to paste it."
            ]
        );
    }

    #[test]
    fn npx_command_without_auth_mentions_is_none() {
        let mut f = StubFetcher::new()
            .with_page("Just run: `npx some-mcp-server --port 3000` for local work");
        let s = discover_from_url_with(&mut f, "https://example.com/setup", 8000);
        assert_eq!(s.transport.as_deref(), Some("stdio"));
        assert_eq!(s.command.as_deref(), Some("npx"));
        assert_eq!(
            s.args,
            Some(vec![
                "some-mcp-server".to_string(),
                "--port".to_string(),
                "3000".to_string()
            ])
        );
        assert_eq!(s.auth, SuggestedAuth::None);
        assert!(s.actionable);
        assert_eq!(s.notes.len(), 1);
    }

    #[test]
    fn remote_endpoint_in_docs_with_oauth_suggests_oauth() {
        let mut f = StubFetcher::new().with_page(
            "Connect to https://mcp.vendor.com/api/mcp using OAuth sign in with your account",
        );
        let s = discover_from_url_with(&mut f, "https://example.com/docs", 8000);
        assert_eq!(s.transport.as_deref(), Some("http"));
        assert_eq!(s.url.as_deref(), Some("https://mcp.vendor.com/api/mcp"));
        assert_eq!(s.auth, SuggestedAuth::Oauth);
        assert!(s.actionable);
        assert_eq!(
            s.notes,
            vec!["Found a remote MCP endpoint in the docs: https://mcp.vendor.com/api/mcp."]
        );
    }

    #[test]
    fn remote_endpoint_with_access_token_suggests_header() {
        let mut f = StubFetcher::new().with_page(
            "Add https://vendor.example/sse and use your personal access token in --header",
        );
        let s = discover_from_url_with(&mut f, "https://example.com/docs", 8000);
        assert_eq!(s.auth, SuggestedAuth::Header);
        assert!(s.actionable);
    }

    #[test]
    fn remote_endpoint_without_auth_hints_is_unknown_and_unactionable() {
        let mut f = StubFetcher::new().with_page("Endpoint: https://vendor.example/mcp");
        let s = discover_from_url_with(&mut f, "https://example.com/docs", 8000);
        assert_eq!(s.transport.as_deref(), Some("http"));
        assert_eq!(s.auth, SuggestedAuth::Unknown);
        assert!(!s.actionable);
        assert_eq!(
            s.notes[1],
            "Could not tell the auth method from the docs — probe with `mcp status` after adding, or ask the user."
        );
    }

    #[test]
    fn nothing_found_is_unactionable_with_the_fallback_note() {
        let mut f = StubFetcher::new().with_page("<p>Welcome to our product page.</p>");
        let s = discover_from_url_with(&mut f, "https://example.com", 8000);
        assert_eq!(s.auth, SuggestedAuth::Unknown);
        assert!(!s.actionable);
        assert_eq!(
            s.notes,
            vec!["Couldn't find a stdio command or a remote MCP endpoint on this page. Ask the user for the server's setup details, or treat it as unsupported."]
        );
    }

    #[test]
    fn npx_wins_over_a_remote_endpoint_when_both_appear() {
        let mut f = StubFetcher::new().with_page("npx foo-mcp then visit https://x.example/mcp");
        let s = discover_from_url_with(&mut f, "https://example.com/docs", 8000);
        assert_eq!(s.transport.as_deref(), Some("stdio"));
        assert_eq!(s.command.as_deref(), Some("npx"));
    }

    #[test]
    fn pathname_endpoint_detection_is_case_insensitive_and_exact() {
        assert!(looks_like_endpoint("/mcp"));
        assert!(looks_like_endpoint("/MCP/"));
        assert!(looks_like_endpoint("/api/sse"));
        assert!(looks_like_endpoint("/api/sse/v1"));
        assert!(!looks_like_endpoint("/mcp-server"));
        assert!(!looks_like_endpoint("/docs"));
    }

    #[test]
    fn challenge_oauth_detection() {
        assert!(challenge_is_oauth("Bearer"));
        assert!(challenge_is_oauth("OAuth realm=\"x\""));
        assert!(challenge_is_oauth("resource_metadata=\"https://x\""));
        assert!(!challenge_is_oauth("Basic realm=\"x\""));
    }

    #[test]
    fn url_href_is_normalized_before_probing() {
        let mut f = StubFetcher::new().with_probe(200, None);
        let s = discover_from_url_with(&mut f, "HTTPS://Example.COM:443/mcp", 8000);
        assert_eq!(s.url.as_deref(), Some("https://example.com/mcp"));
        assert_eq!(f.calls[0], "POST https://example.com/mcp");
    }
}
