//! OAuth login orchestration for `phantombot mcp login` (`src/mcp/login.ts`), R6.
//!
//! Ties together the three small pieces the SDK delegates to us:
//!   - the vault-backed OAuth client provider (tokens/PKCE verifier/DCR state)
//!   - the loopback listener (redirect capture)
//!   - the SDK's `auth()` engine (PKCE + RFC 9728 discovery + RFC 7591 DCR)
//!
//! Two flows, because a headless VPS can't always catch the browser redirect:
//!
//!   [`begin_login`]    -> runs discovery + DCR, surfaces the authorization URL,
//!                         saves the PKCE verifier, and (if the loopback is
//!                         reachable from the user's browser) waits for the
//!                         callback and finishes. Returns AUTHORIZED or PENDING.
//!   [`complete_login`] -> the manual path: the user pasted the `?code=...`
//!                         back; we exchange it using the saved verifier.
//!
//! TypeScript imports the auth engine from `@modelcontextprotocol/sdk` and the
//! provider/loopback from `authProvider.ts` / `loopback.ts`. In Rust those live
//! behind the [`OAuthAuthEngine`] and [`LoopbackHost`] seams: the engine owns
//! what the SDK does with the provider (it builds the vault-backed provider
//! from `token_ref` / `redirect_url` / `scopes` and runs the auth step), and the
//! loopback host owns binding the ephemeral listener.
//!
//! Divergences from TypeScript, noted for parity review:
//! - The authorization URL is delivered through [`AuthOutcome::Redirect`] and
//!   then logged + handed to `on_url`, instead of via the provider's
//!   `onAuthorizationUrl` callback; same order (URL before the redirect result).
//! - Wait errors are matched by substring (`timed out` / `authorization
//!   error`), like the TS regex.

use serde_json::Value;

use crate::log;
use crate::mcp_registry::{McpAuth, McpServerEntry, McpTransport};

/// What `beginLogin` returns: finished, or pending with the URL the operator
/// must open plus the loopback redirect URL to paste back into `--code`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginResult {
    Authorized,
    Pending {
        authorization_url: String,
        redirect_url: String,
    },
}

/// What one `auth()` step returned (`"AUTHORIZED"` or `"REDIRECT"`), plus the
/// authorization URL the provider recorded when a redirect was requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthOutcome {
    Authorized,
    Redirect { authorization_url: Option<String> },
}

impl AuthOutcome {
    /// The SDK's string name, for the `token exchange returned ...` errors.
    pub fn as_str(&self) -> &'static str {
        match self {
            AuthOutcome::Authorized => "AUTHORIZED",
            AuthOutcome::Redirect { .. } => "REDIRECT",
        }
    }
}

impl std::fmt::Display for AuthOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One `auth(provider, { serverUrl, authorizationCode? })` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRequest<'a> {
    pub server_url: &'a str,
    pub token_ref: &'a str,
    pub redirect_url: &'a str,
    pub scopes: Option<&'a [String]>,
    pub authorization_code: Option<&'a str>,
}

/// The SDK `auth()` engine seam (PKCE + RFC 9728 discovery + RFC 7591 DCR).
pub trait OAuthAuthEngine {
    fn auth(&mut self, req: AuthRequest<'_>) -> Result<AuthOutcome, String>;
}

/// One started loopback redirect listener.
pub trait LoopbackCapture {
    /// `http://127.0.0.1:<port>/callback` registered as the redirect_uri.
    fn redirect_url(&self) -> &str;
    /// Wait for the browser redirect and return its `code`.
    fn wait_for_code(&mut self, wait_ms: u64) -> Result<String, String>;
    /// Stop listening; always called when `begin_login` returns or fails.
    fn close(&mut self);
}

/// Seam that binds the ephemeral loopback listener (`loopback.ts`).
pub trait LoopbackHost {
    fn start_loopback(&mut self) -> Result<Box<dyn LoopbackCapture + '_>, String>;
}

/// Callback payload when the listener is held open (`onWaiting`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingInfo {
    pub redirect_url: String,
    pub wait_ms: u64,
}

