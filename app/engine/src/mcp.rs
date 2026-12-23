//! `phantombot mcp` (src/cli/mcp.ts, R7): the MCP server management tree.
//!
//! `help`, `add`, `list`, `login`, `describe`, `status`, `search`, `call` and
//! `remove` run natively on the ported registry, discovery, OAuth-client parser,
//! vault, the live MCP transport host ([`crate::mcp_transport`]) and the SDK's
//! OAuth `auth()` engine ([`crate::mcp_oauth_engine`]). `proxy` serves the
//! shared tool catalog ([`crate::pbot_catalog`]) on stdio. Behind
//! `PHANTOMYARD_CONTRACT_ROUTE=mcp` until R9.

use std::path::PathBuf;

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::mcp_auth_provider::{self, static_client_vault_key};
use crate::mcp_discovery::{self, DiscoverySuggestion, SuggestedAuth};
use crate::mcp_help::MCP_HELP;
use crate::mcp_hub::McpHub;
use crate::mcp_login::{self, BeginLoginOptions, LoginResult, WaitingInfo};
use crate::mcp_oauth_client::{self, ParsedOAuthClient};
use crate::mcp_oauth_engine::{LiveLoopbackHost, LiveOAuthAuthEngine, ReqwestOAuthHttp};
use crate::mcp_registry::{self, EnvVars, McpAuth, McpRegistry, McpServerEntry, McpTransport};
use crate::mcp_transport::{LiveMcpConnector, LiveMcpTransportHost};
use crate::vault::{err, out};
use crate::version;

/// A run the native side declines (a vault Rust cannot open): the TypeScript
/// engine answers that one.
const HAND_OVER: i32 = i32::MIN;

/// `resolvePersonaDir` (src/cli/mcp.ts): load the host config, resolve the
/// persona (flag, then `PHANTOMBOT_PERSONA`, then the default), join its dir.
fn resolve_persona_dir(p: &Parsed) -> Result<(String, PathBuf), String> {
    let cfg = crate::config::load(None).map_err(|e| e.to_string())?;
    let persona = crate::ask::resolve_persona(p.truthy_text("persona").as_deref(), &cfg);
    let dir = cfg.personas_dir.join(&persona);
    Ok((persona, dir))
}

/// `mcp help`: the full guide for agents.
fn help_run(_a: &Parsed) -> i32 {
    out(MCP_HELP);
    0
}

/// `runMcpList`: one line per registered server, sorted by id — never a
/// secret value.
fn list_lines(registry: &McpRegistry) -> Vec<String> {
    registry
        .mcp_servers
        .iter()
        .map(|(id, e)| {
            let transport = match e.transport {
                McpTransport::Stdio => "stdio",
                McpTransport::Http => "http",
            };
            let auth = match &e.auth {
                McpAuth::None => "none",
                McpAuth::Env(_) => "env",
                McpAuth::Header { .. } => "header",
                McpAuth::OAuth { .. } => "oauth",
            };
            let target = match e.transport {
                McpTransport::Stdio => {
                    let command = e.command.clone().unwrap_or_default();
                    let args = e.args.clone().unwrap_or_default().join(" ");
                    format!("{command} {args}").trim().to_string()
                }
                McpTransport::Http => e.url.clone().unwrap_or_default(),
            };
            format!("{id}  [{transport}, auth={auth}]  {target}")
        })
        .collect()
}

fn list_run(p: &Parsed) -> i32 {
    let (_, dir) = match resolve_persona_dir(p) {
        Ok(v) => v,
        Err(e) => {
            err(&format!("{e}\n"));
            return 1;
        }
    };
    let registry = match mcp_registry::load_registry(&dir) {
        Ok(r) => r,
        Err(e) => {
            err(&format!("{e}\n"));
            return 1;
        }
    };
    let lines = list_lines(&registry);
    if lines.is_empty() {
        out("(no MCP servers registered)\n");
        return 0;
    }
    for line in lines {
        out(&format!("{line}\n"));
    }
    0
}

/// `runMcpRemove`: unregister a server, optionally purging its vault secrets.
fn remove_run(p: &Parsed) -> i32 {
    let id = p.text("id").unwrap_or_default();
    let (persona, dir) = match resolve_persona_dir(p) {
        Ok(v) => v,
        Err(e) => {
            err(&format!("{e}\n"));
            return 1;
        }
    };
    let registry = match mcp_registry::load_registry(&dir) {
        Ok(r) => r,
        Err(e) => {
            err(&format!("{e}\n"));
            return 1;
        }
    };
    let entry = registry.mcp_servers.get(&id).cloned();
    let keys = entry
        .as_ref()
        .map(mcp_registry::referenced_vault_keys)
        .unwrap_or_default();
    // Open the vault BEFORE writing the registry: a host Rust cannot open
    // hands the whole command over to TypeScript instead of leaving a
    // half-done removal behind.
    let vault = if p.truthy("purge") && !keys.is_empty() {
        match crate::vault::resolve::host().and_then(|h| h.target(Some(&persona))) {
            Some(v) => Some(v),
            None => return HAND_OVER,
        }
    } else {
        None
    };
    let (next, removed) = mcp_registry::remove_server(&registry, &id);
    if !removed {
        err(&format!("no such MCP server: '{id}'\n"));
        return 1;
    }
    if let Err(e) = mcp_registry::save_registry(&dir, &next) {
        err(&format!("{e}\n"));
        return 1;
    }
    out(&format!("removed MCP server '{id}'\n"));
    if let Some(vault) = vault {
        for k in &keys {
            let _ = vault.unset(k);
        }
        out(&format!("  purged vault secrets: {}\n", keys.join(", ")));
    }
    0
}

// ─── login ────────────────────────────────────────────────────────────────────

/// How long `mcp login` keeps the loopback listener open awaiting the browser
/// redirect when the user doesn't pass `--wait` (`DEFAULT_LOGIN_WAIT_MS`).
const DEFAULT_LOGIN_WAIT_MS: u64 = 180_000;

/// JavaScript `Number(text)` — trimmed, `""` is 0, anything unparseable is NaN.
pub(crate) fn js_number(text: &str) -> f64 {
    let t = crate::js::trim(text);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        _ => t.parse::<f64>().unwrap_or(f64::NAN),
    }
}

/// `waitMs: args.wait ? Number(args.wait) : undefined`. `wait` is declared
/// `{ type: "string" }`, so citty leaves an empty value as `""` (falsy) but
/// keeps every numeric value as its string: `--wait 0` reaches the flow as
/// the string `"0"` → `Number("0") = 0` → `waitMs = 0`, which is nullish in
/// `input.waitMs ?? DEFAULT_LOGIN_WAIT_MS` and therefore opts out. Only an
/// absent/empty value falls back to the 180 s default. A non-finite or
/// negative number waits 0 — the manual `--code` path (`setTimeout(NaN)`
/// fires at once in TypeScript, which lands on the same pending hand-back).
fn wait_ms_arg(p: &Parsed) -> Option<u64> {
    let text = p.truthy_text("wait")?;
    let n = js_number(&text);
    Some(if n.is_finite() && n > 0.0 {
        n.floor() as u64
    } else {
        0
    })
}

