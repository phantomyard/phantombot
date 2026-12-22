//! MCP client wiring (`src/mcp/client.ts`), R6.
//!
//! The one place that turns a registry entry (`mcp_registry.rs`) + the persona
//! vault into a connected server connection, mapping each of the three auth
//! methods onto the right transport wiring:
//!
//!   stdio + env    -> stdio child, resolved secrets injected into its env
//!   http  + header -> http, static header from the vault
//!   http  + oauth  -> http, OAuth client provider (auth_provider.rs)
//!   (+ none for unauthenticated stdio/http)
//!
//! TypeScript delegates every transport frame and the OAuth engine to
//! `@modelcontextprotocol/sdk`. In Rust that SDK is not ported yet, so the
//! live client sits behind the [`McpTransportHost`] seam and the code here
//! owns what TS owns: secret resolution, the child environment, transport/auth
//! selection, the actionable errors and the tool trimming.
//!
//! Divergences from TypeScript, noted for parity review:
//! - The SDK client (`new Client({ name, version })`) is constructed by the
//!   host; [`CLIENT_NAME`] and [`client_version`] are exported for it.
//! - A missing `command`/`url` on an entry that passed registry validation
//!   returns a transport error instead of JS `undefined` flowing into the SDK.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::{Map, Value};

use crate::mcp_registry::{
    resolve_server_secrets, McpAuth, McpServerEntry, McpTransport, SecretLookup,
};

/// Name the SDK client announces itself with (`new Client({ name: "phantombot" })`).
pub const CLIENT_NAME: &str = "phantombot";

/// Version the SDK client announces itself with (`VERSION`).
pub fn client_version() -> &'static str {
    crate::version::VERSION
}

/// Env vars the MCP SDK inherits into a stdio child on Unix
/// (`DEFAULT_INHERITED_ENV_VARS`).
pub const DEFAULT_INHERITED_ENV_VARS_UNIX: [&str; 6] =
    ["HOME", "LOGNAME", "PATH", "SHELL", "TERM", "USER"];

/// Env vars the MCP SDK inherits into a stdio child on Windows.
pub const DEFAULT_INHERITED_ENV_VARS_WINDOWS: [&str; 12] = [
    "APPDATA",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "PATH",
    "PROCESSOR_ARCHITECTURE",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "USERNAME",
    "USERPROFILE",
    "PROGRAMFILES",
];

/// `getDefaultEnvironment`: only the safe allowlist, skipping values that
/// start with `()` (shell function exports — a security risk).
pub fn default_environment_from(
    vars: &BTreeMap<String, String>,
    windows: bool,
) -> BTreeMap<String, String> {
    let allow: &[&str] = if windows {
        &DEFAULT_INHERITED_ENV_VARS_WINDOWS
    } else {
        &DEFAULT_INHERITED_ENV_VARS_UNIX
    };
    let mut env = BTreeMap::new();
    for key in allow {
        // Windows env lookups are case-insensitive in Node (`Path` vs `PATH`);
        // emit the allowlist spelling so the child env carries the documented key.
        let value = if windows {
            vars.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v)
        } else {
            vars.get(*key)
        };
        if let Some(value) = value {
            if value.starts_with("()") {
                continue;
            }
            env.insert((*key).to_string(), value.clone());
        }
    }
    env
}

/// `getDefaultEnvironment` over the current process environment.
pub fn default_environment() -> BTreeMap<String, String> {
    let vars: BTreeMap<String, String> = std::env::vars().collect();
    default_environment_from(&vars, cfg!(windows))
}

/// A tool as advertised by a server (`McpToolInfo`): trimmed to what the
/// CLI/proxy surface needs.
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolInfo {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
}

/// One tool exactly as the SDK reports it (`listTools().tools[]`).
#[derive(Debug, Clone, PartialEq)]
pub struct RawTool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
}