/// `BeginLoginOptions`.
#[derive(Default)]
pub struct BeginLoginOptions<'a> {
    /// Defaults to 0 (do not wait): return pending so the caller can drive the
    /// manual `--code` path.
    pub wait_for_redirect_ms: u64,
    /// Called when the authorization URL is issued.
    pub on_url: Option<&'a mut dyn FnMut(&str)>,
    /// Called before waiting so the caller can surface the manual fallback NOW.
    pub on_waiting: Option<&'a mut dyn FnMut(&WaitingInfo)>,
}

/// The resolved OAuth parts of a registry entry (what `oauthEntry` returns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthEntry<'a> {
    pub url: &'a str,
    pub token_ref: &'a str,
    pub scopes: Option<&'a [String]>,
}

/// Validate that `entry` is a remote http server configured for oauth.
pub fn oauth_entry<'a>(
    server_id: &str,
    entry: &'a McpServerEntry,
) -> Result<OAuthEntry<'a>, String> {
    let Some(url) = entry.url.as_deref() else {
        return Err(format!(
            "server '{server_id}' is not a remote http server — login is only for oauth servers"
        ));
    };
    if entry.transport != McpTransport::Http {
        return Err(format!(
            "server '{server_id}' is not a remote http server — login is only for oauth servers"
        ));
    }
    match &entry.auth {
        McpAuth::OAuth { token_ref, scopes } => Ok(OAuthEntry {
            url,
            token_ref,
            scopes: scopes.as_deref(),
        }),
        other => {
            let kind = match other {
                McpAuth::None => "none",
                McpAuth::Env(_) => "env",
                McpAuth::Header { .. } => "header",
                McpAuth::OAuth { .. } => "oauth",
            };
            Err(format!(
                "server '{server_id}' is not configured for oauth (auth.type is '{kind}')"
            ))
        }
    }
}

fn is_wait_fallback_error(msg: &str) -> bool {
    msg.contains("timed out") || msg.contains("authorization error")
}

/// Begin (and, when the loopback is reachable, finish) an OAuth login. When
/// `wait_for_redirect_ms > 0` we hold open the loopback listener and complete
/// the exchange automatically; otherwise we return pending with the URL so the
/// caller can drive the manual `--code` path.
pub fn begin_login<E: OAuthAuthEngine + ?Sized, L: LoopbackHost + ?Sized>(
    server_id: &str,
    entry: &McpServerEntry,
    engine: &mut E,
    loopback: &mut L,
    opts: BeginLoginOptions<'_>,
) -> Result<LoginResult, String> {
    let BeginLoginOptions {
        wait_for_redirect_ms: wait_ms,
        on_url,
        on_waiting,
    } = opts;
    let oauth = oauth_entry(server_id, entry)?;
    log::info(
        "mcp.oauth.login begin",
        &[
            ("serverId", Value::from(server_id)),
            ("waitForRedirectMs", Value::from(wait_ms)),
        ],
    );
    let mut capture = loopback.start_loopback()?;
    let redirect_url = capture.redirect_url().to_string();
    let result = run_begin_login(
        server_id,
        &oauth,
        &redirect_url,
        engine,
        capture.as_mut(),
        wait_ms,
        on_url,
        on_waiting,
    );
    capture.close();
    result
}