/// `Math.round(waitMs / 1000)` for the waiting banner.
fn wait_seconds_display(wait_ms: u64) -> u64 {
    (wait_ms as f64 / 1000.0 + 0.5).floor() as u64
}

/// What `runLoginCli` writes on success: the authorized line, or the pending
/// block naming the manual `--code` command.
enum LoginCliOutcome {
    Authorized,
    Pending { redirect_url: String },
}

/// The OAuth flow itself, over the live engine (vault-backed provider + the
/// SDK's `auth()` port) and the real loopback listener. `Err` is the message
/// the CLI prints before exiting 1.
fn run_login_flow(
    id: &str,
    entry: &McpServerEntry,
    vault: &mut crate::vault::store::Vault,
    code: Option<&str>,
    redirect_url: Option<&str>,
    wait_ms: u64,
) -> Result<LoginCliOutcome, String> {
    if let Some(code) = code {
        let mut engine = LiveOAuthAuthEngine::new(vault, ReqwestOAuthHttp::default());
        mcp_login::complete_login(
            id,
            entry,
            &mut engine,
            code,
            redirect_url.unwrap_or_default(),
        )?;
        return Ok(LoginCliOutcome::Authorized);
    }
    let mut engine = LiveOAuthAuthEngine::new(vault, ReqwestOAuthHttp::default());
    let mut loopback = LiveLoopbackHost;
    let mut on_url = |url: &str| {
        out(&format!("Open this URL and approve:\n  {url}\n"));
    };
    let mut on_waiting = |info: &WaitingInfo| {
        out(&format!(
            "Waiting up to {}s for you to approve in the browser…\n",
            wait_seconds_display(info.wait_ms)
        ));
        out("If the browser is on another machine and can't reach this host, copy the '?code='\n");
        out("value from the redirect URL and run:\n");
        out(&format!(
            "  phantombot mcp login {id} --code <CODE> --redirect-url {}\n",
            info.redirect_url
        ));
    };
    let begun = mcp_login::begin_login(
        id,
        entry,
        &mut engine,
        &mut loopback,
        BeginLoginOptions {
            wait_for_redirect_ms: wait_ms,
            on_url: Some(&mut on_url),
            on_waiting: Some(&mut on_waiting),
        },
    )?;
    match begun {
        LoginResult::Authorized => Ok(LoginCliOutcome::Authorized),
        LoginResult::Pending { redirect_url, .. } => Ok(LoginCliOutcome::Pending { redirect_url }),
    }
}

/// `runMcpLogin`: the OAuth login flow for an oauth-auth server — begin it
/// (holding the loopback listener open for the browser redirect), or complete
/// a manual `--code` login — and the skip-DCR hint when dynamic client
/// registration is refused.
fn login_run(p: &Parsed) -> i32 {
    let id = p.text("id").unwrap_or_default();
    let (persona, dir) = match resolve_persona_dir(p) {
        Ok(v) => v,
        Err(e) => {
            err(&format!("{e}\n"));
            return 1;
        }
    };
    let registry = match mcp_registry::load_registry(&dir) {
        Ok(r) => r,
        Err(e) => {
            err(&format!("{e}\n"));
            return 1;
        }
    };
    let Some(entry) = registry.mcp_servers.get(&id).cloned() else {
        err(&format!("no such MCP server: '{id}'\n"));
        return 1;
    };
    let code = p.truthy_text("code");
    let redirect_url = p.truthy_text("redirect-url");
    if code.is_some() && redirect_url.is_none() {
        err("completing a login with --code also needs --redirect-url (the one printed when the flow began).\n");
        return 2;
    }
    // `openPersonaVault(dir)`: a vault Rust cannot open hands the whole command
    // over to TypeScript.
    let Some(mut vault) = crate::vault::resolve::host().and_then(|h| h.target(Some(&persona)))
    else {
        return HAND_OVER;
    };
    let wait_ms = wait_ms_arg(p).unwrap_or(DEFAULT_LOGIN_WAIT_MS);
    match run_login_flow(
        &id,
        &entry,
        &mut vault,
        code.as_deref(),
        redirect_url.as_deref(),
        wait_ms,
    ) {
        Ok(LoginCliOutcome::Authorized) => {
            out(&format!("'{id}' authorized.\n"));
            0
        }
        Ok(LoginCliOutcome::Pending { redirect_url }) => {
            // The TS writes a leading "\nNo redirect received yet. …".
            out("\n");
            out("No redirect received yet. Copy the '?code=' value from the redirect and run:\n");
            out(&format!(
                "  phantombot mcp login {id} --code <CODE> --redirect-url {redirect_url}\n"
            ));
            0
        }
        Err(message) => {
            err(&format!("{message}\n"));
            // Google (and some others) reject RFC 7591 DCR. When that is the
            // failure and no pre-registered client is stored yet, point the
            // agent at the skip-DCR path rather than leaving a dead end.
            if message
                .to_lowercase()
                .contains("dynamic client registration")
            {
                if let McpAuth::OAuth { token_ref, .. } = &entry.auth {
                    if vault
                        .get(&static_client_vault_key(token_ref))
                        .ok()
                        .flatten()
                        .and_then(|r| r.ok())
                        .is_none()
                    {
                        err("\n");
                        err("This server needs a pre-registered OAuth client. Have the user create one in the\n");
                        err("provider's console (e.g. Google Cloud Console → Credentials → OAuth client ID →\n");
                        err("Download JSON), then attach it and retry:\n");
                        err(&format!("  phantombot mcp add {id} --http --url <url> --oauth --client-file <credentials.json>\n"));
                        err(&format!("  phantombot mcp login {id}\n"));
                    }
                }
            }
            1
        }
    }
}

/// `defaultEnvVaultKey`: `MCP_<norm(id)>_<norm(var)>`, upper-cased and
/// shell-safe (a run of characters outside A-Z0-9 becomes one `_`).
/// `withHub`: the persona's registry and vault behind one hub. A vault Rust
/// cannot open is reported instead of contacting any server.
fn with_hub<T>(persona: Option<&str>, f: impl FnOnce(&mut McpHub) -> T) -> Result<T, String> {
    let cfg = crate::config::load(None).map_err(|e| e.to_string())?;
    let persona = crate::ask::resolve_persona(persona, &cfg);
    let dir = cfg.personas_dir.join(&persona);
    let registry = mcp_registry::load_registry(&dir)?;
    let vault = std::rc::Rc::new(
        crate::vault::resolve::host()
            .and_then(|h| h.target(Some(&persona)))
            .ok_or_else(|| format!("could not open the {persona} vault"))?,
    );
    let host = LiveMcpTransportHost::with_vault(std::rc::Rc::clone(&vault));
    let mut hub = McpHub::new(registry, Box::new(LiveMcpConnector::new(host, vault)));
    let out = f(&mut hub);
    hub.close();
    Ok(out)
}