/// `listTools()` result; `tools` may be absent (`res.tools ?? []`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawListToolsResult {
    pub tools: Option<Vec<RawTool>>,
}

/// Actionable connect failure (`McpMissingSecretError` / `McpAuthRequiredError`)
/// or a raw transport error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpClientError {
    MissingSecret {
        server_id: String,
        keys: Vec<String>,
    },
    AuthRequired {
        server_id: String,
    },
    Transport(String),
}

impl McpClientError {
    /// The human message, byte-identical to the TS error classes.
    pub fn message(&self) -> String {
        match self {
            McpClientError::MissingSecret { server_id, keys } => format!(
                "server '{server_id}' is missing vault secret(s): {} — set them with 'phantombot vault set <KEY> <value>'",
                keys.join(", ")
            ),
            McpClientError::AuthRequired { server_id } => {
                format!("server '{server_id}' needs an OAuth login — run: phantombot mcp login {server_id}")
            }
            McpClientError::Transport(message) => message.clone(),
        }
    }

    /// The TS `error.name` of this failure.
    pub fn name(&self) -> &'static str {
        match self {
            McpClientError::MissingSecret { .. } => "McpMissingSecretError",
            McpClientError::AuthRequired { .. } => "McpAuthRequiredError",
            McpClientError::Transport(_) => "Error",
        }
    }
}

impl fmt::Display for McpClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for McpClientError {}

/// Error the transport host reports back. `name` carries the SDK error name
/// (`UnauthorizedError`) so [`is_unauthorized`] can classify it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError {
    pub name: Option<String>,
    pub message: String,
}

impl TransportError {
    pub fn new(message: impl Into<String>) -> Self {
        TransportError {
            name: None,
            message: message.into(),
        }
    }

    /// An SDK `UnauthorizedError`.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        TransportError {
            name: Some("UnauthorizedError".to_string()),
            message: message.into(),
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        is_unauthorized(self.name.as_deref(), &self.message)
    }
}

/// `isUnauthorized`: `err.name === "UnauthorizedError"` or `/unauthor/i` in
/// the message.
pub fn is_unauthorized(name: Option<&str>, message: &str) -> bool {
    name == Some("UnauthorizedError") || message.to_lowercase().contains("unauthor")
}

/// Default redirect URI registered for OAuth metadata when no interactive
/// login is in flight (the real loopback URL is supplied only during `mcp login`).
pub const DEFAULT_OAUTH_REDIRECT_URL: &str = "http://127.0.0.1:0/callback";

/// OAuth client-provider wiring the host hands to `VaultOAuthClientProvider`
/// (`auth_provider.rs`).
#[derive(Debug, Clone, PartialEq)]
pub struct OAuthProviderConfig {
    pub token_ref: String,
    pub redirect_url: String,
    pub scopes: Option<Vec<String>>,
    /// TS `onAuthorizationUrl` supplied: inline login may open the browser;
    /// without it the SDK fails and the connect surfaces [`McpClientError::AuthRequired`].
    pub interactive: bool,
}

/// HTTP transport auth wiring.
#[derive(Debug, Clone, PartialEq)]
pub enum HttpAuthConfig {
    /// No auth, or unauthenticated remote.
    None,
    /// Static header from the vault (`requestInit.headers`).
    Header { headers: BTreeMap<String, String> },
    /// `StreamableHTTPClientTransport(url, { authProvider })`.
    OAuth(OAuthProviderConfig),
}

/// `StdioClientTransport({ command, args, env, stderr: "pipe" })`.
#[derive(Debug, Clone, PartialEq)]
pub struct StdioConfig {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub stderr_pipe: bool,
}

/// What the host connects.
#[derive(Debug, Clone, PartialEq)]
pub enum TransportConfig {
    Stdio(StdioConfig),
    Http { url: String, auth: HttpAuthConfig },
}