#[allow(clippy::too_many_arguments)]
fn run_begin_login<E: OAuthAuthEngine + ?Sized>(
    server_id: &str,
    oauth: &OAuthEntry<'_>,
    redirect_url: &str,
    engine: &mut E,
    capture: &mut dyn LoopbackCapture,
    wait_ms: u64,
    on_url: Option<&mut dyn FnMut(&str)>,
    on_waiting: Option<&mut dyn FnMut(&WaitingInfo)>,
) -> Result<LoginResult, String> {
    let outcome = engine.auth(AuthRequest {
        server_url: oauth.url,
        token_ref: oauth.token_ref,
        redirect_url,
        scopes: oauth.scopes,
        authorization_code: None,
    })?;
    let authorization_url = match outcome {
        AuthOutcome::Authorized => {
            // Already had a valid token / completed without a redirect.
            log::info(
                "mcp.oauth.login authorized without redirect",
                &[("serverId", Value::from(server_id))],
            );
            return Ok(LoginResult::Authorized);
        }
        AuthOutcome::Redirect { authorization_url } => authorization_url,
    };
    let Some(authorization_url) = authorization_url else {
        return Err("oauth: SDK requested a redirect but produced no URL".to_string());
    };
    log::info(
        "mcp.oauth.login authorization url issued",
        &[("serverId", Value::from(server_id))],
    );
    if let Some(on_url) = on_url {
        on_url(&authorization_url);
    }
    if wait_ms == 0 {
        log::info(
            "mcp.oauth.login pending (no wait requested)",
            &[("serverId", Value::from(server_id))],
        );
        return Ok(LoginResult::Pending {
            authorization_url,
            redirect_url: redirect_url.to_string(),
        });
    }
    // Hold the listener open and let the caller surface the manual fallback
    // NOW (not only on timeout), so a cross-host browser has an escape hatch.
    if let Some(on_waiting) = on_waiting {
        on_waiting(&WaitingInfo {
            redirect_url: redirect_url.to_string(),
            wait_ms,
        });
    }
    let code = match capture.wait_for_code(wait_ms) {
        Ok(code) => code,
        Err(msg) => {
            // Loopback never received the redirect (host unreachable, slow
            // approval, or timeout). Don't hard-fail — the manual `--code` path
            // is still valid, because the PKCE verifier is already saved.
            if is_wait_fallback_error(&msg) {
                log::warn(
                    "mcp.oauth.login redirect not captured — falling back to manual code",
                    &[
                        ("serverId", Value::from(server_id)),
                        ("reason", Value::from(msg.as_str())),
                    ],
                );
                return Ok(LoginResult::Pending {
                    authorization_url,
                    redirect_url: redirect_url.to_string(),
                });
            }
            return Err(msg);
        }
    };
    log::info(
        "mcp.oauth.login redirect captured — exchanging code",
        &[("serverId", Value::from(server_id))],
    );
    let done = engine.auth(AuthRequest {
        server_url: oauth.url,
        token_ref: oauth.token_ref,
        redirect_url,
        scopes: oauth.scopes,
        authorization_code: Some(&code),
    })?;
    if done != AuthOutcome::Authorized {
        return Err(format!("oauth: token exchange returned {done}"));
    }
    log::info(
        "mcp.oauth.login authorized",
        &[("serverId", Value::from(server_id))],
    );
    Ok(LoginResult::Authorized)
}