/// `runMcpDescribe`: one server's tools + descriptions.
fn describe_run(p: &Parsed) -> i32 {
    let id = p.text("id").unwrap_or_default();
    let persona = p.truthy_text("persona");
    match with_hub(persona.as_deref(), |hub| {
        if hub.entry(&id).is_none() {
            err(&format!("no such MCP server: '{id}'\n"));
            return 1;
        }
        match hub.tools(&id) {
            Ok(tools) => {
                out(&format!("{id}: {} tool(s)\n", tools.len()));
                for t in &tools {
                    out(&format!(
                        "  {}  —  {}\n",
                        t.name,
                        t.description.as_deref().unwrap_or("(no description)")
                    ));
                }
                0
            }
            Err(e) => {
                err(&format!("{e}\n"));
                1
            }
        }
    }) {
        Ok(code) => code,
        Err(e) => {
            err(&format!("{e}\n"));
            1
        }
    }
}

/// `runMcpStatus`: whether server(s) are reachable + authenticated.
fn status_run(p: &Parsed) -> i32 {
    let only = p.truthy_text("id");
    let persona = p.truthy_text("persona");
    match with_hub(persona.as_deref(), |hub| {
        let ids = match &only {
            Some(id) => vec![id.clone()],
            None => hub.server_ids(),
        };
        if ids.is_empty() {
            out("(no MCP servers registered)\n");
            return 0;
        }
        let mut any_bad = false;
        for id in ids {
            if hub.entry(&id).is_none() {
                out(&format!("{id}: not registered\n"));
                any_bad = true;
                continue;
            }
            match hub.tools(&id) {
                Ok(tools) => out(&format!("{id}: OK — reachable, {} tool(s)\n", tools.len())),
                Err(e) => {
                    any_bad = true;
                    out(&format!("{id}: NOT READY — {e}\n"));
                }
            }
        }
        if any_bad {
            1
        } else {
            0
        }
    }) {
        Ok(code) => code,
        Err(e) => {
            err(&format!("{e}\n"));
            1
        }
    }
}

/// `runMcpSearch`: lazy tool discovery across every registered server.
fn search_run(p: &Parsed) -> i32 {
    let query = p.text("query").unwrap_or_default();
    let persona = p.truthy_text("persona");
    match with_hub(persona.as_deref(), |hub| {
        let (hits, errors) = hub.search(&query);
        if hits.is_empty() {
            out("(no matching tools)\n");
        }
        for h in &hits {
            out(&format!(
                "{}  —  {}\n",
                h.qualified_name,
                h.tool.description.clone().unwrap_or_default()
            ));
        }
        for (id, msg) in &errors {
            out(&format!("! {id} unreachable: {msg}\n"));
        }
        0
    }) {
        Ok(code) => code,
        Err(e) => {
            err(&format!("{e}\n"));
            1
        }
    }
}

/// `--args`: a JSON object of tool arguments (`{}` when omitted).
fn parse_call_args(
    raw: Option<&str>,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let Some(raw) = raw else {
        return Ok(serde_json::Map::new());
    };
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(serde_json::Value::Object(map)) => Ok(map),
        Ok(_) => Err("expected a JSON object".to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// `runMcpCall`: invoke one tool on a server.
fn call_run(p: &Parsed) -> i32 {
    let id = p.text("id").unwrap_or_default();
    let tool = p.text("tool").unwrap_or_default();
    let parsed_args = match parse_call_args(p.truthy_text("args").as_deref()) {
        Ok(map) => map,
        Err(e) => {
            err(&format!("--args must be a JSON object: {e}\n"));
            return 2;
        }
    };
    let persona = p.truthy_text("persona");
    match with_hub(persona.as_deref(), |hub| {
        if hub.entry(&id).is_none() {
            err(&format!("no such MCP server: '{id}'\n"));
            return 1;
        }
        match hub.call(&id, &tool, &parsed_args) {
            Ok(result) => {
                match serde_json::to_string_pretty(&result) {
                    Ok(text) => out(&format!("{text}\n")),
                    Err(_) => out(&format!("{result}\n")),
                }
                0
            }
            Err(e) => {
                err(&format!("{e}\n"));
                1
            }
        }
    }) {
        Ok(code) => code,
        Err(e) => {
            err(&format!("{e}\n"));
            1
        }
    }
}

fn default_env_vault_key(server_id: &str, env_var: &str) -> String {
    fn norm(s: &str) -> String {
        let mut out = String::new();
        let mut in_run = false;
        for c in s.to_uppercase().chars() {
            if c.is_ascii_uppercase() || c.is_ascii_digit() {
                out.push(c);
                in_run = false;
            } else if !in_run {
                out.push('_');
                in_run = true;
            }
        }
        out
    }
    format!("MCP_{}_{}", norm(server_id), norm(env_var))
}

/// `parseEnvSecrets`: a comma-joined list of `VAR` or `VAR=VAULT_KEY`.
fn parse_env_secrets(server_id: &str, raw: Option<&str>) -> EnvVars {
    let mut out = EnvVars::new();
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return out;
    };
    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match item.find('=') {
            Some(eq) if eq > 0 => out.insert(item[..eq].to_string(), item[eq + 1..].to_string()),
            _ => out.insert(item.to_string(), default_env_vault_key(server_id, item)),
        }
    }
    out
}

/// `csv`: a comma-joined list, trimmed and without empties (`None` when that
/// leaves nothing, or the flag was absent).
fn csv(raw: Option<&str>) -> Option<Vec<String>> {
    let raw = raw?;
    let items: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if items.is_empty() {
        None
    } else {
        Some(items)
    }
}

/// `pickTransport`: the flags win, then the command/url shorthand, then what
/// discovery suggested.
fn pick_transport(p: &Parsed, discovered: Option<&DiscoverySuggestion>) -> Option<&'static str> {
    if p.truthy("stdio") {
        return Some("stdio");
    }
    if p.truthy("http") {
        return Some("http");
    }
    if p.truthy("command") {
        return Some("stdio");
    }
    if p.truthy("url") {
        return Some("http");
    }
    match discovered.and_then(|d| d.transport.as_deref()) {
        Some("stdio") => Some("stdio"),
        Some("http") => Some("http"),
        _ => None,
    }
}

/// `buildStdioEntry`.
fn build_stdio_entry(
    p: &Parsed,
    id: &str,
    discovered: Option<&DiscoverySuggestion>,
) -> Result<McpServerEntry, String> {
    let command = p
        .truthy_text("command")
        .or_else(|| discovered.and_then(|d| d.command.clone()));
    let Some(command) = command else {
        return Err("stdio transport needs --command".to_string());
    };
    let args =
        csv(p.truthy_text("args").as_deref()).or_else(|| discovered.and_then(|d| d.args.clone()));
    let env = parse_env_secrets(id, p.truthy_text("env-secret").as_deref());
    let auth = if env.is_empty() {
        McpAuth::None
    } else {
        McpAuth::Env(env)
    };
    Ok(McpServerEntry {
        transport: McpTransport::Stdio,
        command: Some(command),
        args,
        url: None,
        auth,
        note: None,
    })
}