/// Options for a connect (`ConnectOptions`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectOptions {
    /// TS `onAuthorizationUrl` supplied (inline login allowed).
    pub on_authorization_url: bool,
    /// Registered loopback `redirect_uri` (required with `on_authorization_url`).
    pub redirect_url: Option<String>,
}

/// A connected SDK client (`Client`).
pub trait McpClient {
    /// `client.listTools()`.
    fn list_tools(&mut self) -> Result<RawListToolsResult, String>;
    /// `client.callTool({ name, arguments })`; returns the raw result.
    fn call_tool(&mut self, tool_name: &str, args: &Map<String, Value>) -> Result<Value, String>;
    /// `client.close()` (best effort).
    fn close(&mut self) -> Result<(), String>;
}

/// The SDK seam: everything `@modelcontextprotocol/sdk` transport startup does.
pub trait McpTransportHost {
    fn connect_stdio(&mut self, config: &StdioConfig)
        -> Result<Box<dyn McpClient>, TransportError>;
    fn connect_http(
        &mut self,
        url: &str,
        auth: &HttpAuthConfig,
    ) -> Result<Box<dyn McpClient>, TransportError>;
}

/// Resolve a registry entry into the transport config the host connects:
/// secret injection for `stdio`/`env`, header wiring for `http`/`header`,
/// the vault OAuth provider for `http`/`oauth`.
pub fn transport_config(
    server_id: &str,
    entry: &McpServerEntry,
    vault: &dyn SecretLookup,
    opts: &ConnectOptions,
) -> Result<TransportConfig, McpClientError> {
    if entry.transport == McpTransport::Stdio {
        let resolved = resolve_server_secrets(entry, vault);
        if !resolved.missing.is_empty() {
            return Err(McpClientError::MissingSecret {
                server_id: server_id.to_string(),
                keys: resolved.missing,
            });
        }
        let Some(command) = entry.command.clone() else {
            return Err(McpClientError::Transport(format!(
                "server '{server_id}' has no stdio command"
            )));
        };
        let mut env = default_environment();
        for (k, v) in resolved.env {
            env.insert(k, v);
        }
        return Ok(TransportConfig::Stdio(StdioConfig {
            command,
            args: entry.args.clone().unwrap_or_default(),
            env,
            stderr_pipe: true,
        }));
    }

    let Some(url) = entry.url.clone() else {
        return Err(McpClientError::Transport(format!(
            "server '{server_id}' has no http url"
        )));
    };

    if let McpAuth::OAuth { token_ref, scopes } = &entry.auth {
        let config = OAuthProviderConfig {
            token_ref: token_ref.clone(),
            redirect_url: opts
                .redirect_url
                .clone()
                .unwrap_or_else(|| DEFAULT_OAUTH_REDIRECT_URL.to_string()),
            scopes: scopes.clone(),
            interactive: opts.on_authorization_url,
        };
        return Ok(TransportConfig::Http {
            url,
            auth: HttpAuthConfig::OAuth(config),
        });
    }

    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    if let McpAuth::Header { header, .. } = &entry.auth {
        let resolved = resolve_server_secrets(entry, vault);
        if !resolved.missing.is_empty() {
            return Err(McpClientError::MissingSecret {
                server_id: server_id.to_string(),
                keys: resolved.missing,
            });
        }
        if let Some(value) = resolved.header_value {
            headers.insert(header.clone(), value);
        }
    }
    let auth = if headers.is_empty() {
        HttpAuthConfig::None
    } else {
        HttpAuthConfig::Header { headers }
    };
    Ok(TransportConfig::Http { url, auth })
}