/// Complete a login begun with the manual path: exchange a pasted authorization
/// code for tokens using the PKCE verifier saved in the vault by `begin_login`.
pub fn complete_login<E: OAuthAuthEngine + ?Sized>(
    server_id: &str,
    entry: &McpServerEntry,
    engine: &mut E,
    authorization_code: &str,
    redirect_url: &str,
) -> Result<(), String> {
    let oauth = oauth_entry(server_id, entry)?;
    log::info(
        "mcp.oauth.login completing with pasted code",
        &[("serverId", Value::from(server_id))],
    );
    let result = engine.auth(AuthRequest {
        server_url: oauth.url,
        token_ref: oauth.token_ref,
        redirect_url,
        scopes: oauth.scopes,
        authorization_code: Some(authorization_code),
    })?;
    if result != AuthOutcome::Authorized {
        return Err(format!("oauth: token exchange returned {result}"));
    }
    log::info(
        "mcp.oauth.login authorized (manual code)",
        &[("serverId", Value::from(server_id))],
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn oauth_entry_fixture() -> McpServerEntry {
        McpServerEntry {
            transport: McpTransport::Http,
            command: None,
            args: None,
            url: Some("https://mcp.example/mcp".to_string()),
            auth: McpAuth::OAuth {
                token_ref: "MCP_X_OAUTH".to_string(),
                scopes: Some(vec!["read".to_string(), "write".to_string()]),
            },
            note: None,
        }
    }

    type EngineCall = (String, Option<String>, String, Option<Vec<String>>);

    #[derive(Default)]
    struct FakeEngine {
        calls: Vec<EngineCall>,
        outcomes: RefCell<Vec<Result<AuthOutcome, String>>>,
    }

    impl FakeEngine {
        fn with(outcomes: Vec<Result<AuthOutcome, String>>) -> Self {
            Self {
                calls: Vec::new(),
                outcomes: RefCell::new(outcomes.into_iter().rev().collect()),
            }
        }
    }

    impl OAuthAuthEngine for FakeEngine {
        fn auth(&mut self, req: AuthRequest<'_>) -> Result<AuthOutcome, String> {
            self.calls.push((
                req.server_url.to_string(),
                req.authorization_code.map(str::to_string),
                req.redirect_url.to_string(),
                req.scopes.map(|s| s.to_vec()),
            ));
            self.outcomes
                .borrow_mut()
                .pop()
                .expect("engine call without a scripted outcome")
        }
    }

    struct FakeCapture {
        redirect: String,
        wait: Result<String, String>,
        closed: Rc<RefCell<bool>>,
    }

    impl LoopbackCapture for FakeCapture {
        fn redirect_url(&self) -> &str {
            &self.redirect
        }
        fn wait_for_code(&mut self, _wait_ms: u64) -> Result<String, String> {
            self.wait.clone()
        }
        fn close(&mut self) {
            *self.closed.borrow_mut() = true;
        }
    }

    struct FakeLoopback {
        closed: Rc<RefCell<bool>>,
        wait: Result<String, String>,
        started: Rc<RefCell<usize>>,
    }

    impl FakeLoopback {
        fn new(wait: Result<String, String>) -> Self {
            Self {
                closed: Rc::new(RefCell::new(false)),
                wait,
                started: Rc::new(RefCell::new(0)),
            }
        }
    }

    impl LoopbackHost for FakeLoopback {
        fn start_loopback(&mut self) -> Result<Box<dyn LoopbackCapture + '_>, String> {
            *self.started.borrow_mut() += 1;
            Ok(Box::new(FakeCapture {
                redirect: "http://127.0.0.1:41234/callback".to_string(),
                wait: self.wait.clone(),
                closed: self.closed.clone(),
            }))
        }
    }

    #[test]
    fn oauth_entry_rejects_stdio_and_non_oauth_auth() {
        let mut stdio = oauth_entry_fixture();
        stdio.transport = McpTransport::Stdio;
        stdio.command = Some("npx".to_string());
        assert_eq!(
            oauth_entry("srv", &stdio).unwrap_err(),
            "server 'srv' is not a remote http server — login is only for oauth servers"
        );

        let mut header = oauth_entry_fixture();
        header.auth = McpAuth::Header {
            header: "Authorization".to_string(),
            value_ref: "TOKEN".to_string(),
            prefix: Some("Bearer".to_string()),
        };
        assert_eq!(
            oauth_entry("srv", &header).unwrap_err(),
            "server 'srv' is not configured for oauth (auth.type is 'header')"
        );

        let mut none = oauth_entry_fixture();
        none.auth = McpAuth::None;
        none.url = None;
        assert_eq!(
            oauth_entry("srv", &none).unwrap_err(),
            "server 'srv' is not a remote http server — login is only for oauth servers"
        );

        let mut none_http = oauth_entry_fixture();
        none_http.auth = McpAuth::None;
        assert_eq!(
            oauth_entry("srv", &none_http).unwrap_err(),
            "server 'srv' is not configured for oauth (auth.type is 'none')"
        );
    }

    #[test]
    fn oauth_entry_returns_url_token_ref_and_scopes() {
        let entry = oauth_entry_fixture();
        let o = oauth_entry("srv", &entry).unwrap();
        assert_eq!(o.url, "https://mcp.example/mcp");
        assert_eq!(o.token_ref, "MCP_X_OAUTH");
        assert_eq!(
            o.scopes.unwrap(),
            &["read".to_string(), "write".to_string()]
        );
    }

    #[test]
    fn authorized_without_redirect_returns_authorized_and_closes_listener() {
        let entry = oauth_entry_fixture();
        let mut engine = FakeEngine::with(vec![Ok(AuthOutcome::Authorized)]);
        let mut loopback = FakeLoopback::new(Ok("unused".to_string()));
        let mut urls: Vec<String> = Vec::new();
        let mut on_url = |u: &str| urls.push(u.to_string());
        let res = begin_login(
            "srv",
            &entry,
            &mut engine,
            &mut loopback,
            BeginLoginOptions {
                wait_for_redirect_ms: 5000,
                on_url: Some(&mut on_url),
                on_waiting: None,
            },
        )
        .unwrap();
        assert_eq!(res, LoginResult::Authorized);
        assert!(urls.is_empty());
        assert!(*loopback.closed.borrow());
        assert_eq!(*loopback.started.borrow(), 1);
        assert_eq!(
            engine.calls,
            vec![(
                "https://mcp.example/mcp".to_string(),
                None,
                "http://127.0.0.1:41234/callback".to_string(),
                Some(vec!["read".to_string(), "write".to_string()])
            )]
        );
    }

    #[test]
    fn redirect_without_url_is_an_error() {
        let entry = oauth_entry_fixture();
        let mut engine = FakeEngine::with(vec![Ok(AuthOutcome::Redirect {
            authorization_url: None,
        })]);
        let mut loopback = FakeLoopback::new(Ok("unused".to_string()));
        let err = begin_login(
            "srv",
            &entry,
            &mut engine,
            &mut loopback,
            BeginLoginOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err, "oauth: SDK requested a redirect but produced no URL");
        assert!(*loopback.closed.borrow());
    }

    #[test]
    fn no_wait_returns_pending_and_never_waits() {
        let entry = oauth_entry_fixture();
        let mut engine = FakeEngine::with(vec![Ok(AuthOutcome::Redirect {
            authorization_url: Some("https://auth.example/authorize?state=1".to_string()),
        })]);
        let mut loopback = FakeLoopback::new(Err("should not be called".to_string()));
        let mut waiting_fired = false;
        let mut on_waiting = |_: &WaitingInfo| waiting_fired = true;
        let res = begin_login(
            "srv",
            &entry,
            &mut engine,
            &mut loopback,
            BeginLoginOptions {
                wait_for_redirect_ms: 0,
                on_url: None,
                on_waiting: Some(&mut on_waiting),
            },
        )
        .unwrap();
        assert_eq!(
            res,
            LoginResult::Pending {
                authorization_url: "https://auth.example/authorize?state=1".to_string(),
                redirect_url: "http://127.0.0.1:41234/callback".to_string(),
            }
        );
        assert!(!waiting_fired);
        assert!(*loopback.closed.borrow());
        assert_eq!(engine.calls.len(), 1);
    }

    #[test]
    fn waiting_flow_announces_url_and_waiting_then_exchanges_code() {
        let entry = oauth_entry_fixture();
        let mut engine = FakeEngine::with(vec![
            Ok(AuthOutcome::Redirect {
                authorization_url: Some("https://auth.example/authorize?state=1".to_string()),
            }),
            Ok(AuthOutcome::Authorized),
        ]);
        let mut loopback = FakeLoopback::new(Ok("the-code".to_string()));
        let mut urls: Vec<String> = Vec::new();
        let mut on_url = |u: &str| urls.push(u.to_string());
        let mut waited: Vec<WaitingInfo> = Vec::new();
        let mut on_waiting = |w: &WaitingInfo| waited.push(w.clone());
        let res = begin_login(
            "srv",
            &entry,
            &mut engine,
            &mut loopback,
            BeginLoginOptions {
                wait_for_redirect_ms: 180_000,
                on_url: Some(&mut on_url),
                on_waiting: Some(&mut on_waiting),
            },
        )
        .unwrap();
        assert_eq!(res, LoginResult::Authorized);
        assert_eq!(urls, vec!["https://auth.example/authorize?state=1"]);
        assert_eq!(
            waited,
            vec![WaitingInfo {
                redirect_url: "http://127.0.0.1:41234/callback".to_string(),
                wait_ms: 180_000,
            }]
        );
        assert_eq!(engine.calls.len(), 2);
        assert_eq!(engine.calls[1].1.as_deref(), Some("the-code"));
        assert!(*loopback.closed.borrow());
    }

    #[test]
    fn wait_timeout_falls_back_to_pending_with_same_url() {
        let entry = oauth_entry_fixture();
        let mut engine = FakeEngine::with(vec![Ok(AuthOutcome::Redirect {
            authorization_url: Some("https://auth.example/authorize?state=1".to_string()),
        })]);
        let mut loopback =
            FakeLoopback::new(Err("loopback callback timed out after 180000ms".to_string()));
        let res = begin_login(
            "srv",
            &entry,
            &mut engine,
            &mut loopback,
            BeginLoginOptions {
                wait_for_redirect_ms: 180_000,
                on_url: None,
                on_waiting: None,
            },
        )
        .unwrap();
        assert_eq!(
            res,
            LoginResult::Pending {
                authorization_url: "https://auth.example/authorize?state=1".to_string(),
                redirect_url: "http://127.0.0.1:41234/callback".to_string(),
            }
        );
        assert_eq!(engine.calls.len(), 1);
        assert!(*loopback.closed.borrow());
    }

    #[test]
    fn authorization_error_from_wait_falls_back_to_pending() {
        let entry = oauth_entry_fixture();
        let mut engine = FakeEngine::with(vec![Ok(AuthOutcome::Redirect {
            authorization_url: Some("https://auth.example/authorize?state=1".to_string()),
        })]);
        let mut loopback = FakeLoopback::new(Err("authorization error: access_denied".to_string()));
        let res = begin_login(
            "srv",
            &entry,
            &mut engine,
            &mut loopback,
            BeginLoginOptions {
                wait_for_redirect_ms: 1000,
                on_url: None,
                on_waiting: None,
            },
        )
        .unwrap();
        assert!(matches!(res, LoginResult::Pending { .. }));
        assert!(*loopback.closed.borrow());
    }

    #[test]
    fn non_fallback_wait_error_is_rethrown_and_listener_closed() {
        let entry = oauth_entry_fixture();
        let mut engine = FakeEngine::with(vec![Ok(AuthOutcome::Redirect {
            authorization_url: Some("https://auth.example/authorize?state=1".to_string()),
        })]);
        let mut loopback = FakeLoopback::new(Err("listener exploded".to_string()));
        let err = begin_login(
            "srv",
            &entry,
            &mut engine,
            &mut loopback,
            BeginLoginOptions {
                wait_for_redirect_ms: 1000,
                on_url: None,
                on_waiting: None,
            },
        )
        .unwrap_err();
        assert_eq!(err, "listener exploded");
        assert!(*loopback.closed.borrow());
    }

    #[test]
    fn exchange_returning_redirect_is_an_error() {
        let entry = oauth_entry_fixture();
        let mut engine = FakeEngine::with(vec![
            Ok(AuthOutcome::Redirect {
                authorization_url: Some("https://auth.example/authorize?state=1".to_string()),
            }),
            Ok(AuthOutcome::Redirect {
                authorization_url: None,
            }),
        ]);
        let mut loopback = FakeLoopback::new(Ok("the-code".to_string()));
        let err = begin_login(
            "srv",
            &entry,
            &mut engine,
            &mut loopback,
            BeginLoginOptions {
                wait_for_redirect_ms: 1000,
                on_url: None,
                on_waiting: None,
            },
        )
        .unwrap_err();
        assert_eq!(err, "oauth: token exchange returned REDIRECT");
        assert!(*loopback.closed.borrow());
    }

    #[test]
    fn complete_login_exchanges_pasted_code_and_errors_on_non_authorized() {
        let entry = oauth_entry_fixture();
        let mut engine = FakeEngine::with(vec![Ok(AuthOutcome::Authorized)]);
        complete_login(
            "srv",
            &entry,
            &mut engine,
            "pasted-code",
            "http://127.0.0.1:41234/callback",
        )
        .unwrap();
        assert_eq!(
            engine.calls,
            vec![(
                "https://mcp.example/mcp".to_string(),
                Some("pasted-code".to_string()),
                "http://127.0.0.1:41234/callback".to_string(),
                Some(vec!["read".to_string(), "write".to_string()])
            )]
        );

        let mut engine = FakeEngine::with(vec![Ok(AuthOutcome::Redirect {
            authorization_url: None,
        })]);
        let err = complete_login(
            "srv",
            &entry,
            &mut engine,
            "pasted-code",
            "http://127.0.0.1:41234/callback",
        )
        .unwrap_err();
        assert_eq!(err, "oauth: token exchange returned REDIRECT");
    }

    #[test]
    fn complete_login_rejects_non_oauth_entry_before_touching_the_engine() {
        let mut entry = oauth_entry_fixture();
        entry.auth = McpAuth::None;
        let mut engine = FakeEngine::default();
        let err = complete_login(
            "srv",
            &entry,
            &mut engine,
            "pasted-code",
            "http://127.0.0.1:41234/callback",
        )
        .unwrap_err();
        assert_eq!(
            err,
            "server 'srv' is not configured for oauth (auth.type is 'none')"
        );
        assert!(engine.calls.is_empty());
    }
}