/// `buildHttpEntry`.
fn build_http_entry(
    p: &Parsed,
    id: &str,
    discovered: Option<&DiscoverySuggestion>,
) -> Result<McpServerEntry, String> {
    let url = p
        .truthy_text("url")
        .or_else(|| discovered.and_then(|d| d.url.clone()));
    let Some(url) = url else {
        return Err("http transport needs --url".to_string());
    };
    let suggested_oauth = discovered
        .map(|d| d.auth == SuggestedAuth::Oauth)
        .unwrap_or(false);
    let suggested_header = discovered
        .map(|d| d.auth == SuggestedAuth::Header)
        .unwrap_or(false);
    let auth = if p.truthy("oauth") || suggested_oauth {
        let token_ref = p
            .truthy_text("token-ref")
            .unwrap_or_else(|| default_env_vault_key(id, "OAUTH"));
        let scopes = csv(p.truthy_text("scopes").as_deref())
            .or_else(|| discovered.and_then(|d| d.scopes.clone()));
        McpAuth::OAuth { token_ref, scopes }
    } else if p.truthy("value-ref") || p.truthy("header") || suggested_header {
        let header = p
            .truthy_text("header")
            .unwrap_or_else(|| "Authorization".to_string());
        let value_ref = p
            .truthy_text("value-ref")
            .unwrap_or_else(|| default_env_vault_key(id, "TOKEN"));
        let prefix = p.truthy_text("header-prefix");
        McpAuth::Header {
            header,
            value_ref,
            prefix,
        }
    } else {
        McpAuth::None
    };
    Ok(McpServerEntry {
        transport: McpTransport::Http,
        command: None,
        args: None,
        url: Some(url),
        auth,
        note: None,
    })
}

/// `printNextSteps`, as the lines it writes.
fn next_steps_lines(id: &str, entry: &McpServerEntry, has_static_client: bool) -> Vec<String> {
    match &entry.auth {
        McpAuth::Env(env) => env
            .iter()
            .map(|(v, key)| {
                format!(
                    "  next: ask the user for '{v}', then  phantombot vault set {key} \"<value>\""
                )
            })
            .collect(),
        McpAuth::Header { value_ref, .. } => vec![format!(
            "  next: ask the user to generate a token, then  phantombot vault set {value_ref} \"<token>\""
        )],
        McpAuth::OAuth { .. } => {
            let mut lines = Vec::new();
            if !has_static_client {
                lines.push("  note: if 'mcp login' reports the server \"does not support dynamic client registration\",".to_string());
                lines.push("        the user must pre-register an OAuth client and re-run add with --client-file <credentials.json>".to_string());
            }
            lines.push(format!(
                "  next: run  phantombot mcp login {id}  and have the user approve the login link"
            ));
            lines
        }
        McpAuth::None => vec![format!("  next: verify with  phantombot mcp status {id}")],
    }
}

fn print_next_steps(id: &str, entry: &McpServerEntry, has_static_client: bool) {
    for line in next_steps_lines(id, entry, has_static_client) {
        out(&format!("{line}\n"));
    }
}

/// `runMcpAdd`: validate and register a server (or print the entry on
/// `--dry-run`). The vault client (when `--client-file`/`--client-id`) is
/// written BEFORE the registry entry so a registered server never lacks its
/// stored client.
fn add_run(p: &Parsed) -> i32 {
    let id = p.text("id").unwrap_or_default();
    if !mcp_registry::is_valid_server_id(&id) {
        err(&format!(
            "invalid server id '{id}': lowercase letters, digits, '-' or '_'.\n"
        ));
        return 2;
    }

    let from_url = p.truthy_text("from-url");
    let discovered = match &from_url {
        Some(url) => {
            let d = mcp_discovery::discover_from_url(url, mcp_discovery::DISCOVERY_TIMEOUT_MS);
            for note in &d.notes {
                out(&format!("• {note}\n"));
            }
            if !d.actionable && !p.truthy("stdio") && !p.truthy("http") {
                err("Discovery was inconclusive — not writing a registration. Ask the user for details or treat as unsupported.\n");
                return 1;
            }
            Some(d)
        }
        None => None,
    };

    let Some(transport) = pick_transport(p, discovered.as_ref()) else {
        err("Specify a transport: --stdio (local) or --http (remote), or use --from-url.\n");
        return 2;
    };

    let mut entry = match if transport == "stdio" {
        build_stdio_entry(p, &id, discovered.as_ref())
    } else {
        build_http_entry(p, &id, discovered.as_ref())
    } {
        Ok(entry) => entry,
        Err(msg) => {
            err(&format!("{msg}\n"));
            return 2;
        }
    };
    if let Some(url) = &from_url {
        entry.note = p.truthy_text("note").or_else(|| Some(url.clone()));
    } else if p.truthy("note") {
        entry.note = p.truthy_text("note");
    }

    // Pre-registered OAuth client (skip-DCR): parse it now so a bad file
    // fails before anything is written.
    let client_file = p.truthy_text("client-file");
    let client_id = p.truthy_text("client-id");
    let mut pre_client: Option<ParsedOAuthClient> = None;
    if client_file.is_some() || client_id.is_some() {
        if !matches!(entry.auth, McpAuth::OAuth { .. }) {
            err("--client-file/--client-id only apply to an oauth server (add --oauth too).\n");
            return 2;
        }
        let parsed = match &client_file {
            Some(path) => match std::fs::read_to_string(path) {
                Ok(raw) => mcp_oauth_client::parse_oauth_client_file(&raw),
                Err(e) => Err(e.to_string()),
            },
            None => Ok(ParsedOAuthClient {
                client_id: client_id.clone().unwrap_or_default(),
                client_secret: p.truthy_text("client-secret"),
            }),
        };
        match parsed {
            Ok(client) => pre_client = Some(client),
            Err(msg) => {
                err(&format!("{msg}\n"));
                return 2;
            }
        }
    }

    let token_ref = match &entry.auth {
        McpAuth::OAuth { token_ref, .. } => Some(token_ref.clone()),
        _ => None,
    };

    if p.truthy("dry-run") {
        out(&mcp_registry::render_entry_document(&id, &entry));
        if let (Some(client), Some(token_ref)) = (&pre_client, &token_ref) {
            let secret = client
                .client_secret
                .as_deref()
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            out(&format!(
                "  would store pre-registered client {} (secret: {}) in vault key {}\n",
                client.client_id,
                if secret { "yes" } else { "no" },
                mcp_auth_provider::static_client_vault_key(token_ref)
            ));
        }
        print_next_steps(&id, &entry, pre_client.is_some());
        return 0;
    }

    let (persona, dir) = match resolve_persona_dir(p) {
        Ok(v) => v,
        Err(e) => {
            err(&format!("{e}\n"));
            return 1;
        }
    };

    // Write the vault client secret BEFORE the registry entry. The registry is
    // what agents read to reach a server; if we registered first and the vault
    // write then failed, we'd leave a server registered without its stored
    // client.
    if let (Some(client), Some(token_ref)) = (&pre_client, &token_ref) {
        let mut vault = match crate::vault::resolve::host().and_then(|h| h.target(Some(&persona))) {
            Some(v) => v,
            None => return HAND_OVER,
        };
        mcp_auth_provider::write_static_client(
            &mut vault,
            token_ref,
            &mcp_oauth_client::to_client_information(client),
        );
        out(&format!("  stored pre-registered OAuth client {} in the vault (DCR will be skipped for this server)\n",
            client.client_id));
    }

    let registry = match mcp_registry::load_registry(&dir) {
        Ok(r) => r,
        Err(e) => {
            err(&format!("{e}\n"));
            return 1;
        }
    };
    let next = match mcp_registry::upsert_server(&registry, &id, &entry) {
        Ok(n) => n,
        Err(e) => {
            err(&format!("{e}\n"));
            return 1;
        }
    };
    if let Err(e) = mcp_registry::save_registry(&dir, &next) {
        err(&format!("{e}\n"));
        return 1;
    }
    out(&format!("registered MCP server '{id}' ({transport})\n"));
    print_next_steps(&id, &entry, pre_client.is_some());
    0
}