/// Connect to a registered server, mapping an OAuth `UnauthorizedError` to the
/// actionable [`McpClientError::AuthRequired`] ("run mcp login").
pub fn connect_server(
    host: &mut dyn McpTransportHost,
    server_id: &str,
    entry: &McpServerEntry,
    vault: &dyn SecretLookup,
    opts: &ConnectOptions,
) -> Result<Box<dyn McpClient>, McpClientError> {
    let config = transport_config(server_id, entry, vault, opts)?;
    match &config {
        TransportConfig::Stdio(stdio) => host
            .connect_stdio(stdio)
            .map_err(|e| McpClientError::Transport(e.message)),
        TransportConfig::Http { url, auth } => host.connect_http(url, auth).map_err(|e| {
            if matches!(auth, HttpAuthConfig::OAuth(_)) && e.is_unauthorized() {
                McpClientError::AuthRequired {
                    server_id: server_id.to_string(),
                }
            } else {
                McpClientError::Transport(e.message)
            }
        }),
    }
}

/// List a connected server's tools, trimmed to [`McpToolInfo`]
/// (`listServerTools`).
pub fn list_server_tools(client: &mut dyn McpClient) -> Result<Vec<McpToolInfo>, String> {
    let res = client.list_tools()?;
    Ok(res
        .tools
        .unwrap_or_default()
        .into_iter()
        .map(|t| McpToolInfo {
            name: t.name,
            description: t.description,
            input_schema: t.input_schema,
        })
        .collect())
}