const PERSONA_ARG: ArgDef = ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description: "Persona whose registry to use. Defaults to PHANTOMBOT_PERSONA / default persona.",
    default: None,
    alias: None,
};

const ADD_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: true,
        description: "Server id (lowercase, e.g. 'github').",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
    ArgDef {
        name: "stdio",
        kind: ArgKind::Boolean,
        required: false,
        description: "Local stdio server.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "http",
        kind: ArgKind::Boolean,
        required: false,
        description: "Remote http server.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "command",
        kind: ArgKind::String,
        required: false,
        description: "stdio: command to spawn (e.g. npx).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "args",
        kind: ArgKind::String,
        required: false,
        description: "stdio: comma-separated argv (e.g. '-y,some-mcp').",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "url",
        kind: ArgKind::String,
        required: false,
        description: "http: the MCP endpoint URL.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "env-secret",
        kind: ArgKind::String,
        required: false,
        description: "env auth: 'VAR' or 'VAR=VAULT_KEY' (repeat via comma). Injects the vault secret into the stdio child.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "value-ref",
        kind: ArgKind::String,
        required: false,
        description: "header auth: vault key holding the bearer token.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "header",
        kind: ArgKind::String,
        required: false,
        description: "header auth: header name (default Authorization).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "header-prefix",
        kind: ArgKind::String,
        required: false,
        description: "header auth: scheme prefix, e.g. 'Bearer '.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "oauth",
        kind: ArgKind::Boolean,
        required: false,
        description: "oauth auth: interactive OAuth 2.1 (finish with `mcp login`).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "token-ref",
        kind: ArgKind::String,
        required: false,
        description: "oauth auth: vault key stem for tokens (default derived).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "scopes",
        kind: ArgKind::String,
        required: false,
        description: "oauth auth: comma-separated scopes.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "client-file",
        kind: ArgKind::String,
        required: false,
        description: "oauth auth: path to a downloaded OAuth-client credentials.json (skip-DCR; e.g. Google). Stored in the vault.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "client-id",
        kind: ArgKind::String,
        required: false,
        description: "oauth auth: OAuth client_id supplied directly (alternative to --client-file).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "client-secret",
        kind: ArgKind::String,
        required: false,
        description: "oauth auth: OAuth client_secret (paired with --client-id).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "from-url",
        kind: ArgKind::String,
        required: false,
        description: "Infer transport+auth from a pasted 'Learn More' link and write the registration.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "note",
        kind: ArgKind::String,
        required: false,
        description: "Freeform note (e.g. the setup link).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "dry-run",
        kind: ArgKind::Boolean,
        required: false,
        description: "Print the entry that would be written, don't save.",
        default: None,
        alias: None,
    },
];

const DESCRIBE_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: true,
        description: "Server id.",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
];

const STATUS_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: false,
        description: "Server id (omit for all).",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
];

const SEARCH_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "query",
        kind: ArgKind::Positional,
        required: false,
        description: "Keywords (omit to list all).",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
];

const CALL_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: true,
        description: "Server id.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "tool",
        kind: ArgKind::Positional,
        required: true,
        description: "Tool name (unqualified).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "args",
        kind: ArgKind::String,
        required: false,
        description: "Tool arguments as a JSON object.",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
];

const LOGIN_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: true,
        description: "Server id.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "code",
        kind: ArgKind::String,
        required: false,
        description: "Complete a login with a pasted authorization code.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "redirect-url",
        kind: ArgKind::String,
        required: false,
        description: "The redirect URL printed when the flow began (needed with --code).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "wait",
        kind: ArgKind::String,
        required: false,
        description: "Milliseconds to hold the loopback listener open for the browser redirect (default 180000; '0' = manual --code path only).",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
];

const REMOVE_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: true,
        description: "Server id.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "purge",
        kind: ArgKind::Boolean,
        required: false,
        description: "Also delete the server's secrets from the vault.",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
];

const LIST_ARGS: &[ArgDef] = &[PERSONA_ARG];
/// `runMcpProxy`: serve the shared tool catalog on stdio until the harness
/// closes the pipe. Persona and conversation come from the env the harness
/// spawned us with; `--persona` wins.
fn proxy_run(p: &Parsed) -> i32 {
    let env: std::collections::BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let catalog = crate::pbot_catalog::host_catalog(&env, p.truthy_text("persona").as_deref());
    let mut host = crate::mcp_proxy_stdio::StdioProxyHost::new(
        std::io::BufReader::new(std::io::stdin()),
        std::io::stdout(),
    );
    let served = crate::mcp_proxy::run_proxy_stdio(
        crate::mcp_proxy_stdio::CatalogProxy::new(catalog),
        &mut host,
    );
    match served {
        Ok(()) => 0,
        Err(e) => {
            cli::show_thrown(&e);
            1
        }
    }
}

const PROXY_ARGS: &[ArgDef] = &[PERSONA_ARG];

const HELP: CommandDef = CommandDef {
    name: "help",
    description:
        "Full guide: the three auth methods and the zero-config-file setup flow (for agents).",
    args: &[],
    subcommands: &[],
    run: Some(help_run),
};

const ADD: CommandDef = CommandDef {
    name: "add",
    description: "Register a server. Use --stdio/--http with an auth method, or --from-url <link> for guided discovery.",
    args: ADD_ARGS,
    subcommands: &[],
    run: Some(add_run),
};

const LIST: CommandDef = CommandDef {
    name: "list",
    description: "List registered servers (never prints secret values).",
    args: LIST_ARGS,
    subcommands: &[],
    run: Some(list_run),
};

const DESCRIBE: CommandDef = CommandDef {
    name: "describe",
    description: "Show one server's tools + schemas (connects to it).",
    args: DESCRIBE_ARGS,
    subcommands: &[],
    run: Some(describe_run),
};

const STATUS: CommandDef = CommandDef {
    name: "status",
    description: "Check whether server(s) are reachable + authenticated.",
    args: STATUS_ARGS,
    subcommands: &[],
    run: Some(status_run),
};

const SEARCH: CommandDef = CommandDef {
    name: "search",
    description: "Lazy tool discovery across registered servers.",
    args: SEARCH_ARGS,
    subcommands: &[],
    run: Some(search_run),
};

const CALL: CommandDef = CommandDef {
    name: "call",
    description: "Invoke a tool on a server.",
    args: CALL_ARGS,
    subcommands: &[],
    run: Some(call_run),
};

const LOGIN: CommandDef = CommandDef {
    name: "login",
    description: "Run the OAuth login flow for an oauth-auth server.",
    args: LOGIN_ARGS,
    subcommands: &[],
    run: Some(login_run),
};

const REMOVE: CommandDef = CommandDef {
    name: "remove",
    description: "Unregister a server (optionally purge its vault secrets).",
    args: REMOVE_ARGS,
    subcommands: &[],
    run: Some(remove_run),
};