/// Call a tool (`callServerTool`): `args` is the tool's input object, the raw
/// SDK result is returned.
pub fn call_server_tool(
    client: &mut dyn McpClient,
    tool_name: &str,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    client.call_tool(tool_name, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_registry::McpAuth;

    struct MapVault(BTreeMap<String, String>);
    impl SecretLookup for MapVault {
        fn get(&self, name: &str) -> Option<String> {
            self.0.get(name).cloned()
        }
    }

    fn vault(pairs: &[(&str, &str)]) -> MapVault {
        MapVault(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    fn stdio_entry(env: &[(&str, &str)]) -> McpServerEntry {
        McpServerEntry {
            transport: McpTransport::Stdio,
            command: Some("npx".to_string()),
            args: Some(vec!["-y".to_string(), "pkg".to_string()]),
            url: None,
            auth: McpAuth::Env(
                env.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ),
            note: None,
        }
    }

    fn http_entry(auth: McpAuth) -> McpServerEntry {
        McpServerEntry {
            transport: McpTransport::Http,
            command: None,
            args: None,
            url: Some("https://mcp.example.com/mcp".to_string()),
            auth,
            note: None,
        }
    }

    #[test]
    fn default_env_keeps_allowlist_and_skips_shell_functions() {
        let vars: BTreeMap<String, String> = [
            ("HOME", "/home/x"),
            ("PATH", "/usr/bin"),
            ("SHELL", "() { :; }; echo pwn"),
            ("TERM", "xterm-256color"),
            ("SECRET_TOKEN", "leak"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let env = default_environment_from(&vars, false);
        assert_eq!(
            env.keys().cloned().collect::<Vec<_>>(),
            vec!["HOME".to_string(), "PATH".to_string(), "TERM".to_string()],
        );
        assert_eq!(env.get("HOME").unwrap(), "/home/x");
        assert!(!env.contains_key("SHELL"));
        assert!(!env.contains_key("SECRET_TOKEN"));
    }

    #[test]
    fn default_env_windows_matches_keys_case_insensitively() {
        let vars: BTreeMap<String, String> = [("Path", r"C:\Windows"), ("UserName", "omar")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let env = default_environment_from(&vars, true);
        assert_eq!(env.get("PATH").map(String::as_str), Some(r"C:\Windows"));
        assert_eq!(env.get("USERNAME").map(String::as_str), Some("omar"));
        assert!(!env.contains_key("Path"));
    }

    #[test]
    fn default_env_windows_list_matches_sdk() {
        let vars: BTreeMap<String, String> = [("USERNAME", "omar"), ("APPDATA", r"C:\a")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let env = default_environment_from(&vars, true);
        assert_eq!(env.len(), 2);
        assert_eq!(env.get("USERNAME").unwrap(), "omar");
        assert!(!env.contains_key("HOME"));
    }

    #[test]
    fn stdio_wires_command_args_and_injects_vault_secrets() {
        let entry = stdio_entry(&[("GITHUB_TOKEN", "gh_tok")]);
        let cfg = transport_config(
            "github",
            &entry,
            &vault(&[("gh_tok", "s3cret")]),
            &ConnectOptions::default(),
        )
        .unwrap();
        let TransportConfig::Stdio(s) = cfg else {
            panic!("expected stdio")
        };
        assert_eq!(s.command, "npx");
        assert_eq!(s.args, vec!["-y".to_string(), "pkg".to_string()]);
        assert!(s.stderr_pipe);
        assert_eq!(s.env.get("GITHUB_TOKEN").unwrap(), "s3cret");
        // Default environment is merged in underneath.
        assert!(s.env.contains_key("PATH"));
    }

    #[test]
    fn stdio_missing_secret_names_every_key() {
        let entry = stdio_entry(&[("A", "key_a"), ("B", "key_b")]);
        let err = transport_config("github", &entry, &vault(&[]), &ConnectOptions::default())
            .unwrap_err();
        assert_eq!(err.name(), "McpMissingSecretError");
        assert_eq!(
            err.message(),
            "server 'github' is missing vault secret(s): key_a, key_b — set them with 'phantombot vault set <KEY> <value>'"
        );
    }

    #[test]
    fn stdio_without_args_defaults_to_empty() {
        let mut entry = stdio_entry(&[]);
        entry.args = None;
        let cfg =
            transport_config("local", &entry, &vault(&[]), &ConnectOptions::default()).unwrap();
        let TransportConfig::Stdio(s) = cfg else {
            panic!("expected stdio")
        };
        assert!(s.args.is_empty());
    }

    #[test]
    fn header_auth_wires_prefix_and_value() {
        let entry = http_entry(McpAuth::Header {
            header: "Authorization".to_string(),
            value_ref: "tok".to_string(),
            prefix: Some("Bearer ".to_string()),
        });
        let cfg = transport_config(
            "remote",
            &entry,
            &vault(&[("tok", "abc")]),
            &ConnectOptions::default(),
        )
        .unwrap();
        let TransportConfig::Http { url, auth } = cfg else {
            panic!("expected http")
        };
        assert_eq!(url, "https://mcp.example.com/mcp");
        let HttpAuthConfig::Header { headers } = auth else {
            panic!("expected header auth")
        };
        assert_eq!(headers.get("Authorization").unwrap(), "Bearer abc");
    }

    #[test]
    fn header_auth_missing_secret_is_actionable() {
        let entry = http_entry(McpAuth::Header {
            header: "Authorization".to_string(),
            value_ref: "tok".to_string(),
            prefix: None,
        });
        let err = transport_config("remote", &entry, &vault(&[]), &ConnectOptions::default())
            .unwrap_err();
        assert_eq!(err.name(), "McpMissingSecretError");
        assert!(err.message().contains("secret(s): tok"));
    }

    #[test]
    fn none_auth_has_no_headers_or_request_init() {
        let entry = http_entry(McpAuth::None);
        let cfg =
            transport_config("public", &entry, &vault(&[]), &ConnectOptions::default()).unwrap();
        let TransportConfig::Http { auth, .. } = cfg else {
            panic!("expected http")
        };
        assert_eq!(auth, HttpAuthConfig::None);
    }

    #[test]
    fn oauth_wires_provider_with_default_and_explicit_redirect() {
        let entry = http_entry(McpAuth::OAuth {
            token_ref: "mcp_oauth_x".to_string(),
            scopes: Some(vec!["read".to_string()]),
        });
        let cfg = transport_config("x", &entry, &vault(&[]), &ConnectOptions::default()).unwrap();
        let TransportConfig::Http {
            auth: HttpAuthConfig::OAuth(p),
            ..
        } = cfg
        else {
            panic!("expected oauth")
        };
        assert_eq!(p.token_ref, "mcp_oauth_x");
        assert_eq!(p.redirect_url, DEFAULT_OAUTH_REDIRECT_URL);
        assert_eq!(p.scopes, Some(vec!["read".to_string()]));
        assert!(!p.interactive);

        let opts = ConnectOptions {
            on_authorization_url: true,
            redirect_url: Some("http://127.0.0.1:9999/callback".to_string()),
        };
        let cfg = transport_config("x", &entry, &vault(&[]), &opts).unwrap();
        let TransportConfig::Http {
            auth: HttpAuthConfig::OAuth(p),
            ..
        } = cfg
        else {
            panic!("expected oauth")
        };
        assert_eq!(p.redirect_url, "http://127.0.0.1:9999/callback");
        assert!(p.interactive);
    }

    #[test]
    fn unauthorized_detection_matches_ts() {
        assert!(is_unauthorized(Some("UnauthorizedError"), "anything"));
        assert!(is_unauthorized(None, "HTTP 401 Unauthorized"));
        assert!(is_unauthorized(None, "unauthorised token"));
        assert!(!is_unauthorized(None, "connection refused"));
        assert!(!is_unauthorized(Some("Error"), "ECONNREFUSED"));
    }

    struct FakeClient {
        tools: Result<RawListToolsResult, String>,
        calls: Vec<(String, Map<String, Value>)>,
        closed: bool,
    }

    impl McpClient for FakeClient {
        fn list_tools(&mut self) -> Result<RawListToolsResult, String> {
            self.tools.clone()
        }
        fn call_tool(
            &mut self,
            tool_name: &str,
            args: &Map<String, Value>,
        ) -> Result<Value, String> {
            self.calls.push((tool_name.to_string(), args.clone()));
            Ok(serde_json::json!({"ok": true}))
        }
        fn close(&mut self) -> Result<(), String> {
            self.closed = true;
            Ok(())
        }
    }

    struct FakeHost {
        last_stdio: Option<StdioConfig>,
        last_http: Option<(String, HttpAuthConfig)>,
        http_result: Option<Result<Box<dyn McpClient>, TransportError>>,
    }

    impl McpTransportHost for FakeHost {
        fn connect_stdio(
            &mut self,
            config: &StdioConfig,
        ) -> Result<Box<dyn McpClient>, TransportError> {
            self.last_stdio = Some(config.clone());
            Ok(Box::new(FakeClient {
                tools: Ok(RawListToolsResult { tools: None }),
                calls: Vec::new(),
                closed: false,
            }))
        }
        fn connect_http(
            &mut self,
            url: &str,
            auth: &HttpAuthConfig,
        ) -> Result<Box<dyn McpClient>, TransportError> {
            self.last_http = Some((url.to_string(), auth.clone()));
            match self.http_result.take() {
                Some(r) => r,
                None => Ok(Box::new(FakeClient {
                    tools: Ok(RawListToolsResult { tools: None }),
                    calls: Vec::new(),
                    closed: false,
                })),
            }
        }
    }

    #[test]
    fn connect_server_routes_stdio_to_the_host() {
        let entry = stdio_entry(&[("TOKEN", "tok")]);
        let mut host = FakeHost {
            last_stdio: None,
            last_http: None,
            http_result: None,
        };
        let mut client = connect_server(
            &mut host,
            "local",
            &entry,
            &vault(&[("tok", "v")]),
            &ConnectOptions::default(),
        )
        .unwrap();
        let seen = host.last_stdio.as_ref().unwrap();
        assert_eq!(seen.command, "npx");
        assert_eq!(seen.env.get("TOKEN").unwrap(), "v");
        assert_eq!(host.last_http, None);
        client.close().unwrap();
    }

    #[test]
    fn connect_server_maps_oauth_unauthorized_to_auth_required() {
        let entry = http_entry(McpAuth::OAuth {
            token_ref: "mcp_oauth_x".to_string(),
            scopes: None,
        });
        let mut host = FakeHost {
            last_stdio: None,
            last_http: None,
            http_result: Some(Err(TransportError::unauthorized("HTTP 401"))),
        };
        let err = connect_server(
            &mut host,
            "x",
            &entry,
            &vault(&[]),
            &ConnectOptions::default(),
        )
        .err()
        .expect("connect should fail");
        assert_eq!(err.name(), "McpAuthRequiredError");
        assert_eq!(
            err.message(),
            "server 'x' needs an OAuth login — run: phantombot mcp login x"
        );
        // The wiring reached the host with the default redirect.
        let (url, auth) = host.last_http.as_ref().unwrap();
        assert_eq!(url, "https://mcp.example.com/mcp");
        assert!(matches!(auth, HttpAuthConfig::OAuth(_)));
    }

    #[test]
    fn connect_server_keeps_unauthorized_on_non_oauth_transport() {
        let entry = http_entry(McpAuth::Header {
            header: "Authorization".to_string(),
            value_ref: "tok".to_string(),
            prefix: None,
        });
        let mut host = FakeHost {
            last_stdio: None,
            last_http: None,
            http_result: Some(Err(TransportError::unauthorized("HTTP 401"))),
        };
        let err = connect_server(
            &mut host,
            "remote",
            &entry,
            &vault(&[("tok", "abc")]),
            &ConnectOptions::default(),
        )
        .err()
        .expect("connect should fail");
        assert_eq!(err.name(), "Error");
        assert_eq!(err.message(), "HTTP 401");
    }

    #[test]
    fn connect_server_passes_other_errors_through() {
        let entry = http_entry(McpAuth::None);
        let mut host = FakeHost {
            last_stdio: None,
            last_http: None,
            http_result: Some(Err(TransportError::new("ECONNREFUSED"))),
        };
        let err = connect_server(
            &mut host,
            "public",
            &entry,
            &vault(&[]),
            &ConnectOptions::default(),
        )
        .err()
        .expect("connect should fail");
        assert_eq!(err.message(), "ECONNREFUSED");
    }

    #[test]
    fn list_server_tools_trims_and_tolerates_missing_tools() {
        let mut client = FakeClient {
            tools: Ok(RawListToolsResult { tools: None }),
            calls: Vec::new(),
            closed: false,
        };
        assert_eq!(list_server_tools(&mut client).unwrap(), vec![]);

        let mut client = FakeClient {
            tools: Ok(RawListToolsResult {
                tools: Some(vec![RawTool {
                    name: "search".to_string(),
                    description: Some("Search things".to_string()),
                    input_schema: Some(serde_json::json!({"type": "object"})),
                }]),
            }),
            calls: Vec::new(),
            closed: false,
        };
        let tools = list_server_tools(&mut client).unwrap();
        assert_eq!(
            tools,
            vec![McpToolInfo {
                name: "search".to_string(),
                description: Some("Search things".to_string()),
                input_schema: Some(serde_json::json!({"type": "object"})),
            }]
        );
    }

    #[test]
    fn call_server_tool_forwards_name_and_args() {
        let mut client = FakeClient {
            tools: Ok(RawListToolsResult { tools: None }),
            calls: Vec::new(),
            closed: false,
        };
        let args: Map<String, Value> = serde_json::from_str(r#"{"q":"rust"}"#).unwrap();
        let res = call_server_tool(&mut client, "search", &args).unwrap();
        assert_eq!(res, serde_json::json!({"ok": true}));
        assert_eq!(client.calls.len(), 1);
        assert_eq!(client.calls[0].0, "search");
        assert_eq!(client.calls[0].1.get("q").unwrap(), "rust");
    }
}