const PROXY: CommandDef = CommandDef {
    name: "proxy",
    description: "Run the aggregated loopback MCP proxy on stdio (used by MCP-native harnesses).",
    args: PROXY_ARGS,
    subcommands: &[],
    run: Some(proxy_run),
};

const MCP: CommandDef = CommandDef {
    name: "mcp",
    description: "Connect this persona to MCP servers; the agent manages them, not a config file.",
    args: &[],
    subcommands: &[
        HELP, ADD, LIST, DESCRIBE, STATUS, SEARCH, CALL, LOGIN, REMOVE, PROXY,
    ],
    run: None,
};

/// `mcp <sub> ...` (without the leading `mcp`). `None` when the action itself
/// must be answered by TypeScript.
pub fn run(args: &[String]) -> Option<i32> {
    let code = cli::run_command(
        &MCP,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    );
    if code == HAND_OVER {
        None
    } else {
        Some(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tree_carries_every_mcp_subcommand() {
        let names: Vec<&str> = MCP.subcommands.iter().map(|c| c.name).collect();
        assert_eq!(
            names,
            vec![
                "help", "add", "list", "describe", "status", "search", "call", "login", "remove",
                "proxy"
            ]
        );
    }

    #[test]
    fn add_takes_id_then_persona_then_every_flag() {
        assert_eq!(ADD_ARGS.len(), 20);
        assert_eq!(ADD_ARGS[0].name, "id");
        assert_eq!(ADD_ARGS[0].kind, ArgKind::Positional);
        assert!(ADD_ARGS[0].required);
        assert_eq!(ADD_ARGS[1].name, "persona");
        assert_eq!(ADD_ARGS[19].name, "dry-run");
        assert_eq!(ADD_ARGS[19].kind, ArgKind::Boolean);
    }

    #[test]
    fn list_lines_match_the_typescript_format() {
        let mut reg = McpRegistry::default();
        reg.mcp_servers.insert(
            "github".into(),
            crate::mcp_registry::McpServerEntry {
                transport: McpTransport::Stdio,
                command: Some("npx".into()),
                args: Some(vec![
                    "-y".into(),
                    "@modelcontextprotocol/server-github".into(),
                ]),
                url: None,
                auth: McpAuth::None,
                note: None,
            },
        );
        reg.mcp_servers.insert(
            "linear".into(),
            crate::mcp_registry::McpServerEntry {
                transport: McpTransport::Http,
                command: None,
                args: None,
                url: Some("https://mcp.linear.app/sse".into()),
                auth: McpAuth::Header {
                    header: "Authorization".into(),
                    value_ref: "MCP_LINEAR_TOKEN".into(),
                    prefix: None,
                },
                note: None,
            },
        );
        assert_eq!(
            list_lines(&reg),
            vec![
                "github  [stdio, auth=none]  npx -y @modelcontextprotocol/server-github",
                "linear  [http, auth=header]  https://mcp.linear.app/sse",
            ]
        );
        // No args: the trailing space is trimmed.
        let mut bare = McpRegistry::default();
        bare.mcp_servers.insert(
            "local".into(),
            crate::mcp_registry::McpServerEntry {
                transport: McpTransport::Stdio,
                command: Some("my-mcp".into()),
                args: None,
                url: None,
                auth: McpAuth::None,
                note: None,
            },
        );
        assert_eq!(list_lines(&bare), vec!["local  [stdio, auth=none]  my-mcp"]);
        assert!(list_lines(&McpRegistry::default()).is_empty());
    }

    #[test]
    fn every_subcommand_is_native() {
        let is_fn = |slot: Option<fn(&Parsed) -> i32>, want: fn(&Parsed) -> i32| {
            slot.is_some_and(|f| std::ptr::fn_addr_eq(f, want))
        };
        assert!(is_fn(HELP.run, help_run));
        assert!(is_fn(ADD.run, add_run));
        assert!(is_fn(LIST.run, list_run));
        assert!(is_fn(LOGIN.run, login_run));
        assert!(is_fn(REMOVE.run, remove_run));
        assert!(is_fn(DESCRIBE.run, describe_run));
        assert!(is_fn(STATUS.run, status_run));
        assert!(is_fn(SEARCH.run, search_run));
        assert!(is_fn(CALL.run, call_run));
        assert!(is_fn(PROXY.run, proxy_run));
    }

    #[test]
    fn call_args_parse_a_json_object_and_reject_anything_else() {
        assert!(parse_call_args(None).unwrap().is_empty());
        let map = parse_call_args(Some(r#"{"q":"hi","n":1}"#)).unwrap();
        assert_eq!(map.get("q"), Some(&serde_json::json!("hi")));
        assert_eq!(map.get("n"), Some(&serde_json::json!(1)));
        assert_eq!(
            parse_call_args(Some("[1]")).err().as_deref(),
            Some("expected a JSON object")
        );
        assert!(parse_call_args(Some("{oops")).is_err());
    }

    #[test]
    fn the_wait_flag_is_read_as_a_js_number_and_waits_zero_when_unusable() {
        fn parsed(extra: &[&str]) -> Parsed {
            let mut argv: Vec<String> = vec!["srv".to_string()];
            argv.extend(extra.iter().map(|s| s.to_string()));
            cli::parse_args(&argv, LOGIN_ARGS).expect("valid mcp login argv")
        }
        // Absent and the empty value (`--wait` as a bare flag) are the only
        // "no wait flag" cases: the 180 s default. `--wait 0` / `0.0` is the
        // string `"0"` in TypeScript (citty keeps string options as strings),
        // truthy, and `Number("0") = 0` opts straight out of the wait. `-5`
        // and a NaN value wait 0 too (a non-positive/NaN waitMs returns
        // pending at once).
        assert_eq!(wait_ms_arg(&parsed(&[])), None);
        assert_eq!(wait_ms_arg(&parsed(&["--wait", ""])), None);
        assert_eq!(wait_ms_arg(&parsed(&["--wait", "0"])), Some(0));
        assert_eq!(wait_ms_arg(&parsed(&["--wait", "0.0"])), Some(0));
        assert_eq!(wait_ms_arg(&parsed(&["--wait=-5"])), Some(0));
        // A bare `--wait` followed by a dash-leading token is a boolean flag in
        // the parser (mri reads `-5` as a short flag), so the string option
        // arrives as the empty string, i.e. absent.
        assert_eq!(wait_ms_arg(&parsed(&["--wait", "-5"])), None);
        assert_eq!(wait_ms_arg(&parsed(&["--wait", "2000"])), Some(2000));
        assert_eq!(wait_ms_arg(&parsed(&["--wait", " 1500 "])), Some(1500));
        assert_eq!(wait_ms_arg(&parsed(&["--wait=2500"])), Some(2500));
        assert_eq!(wait_ms_arg(&parsed(&["--wait=1.9"])), Some(1));
        // Number("abc") is NaN: the manual path rather than a NaN banner.
        assert_eq!(wait_ms_arg(&parsed(&["--wait", "abc"])), Some(0));
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number(" 12 "), 12.0);
        assert!(js_number("abc").is_nan());
        assert_eq!(js_number("-Infinity"), f64::NEG_INFINITY);
        // The banner rounds like Math.round(waitMs / 1000).
        assert_eq!(wait_seconds_display(180_000), 180);
        assert_eq!(wait_seconds_display(1_500), 2);
        assert_eq!(wait_seconds_display(1_499), 1);
    }

    fn parsed(argv: &[&str]) -> Parsed {
        let raw: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        cli::parse_args(&raw, ADD_ARGS).expect("valid mcp add argv")
    }

    #[test]
    fn empty_string_flags_read_as_absent_like_truthy_string_mapping() {
        // citty maps every string flag through `args.x ? String(args.x) : undefined`,
        // so an empty-string flag reaches runMcpAdd as undefined.
        let p = parsed(&["weather", "--stdio", "--command", ""]);
        assert_eq!(p.text("command").as_deref(), Some(""));
        assert_eq!(p.truthy_text("command"), None);
        assert_eq!(
            build_stdio_entry(&p, "weather", None).unwrap_err(),
            "stdio transport needs --command"
        );
        let no_url = parsed(&["weather", "--http", "--url", ""]);
        assert_eq!(
            build_http_entry(&no_url, "weather", None).unwrap_err(),
            "http transport needs --url"
        );
        // Empty --token-ref / --header / --value-ref fall back to the defaults.
        let oauth = parsed(&[
            "weather",
            "--http",
            "--url",
            "https://weather.example/mcp",
            "--oauth",
            "--token-ref",
            "",
        ]);
        let entry = build_http_entry(&oauth, "weather", None).unwrap();
        match &entry.auth {
            McpAuth::OAuth { token_ref, scopes } => {
                assert_eq!(token_ref, "MCP_WEATHER_OAUTH");
                assert!(scopes.is_none());
            }
            other => panic!("expected oauth auth, got {other:?}"),
        }
        let header = parsed(&[
            "weather",
            "--http",
            "--url",
            "https://weather.example/mcp",
            "--header",
            "",
            "--value-ref",
            "WEATHER_TOKEN",
        ]);
        let entry = build_http_entry(&header, "weather", None).unwrap();
        match &entry.auth {
            McpAuth::Header {
                header: name,
                value_ref,
                prefix,
            } => {
                assert_eq!(name, "Authorization");
                assert_eq!(value_ref, "WEATHER_TOKEN");
                assert!(prefix.is_none());
            }
            other => panic!("expected header auth, got {other:?}"),
        }
        let header = parsed(&[
            "weather",
            "--http",
            "--url",
            "https://weather.example/mcp",
            "--header",
            "X-Api-Key",
            "--value-ref",
            "",
        ]);
        let entry = build_http_entry(&header, "weather", None).unwrap();
        match &entry.auth {
            McpAuth::Header {
                header: name,
                value_ref,
                prefix,
            } => {
                assert_eq!(name, "X-Api-Key");
                assert_eq!(value_ref, "MCP_WEATHER_TOKEN");
                assert!(prefix.is_none());
            }
            other => panic!("expected header auth, got {other:?}"),
        }
        // Empty --client-secret is absent, so the client registers as public.
        let p = parsed(&[
            "weather",
            "--http",
            "--url",
            "https://weather.example/mcp",
            "--oauth",
            "--client-id",
            "cid",
            "--client-secret",
            "",
        ]);
        assert_eq!(p.truthy_text("client-secret"), None);
        assert_eq!(p.truthy_text("note"), None);
    }

    #[test]
    fn env_vault_keys_are_shell_safe_and_namespaced() {
        assert_eq!(
            default_env_vault_key("my-server", "api.key"),
            "MCP_MY_SERVER_API_KEY"
        );
        assert_eq!(default_env_vault_key("srv", "X"), "MCP_SRV_X");
        // Runs of separators collapse to one underscore.
        assert_eq!(default_env_vault_key("a--b", "c  d"), "MCP_A_B_C_D");
    }

    #[test]
    fn env_secrets_parse_both_forms_and_keep_order() {
        let env = parse_env_secrets("srv", Some("API_KEY,TOKEN=CUSTOM"));
        assert_eq!(
            env.iter().collect::<Vec<_>>(),
            vec![
                &("API_KEY".to_string(), "MCP_SRV_API_KEY".to_string()),
                &("TOKEN".to_string(), "CUSTOM".to_string()),
            ]
        );
        assert!(parse_env_secrets("srv", None).is_empty());
        assert!(parse_env_secrets("srv", Some("")).is_empty());
        // A repeated key keeps its first position and its last value.
        let dup = parse_env_secrets("srv", Some("A=1,A=2,B"));
        assert_eq!(
            dup.iter().collect::<Vec<_>>(),
            vec![
                &("A".to_string(), "2".to_string()),
                &("B".to_string(), "MCP_SRV_B".to_string()),
            ]
        );
    }

    #[test]
    fn csv_drops_empties_and_is_none_when_nothing_stays() {
        assert_eq!(csv(None), None);
        assert_eq!(csv(Some("")), None);
        assert_eq!(csv(Some(" , ")), None);
        assert_eq!(
            csv(Some("-y, weather-mcp")),
            Some(vec!["-y".to_string(), "weather-mcp".to_string()])
        );
    }

    #[test]
    fn stdio_entry_mirrors_build_stdio_entry() {
        let p = parsed(&[
            "weather",
            "--stdio",
            "--command",
            "npx",
            "--args=-y,weather-mcp",
            "--env-secret",
            "WEATHER_API_KEY",
        ]);
        let entry = build_stdio_entry(&p, "weather", None).unwrap();
        assert_eq!(entry.transport, McpTransport::Stdio);
        assert_eq!(entry.command.as_deref(), Some("npx"));
        assert_eq!(
            entry.args,
            Some(vec!["-y".to_string(), "weather-mcp".to_string()])
        );
        match &entry.auth {
            McpAuth::Env(env) => assert_eq!(
                env.get("WEATHER_API_KEY").map(String::as_str),
                Some("MCP_WEATHER_WEATHER_API_KEY")
            ),
            other => panic!("expected env auth, got {other:?}"),
        }
        // No env secret: auth is none.
        let plain =
            build_stdio_entry(&parsed(&["a", "--stdio", "--command", "npx"]), "a", None).unwrap();
        assert_eq!(plain.auth, McpAuth::None);
        // Missing command is the TS error text.
        assert_eq!(
            build_stdio_entry(&parsed(&["a", "--stdio"]), "a", None).unwrap_err(),
            "stdio transport needs --command"
        );
    }

    #[test]
    fn http_entry_mirrors_build_http_entry() {
        let oauth = build_http_entry(
            &parsed(&["gh", "--http", "--url", "https://api.test/mcp", "--oauth"]),
            "gh",
            None,
        )
        .unwrap();
        assert_eq!(
            oauth.auth,
            McpAuth::OAuth {
                token_ref: "MCP_GH_OAUTH".into(),
                scopes: None
            }
        );
        let scopes = build_http_entry(
            &parsed(&[
                "gh",
                "--http",
                "--url",
                "https://api.test/mcp",
                "--oauth",
                "--token-ref",
                "T",
                "--scopes",
                "a, b",
            ]),
            "gh",
            None,
        )
        .unwrap();
        assert_eq!(
            scopes.auth,
            McpAuth::OAuth {
                token_ref: "T".into(),
                scopes: Some(vec!["a".to_string(), "b".to_string()])
            }
        );
        let header = build_http_entry(
            &parsed(&[
                "linear",
                "--http",
                "--url",
                "https://api.test/mcp",
                "--value-ref",
                "LINEAR_TOKEN",
            ]),
            "linear",
            None,
        )
        .unwrap();
        assert_eq!(
            header.auth,
            McpAuth::Header {
                header: "Authorization".into(),
                value_ref: "LINEAR_TOKEN".into(),
                prefix: None
            }
        );
        // --header alone is enough to pick header auth.
        let custom = build_http_entry(
            &parsed(&[
                "c",
                "--http",
                "--url",
                "https://x/mcp",
                "--header",
                "X-Key",
                "--header-prefix",
                "Bearer ",
            ]),
            "c",
            None,
        )
        .unwrap();
        assert_eq!(
            custom.auth,
            McpAuth::Header {
                header: "X-Key".into(),
                value_ref: "MCP_C_TOKEN".into(),
                prefix: Some("Bearer ".into())
            }
        );
        let none = build_http_entry(
            &parsed(&["pub", "--http", "--url", "https://x/mcp"]),
            "pub",
            None,
        )
        .unwrap();
        assert_eq!(none.auth, McpAuth::None);
        assert_eq!(
            build_http_entry(&parsed(&["p", "--http"]), "p", None).unwrap_err(),
            "http transport needs --url"
        );
    }

    #[test]
    fn transport_pick_prefers_flags_then_shorthand() {
        assert_eq!(
            pick_transport(&parsed(&["a", "--stdio", "--http"]), None),
            Some("stdio")
        );
        assert_eq!(
            pick_transport(&parsed(&["a", "--command", "npx"]), None),
            Some("stdio")
        );
        assert_eq!(
            pick_transport(&parsed(&["a", "--url", "u"]), None),
            Some("http")
        );
        assert_eq!(pick_transport(&parsed(&["a"]), None), None);
    }

    #[test]
    fn next_steps_match_the_typescript_wording() {
        let env = McpServerEntry {
            transport: McpTransport::Stdio,
            command: Some("npx".into()),
            args: None,
            url: None,
            auth: McpAuth::Env(parse_env_secrets("weather", Some("WEATHER_API_KEY"))),
            note: None,
        };
        assert_eq!(
            next_steps_lines("weather", &env, false),
            vec!["  next: ask the user for 'WEATHER_API_KEY', then  phantombot vault set MCP_WEATHER_WEATHER_API_KEY \"<value>\""]
        );
        let header = McpServerEntry {
            transport: McpTransport::Http,
            command: None,
            args: None,
            url: Some("https://api.test/mcp".into()),
            auth: McpAuth::Header {
                header: "Authorization".into(),
                value_ref: "LINEAR_TOKEN".into(),
                prefix: None,
            },
            note: None,
        };
        assert_eq!(
            next_steps_lines("linear", &header, false),
            vec!["  next: ask the user to generate a token, then  phantombot vault set LINEAR_TOKEN \"<token>\""]
        );
        let oauth = McpServerEntry {
            transport: McpTransport::Http,
            command: None,
            args: None,
            url: Some("https://api.test/mcp".into()),
            auth: McpAuth::OAuth {
                token_ref: "MCP_GH_OAUTH".into(),
                scopes: None,
            },
            note: None,
        };
        assert_eq!(
            next_steps_lines("gh", &oauth, false),
            vec![
                "  note: if 'mcp login' reports the server \"does not support dynamic client registration\",",
                "        the user must pre-register an OAuth client and re-run add with --client-file <credentials.json>",
                "  next: run  phantombot mcp login gh  and have the user approve the login link",
            ]
        );
        // A stored static client drops the DCR note and keeps the login line.
        assert_eq!(
            next_steps_lines("gh", &oauth, true),
            vec!["  next: run  phantombot mcp login gh  and have the user approve the login link"]
        );
        let none = McpServerEntry {
            transport: McpTransport::Http,
            command: None,
            args: None,
            url: Some("https://x/mcp".into()),
            auth: McpAuth::None,
            note: None,
        };
        assert_eq!(
            next_steps_lines("pub", &none, false),
            vec!["  next: verify with  phantombot mcp status pub"]
        );
    }

    /// A direct write would land on the `mcp proxy` stdio JSON-RPC channel.
    #[test]
    fn help_and_the_dry_run_document_go_through_the_captured_output() {
        let call = |line: &str| {
            let argv: Vec<String> = line.split(' ').map(String::from).collect();
            crate::vault::capture_output(|| run(&argv))
        };
        let (code, text, errors) = call("help");
        assert_eq!(
            (code, text.as_str(), errors.as_str()),
            (Some(0), MCP_HELP, "")
        );
        let (code, text, errors) = call("add dryone --command npx --dry-run");
        assert_eq!((code, errors.as_str()), (Some(0), ""));
        let document =
            "{\n  \"dryone\": {\n    \"transport\": \"stdio\",\n    \"command\": \"npx\",";
        assert!(text.starts_with(document), "{text}");
    }

    #[test]
    fn dry_run_document_is_json_stringify_with_two_spaces() {
        let entry = McpServerEntry {
            transport: McpTransport::Stdio,
            command: Some("npx".into()),
            args: None,
            url: None,
            auth: McpAuth::None,
            note: None,
        };
        assert_eq!(
            mcp_registry::render_entry_document("dryone", &entry),
            "{\n  \"dryone\": {\n    \"transport\": \"stdio\",\n    \"command\": \"npx\",\n    \"auth\": {\n      \"type\": \"none\"\n    }\n  }\n}\n"
        );
        let http = McpServerEntry {
            transport: McpTransport::Http,
            command: None,
            args: None,
            url: Some("https://api.test/mcp".into()),
            auth: McpAuth::OAuth {
                token_ref: "MCP_GH_OAUTH".into(),
                scopes: Some(vec!["read".into()]),
            },
            note: Some("https://docs".into()),
        };
        assert_eq!(
            mcp_registry::render_entry_document("gh", &http),
            "{\n  \"gh\": {\n    \"transport\": \"http\",\n    \"url\": \"https://api.test/mcp\",\n    \"auth\": {\n      \"type\": \"oauth\",\n      \"tokenRef\": \"MCP_GH_OAUTH\",\n      \"scopes\": [\n        \"read\"\n      ]\n    },\n    \"note\": \"https://docs\"\n  }\n}\n"
        );
    }

    #[test]
    fn status_empty_id_reads_as_absent_like_truthy_string_mapping() {
        let raw: Vec<String> = vec![String::new()];
        let p = cli::parse_args(&raw, STATUS_ARGS).expect("valid mcp status argv");
        assert_eq!(p.text("id").as_deref(), Some(""));
        assert_eq!(p.truthy_text("id"), None);
    }

    #[test]
    fn positional_requirements_match_the_commands() {
        assert!(DESCRIBE_ARGS[0].required);
        assert!(!STATUS_ARGS[0].required);
        assert!(!SEARCH_ARGS[0].required);
        assert!(CALL_ARGS[0].required && CALL_ARGS[1].required);
        assert!(LOGIN_ARGS[0].required);
        assert!(REMOVE_ARGS[0].required);
    }
}
