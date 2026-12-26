//! MCP server registry (`src/mcp/registry.ts`), R6.
//!
//! The per-persona list of declared MCP servers (`<persona-dir>/mcp.json`):
//! transport + auth shapes, strict validation, the read/write helpers and the
//! vault-reference resolution. Deliberately pure I/O + validation: no
//! network, no SDK, no vault decryption. Secrets are referenced BY VAULT KEY
//! (`valueRef`, `tokenRef`, env-value refs) and only resolved to real values
//! at connection time (`resolve_server_secrets`), so `mcp.json` never holds a
//! plaintext credential.
//!
//! `save_registry` renders the same pretty JSON as `JSON.stringify(v, null,
//! 2) + "\n"` in the TS field order (transport, command/args | url, auth,
//! note; auth carries type then its own fields). The `auth.env` map keeps its
//! declaration order (JS object member order), so `referenced_vault_keys`
//! returns vault keys in the same order as `Object.values`. Server ids stay a
//! BTreeMap, written key-sorted where TS keeps insertion order — the parsed
//! document is the same either way.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

/// Filename of the per-persona MCP registry inside a persona dir.
pub const MCP_REGISTRY_FILE: &str = "mcp.json";

/// Transport by which phantombot reaches an MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransport {
    Stdio,
    Http,
}

/// `auth.env` entries in JavaScript object member order: the declaration
/// order in `mcp.json` (insertion order for an entry built in code). A
/// repeated key keeps its first position and last value, as `JSON.parse` does.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EnvVars(Vec<(String, String)>);

impl EnvVars {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, key: String, value: String) {
        match self.0.iter_mut().find(|(k, _)| *k == key) {
            Some((_, v)) => *v = value,
            None => self.0.push((key, value)),
        }
    }

    pub fn get(&self, key: &str) -> Option<&String> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn iter(&self) -> impl Iterator<Item = &(String, String)> {
        self.0.iter()
    }

    pub fn values(&self) -> impl Iterator<Item = &String> {
        self.0.iter().map(|(_, v)| v)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<(String, String)> for EnvVars {
    /// Same rule as `insert`: a repeated key keeps its first position and its
    /// last value.
    fn from_iter<I: IntoIterator<Item = (String, String)>>(iter: I) -> Self {
        let mut out = EnvVars::new();
        for (key, value) in iter {
            out.insert(key, value);
        }
        out
    }
}

/// How the server is authenticated (`McpAuth`).
#[derive(Debug, Clone, PartialEq)]
pub enum McpAuth {
    /// `none`: local stdio with no secret, or a public remote.
    None,
    /// `env`: stdio, `CHILD_ENV_VAR -> VAULT_KEY` injected into the child env.
    Env(EnvVars),
    /// `header`: http, a static token from the vault on a fixed header.
    Header {
        header: String,
        value_ref: String,
        prefix: Option<String>,
    },
    /// `oauth`: http, interactive OAuth 2.1 (PKCE + DCR), tokens in the vault.
    OAuth {
        token_ref: String,
        scopes: Option<Vec<String>>,
    },
}

/// One declared MCP server (`McpServerEntry`).
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerEntry {
    pub transport: McpTransport,
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub url: Option<String>,
    pub auth: McpAuth,
    pub note: Option<String>,
}

/// The whole registry file (`McpRegistry`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpRegistry {
    pub mcp_servers: BTreeMap<String, McpServerEntry>,
}

/// Secrets resolved for one entry: the stdio env map, the http header value,
/// and the vault keys that were referenced but missing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedSecrets {
    pub env: BTreeMap<String, String>,
    pub header_value: Option<String>,
    pub missing: Vec<String>,
}

/// The vault surface `resolve_server_secrets` needs (`Pick<Vault, "get">`).
/// A missing row is `None`; a row that will not decrypt counts as missing.
pub trait SecretLookup {
    fn get(&self, name: &str) -> Option<String>;
}

/// Path to a persona's registry file given its dir.
pub fn registry_path(persona_dir: &Path) -> PathBuf {
    persona_dir.join(MCP_REGISTRY_FILE)
}

/// Read + parse a persona's registry. A missing file is a valid empty
/// registry; a malformed file is a loud error (silent data loss on write-back
/// would be worse).
pub fn load_registry(persona_dir: &Path) -> Result<McpRegistry, String> {
    let path = registry_path(persona_dir);
    match std::fs::read_to_string(&path) {
        Ok(raw) => parse_registry(&raw),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(McpRegistry::default()),
        Err(err) => Err(err.to_string()),
    }
}

/// Parse + validate registry JSON. Exported for testing.
pub fn parse_registry(raw: &str) -> Result<McpRegistry, String> {
    let trimmed = crate::js::trim(raw);
    if trimmed.is_empty() {
        return Ok(McpRegistry::default());
    }
    let parsed: Value = crate::js_json::json_parse(trimmed)
        .map_err(|err| format!("mcp.json is not valid JSON: {err}"))?;
    let Some(obj) = parsed.as_object() else {
        return Err("mcp.json must be a JSON object with an mcpServers map".to_string());
    };
    let Some(servers) = obj.get("mcpServers") else {
        return Ok(McpRegistry::default());
    };
    let Some(map) = servers.as_object() else {
        return Err("mcp.json: mcpServers must be an object keyed by server id".to_string());
    };
    // serde_json's default `Value` sorts object members; the env key order is
    // read from the document separately so `auth.env` keeps declaration order.
    let env_order: EnvKeyOrder = serde_json::from_str(trimmed).unwrap_or_default();
    let mut out = BTreeMap::new();
    for (id, entry) in map {
        let keys = env_order.0.get(id).map(Vec::as_slice).unwrap_or(&[]);
        out.insert(id.clone(), validate_entry_ordered(id, entry, keys)?);
    }
    Ok(McpRegistry { mcp_servers: out })
}

/// Declaration order of `mcpServers.<id>.auth.env` keys, read from the raw
/// document (JSON.parse keeps member order; serde_json's `Value` does not).
#[derive(Default)]
struct EnvKeyOrder(BTreeMap<String, Vec<String>>);

impl<'de> Deserialize<'de> for EnvKeyOrder {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct DocVisitor;
        impl<'de> Visitor<'de> for DocVisitor {
            type Value = EnvKeyOrder;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<EnvKeyOrder, A::Error> {
                let mut out = EnvKeyOrder::default();
                while let Some(key) = m.next_key::<String>()? {
                    if key == "mcpServers" {
                        out.0 = m.next_value::<ServersOrder>()?.0;
                    } else {
                        m.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(out)
            }
        }
        d.deserialize_map(DocVisitor)
    }
}

struct ServersOrder(BTreeMap<String, Vec<String>>);

impl<'de> Deserialize<'de> for ServersOrder {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = ServersOrder;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an mcpServers map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<ServersOrder, A::Error> {
                let mut out = BTreeMap::new();
                while let Some(id) = m.next_key::<String>()? {
                    let entry = m.next_value::<EntryOrder>()?;
                    if let Some(keys) = entry.env {
                        out.insert(id, keys);
                    } else {
                        out.remove(&id);
                    }
                }
                Ok(ServersOrder(out))
            }
        }
        d.deserialize_map(V)
    }
}

/// `auth.env` key order for one entry; `None` when the entry declares no
/// env auth object (or the shape is wrong — validation reports that).
#[derive(Default)]
struct EntryOrder {
    env: Option<Vec<String>>,
}

impl<'de> Deserialize<'de> for EntryOrder {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = EntryOrder;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a server entry object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<EntryOrder, A::Error> {
                let mut env = None;
                while let Some(key) = m.next_key::<String>()? {
                    if key == "auth" {
                        env = m.next_value::<AuthOrder>()?.env;
                    } else {
                        m.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(EntryOrder { env })
            }
        }
        d.deserialize_map(V)
    }
}

struct AuthOrder {
    env: Option<Vec<String>>,
}

impl<'de> Deserialize<'de> for AuthOrder {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = AuthOrder;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an auth object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<AuthOrder, A::Error> {
                let mut env = None;
                while let Some(key) = m.next_key::<String>()? {
                    if key == "env" {
                        env = Some(m.next_value::<EnvKeys>()?.0);
                    } else {
                        m.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(AuthOrder { env })
            }
        }
        d.deserialize_map(V)
    }
}

struct EnvKeys(Vec<String>);

impl<'de> Deserialize<'de> for EnvKeys {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = EnvKeys;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an env map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<EnvKeys, A::Error> {
                let mut keys: Vec<String> = Vec::new();
                while let Some(key) = m.next_key::<String>()? {
                    m.next_value::<IgnoredAny>()?;
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                }
                Ok(EnvKeys(keys))
            }
        }
        d.deserialize_map(V)
    }
}

/// Server-id grammar: lowercase, digits, dash/underscore, starts alphanumeric.
pub fn is_valid_server_id(id: &str) -> bool {
    let mut chars = id.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Validate one entry, with a precise message on anything malformed.
pub fn validate_entry(id: &str, entry: &Value) -> Result<McpServerEntry, String> {
    validate_entry_ordered(id, entry, &[])
}

/// `validate_entry` for a document read from disk, whose `auth.env` key
/// declaration order is passed in (empty means "no order known": keys sort).
fn validate_entry_ordered(
    id: &str,
    entry: &Value,
    env_keys: &[String],
) -> Result<McpServerEntry, String> {
    if !is_valid_server_id(id) {
        return Err(format!(
            "invalid server id '{id}': use lowercase letters, digits, '-' or '_' (starts alphanumeric)"
        ));
    }
    let Some(e) = entry.as_object() else {
        return Err(format!("server '{id}': entry must be an object"));
    };
    let transport = match e.get("transport").and_then(Value::as_str) {
        Some("stdio") => McpTransport::Stdio,
        Some("http") => McpTransport::Http,
        _ => {
            return Err(format!(
                "server '{id}': transport must be \"stdio\" or \"http\""
            ))
        }
    };
    let mut out = McpServerEntry {
        transport,
        command: None,
        args: None,
        url: None,
        auth: McpAuth::None,
        note: None,
    };
    match transport {
        McpTransport::Stdio => {
            let command = e.get("command").and_then(Value::as_str);
            if command.map(|c| c.trim().is_empty()).unwrap_or(true) {
                return Err(format!(
                    "server '{id}': stdio transport needs a non-empty command"
                ));
            }
            out.command = command.map(str::to_string);
            if let Some(args) = e.get("args") {
                if args.is_null() {
                    // `undefined` is not `null` in TS: only a missing key is skipped.
                    return Err(format!("server '{id}': args must be an array of strings"));
                }
                let arr = args
                    .as_array()
                    .filter(|a| a.iter().all(Value::is_string))
                    .ok_or_else(|| format!("server '{id}': args must be an array of strings"))?;
                out.args = Some(
                    arr.iter()
                        .map(|v| v.as_str().unwrap_or_default().to_string())
                        .collect(),
                );
            }
        }
        McpTransport::Http => {
            let url = e.get("url").and_then(Value::as_str);
            if !url.map(is_http_url).unwrap_or(false) {
                return Err(format!(
                    "server '{id}': http transport needs a valid http(s) url"
                ));
            }
            out.url = url.map(str::to_string);
        }
    }
    out.auth = validate_auth(id, transport, e.get("auth"), env_keys)?;
    if let Some(note) = e.get("note") {
        let Some(text) = note.as_str() else {
            return Err(format!("server '{id}': note must be a string"));
        };
        out.note = Some(text.to_string());
    }
    Ok(out)
}

fn validate_auth(
    id: &str,
    transport: McpTransport,
    auth: Option<&Value>,
    env_keys: &[String],
) -> Result<McpAuth, String> {
    let Some(auth) = auth.filter(|v| !v.is_null()) else {
        return Ok(McpAuth::None);
    };
    let Some(a) = auth.as_object() else {
        return Err(format!("server '{id}': auth must be an object"));
    };
    let kind = match a.get("type") {
        None => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(other) => return Err(unknown_auth_type(id, Some(other))),
    };
    match kind {
        None | Some("none") => Ok(McpAuth::None),
        Some("env") => {
            if transport != McpTransport::Stdio {
                return Err(format!(
                    "server '{id}': env auth is only valid for stdio transport"
                ));
            }
            let Some(env) = a.get("env").and_then(Value::as_object) else {
                return Err(format!(
                    "server '{id}': env auth needs an {{ ENV_VAR: VAULT_KEY }} map"
                ));
            };
            // `Object.entries(auth.env)` order: declaration order when the
            // document was parsed, then any key without a recorded position.
            let mut vars = EnvVars::new();
            for k in env_keys {
                let Some(v) = env.get(k) else { continue };
                let Some(text) = v.as_str() else {
                    return Err(format!("server '{id}': env.{k} must be a vault key string"));
                };
                vars.insert(k.clone(), text.to_string());
            }
            for (k, v) in env {
                if env_keys.iter().any(|seen| seen == k) {
                    continue;
                }
                let Some(text) = v.as_str() else {
                    return Err(format!("server '{id}': env.{k} must be a vault key string"));
                };
                vars.insert(k.clone(), text.to_string());
            }
            Ok(McpAuth::Env(vars))
        }
        Some("header") => {
            if transport != McpTransport::Http {
                return Err(format!(
                    "server '{id}': header auth is only valid for http transport"
                ));
            }
            let header = a
                .get("header")
                .and_then(Value::as_str)
                .filter(|h| !h.trim().is_empty())
                .ok_or_else(|| format!("server '{id}': header auth needs a header name"))?;
            let value_ref = a
                .get("valueRef")
                .and_then(Value::as_str)
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| {
                    format!("server '{id}': header auth needs a valueRef (vault key)")
                })?;
            let mut prefix = None;
            if let Some(p) = a.get("prefix") {
                let Some(text) = p.as_str() else {
                    return Err(format!("server '{id}': header prefix must be a string"));
                };
                prefix = Some(text.to_string());
            }
            Ok(McpAuth::Header {
                header: header.to_string(),
                value_ref: value_ref.to_string(),
                prefix,
            })
        }
        Some("oauth") => {
            if transport != McpTransport::Http {
                return Err(format!(
                    "server '{id}': oauth auth is only valid for http transport"
                ));
            }
            let token_ref = a
                .get("tokenRef")
                .and_then(Value::as_str)
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| {
                    format!("server '{id}': oauth auth needs a tokenRef (vault key stem)")
                })?;
            let mut scopes = None;
            if let Some(s) = a.get("scopes") {
                let arr = s
                    .as_array()
                    .filter(|a| a.iter().all(Value::is_string))
                    .ok_or_else(|| {
                        format!("server '{id}': oauth scopes must be an array of strings")
                    })?;
                scopes = Some(
                    arr.iter()
                        .map(|v| v.as_str().unwrap_or_default().to_string())
                        .collect(),
                );
            }
            Ok(McpAuth::OAuth {
                token_ref: token_ref.to_string(),
                scopes,
            })
        }
        Some(other) => Err(unknown_auth_type(
            id,
            Some(&Value::String(other.to_string())),
        )),
    }
}

fn unknown_auth_type(id: &str, value: Option<&Value>) -> String {
    let shown = match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => "null".to_string(),
        Some(other) => other.to_string(),
        None => "undefined".to_string(),
    };
    format!("server '{id}': unknown auth type '{shown}' — supported: env, header, oauth, none")
}

impl McpServerEntry {
    /// The typed entry as a JSON object, for re-validating a constructed
    /// entry (the TS `upsertServer` calls `validateEntry` on the object).
    pub fn to_value(&self) -> Value {
        let mut obj = Map::new();
        match self.transport {
            McpTransport::Stdio => {
                obj.insert("transport".into(), Value::String("stdio".into()));
                if let Some(c) = &self.command {
                    obj.insert("command".into(), Value::String(c.clone()));
                }
                if let Some(args) = &self.args {
                    obj.insert(
                        "args".into(),
                        Value::Array(args.iter().cloned().map(Value::String).collect()),
                    );
                }
            }
            McpTransport::Http => {
                obj.insert("transport".into(), Value::String("http".into()));
                if let Some(u) = &self.url {
                    obj.insert("url".into(), Value::String(u.clone()));
                }
            }
        }
        let mut auth = Map::new();
        match &self.auth {
            McpAuth::None => {
                auth.insert("type".into(), Value::String("none".into()));
            }
            McpAuth::Env(env) => {
                auth.insert("type".into(), Value::String("env".into()));
                auth.insert(
                    "env".into(),
                    Value::Object(
                        env.iter()
                            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                            .collect(),
                    ),
                );
            }
            McpAuth::Header {
                header,
                value_ref,
                prefix,
            } => {
                auth.insert("type".into(), Value::String("header".into()));
                auth.insert("header".into(), Value::String(header.clone()));
                auth.insert("valueRef".into(), Value::String(value_ref.clone()));
                if let Some(p) = prefix {
                    auth.insert("prefix".into(), Value::String(p.clone()));
                }
            }
            McpAuth::OAuth { token_ref, scopes } => {
                auth.insert("type".into(), Value::String("oauth".into()));
                auth.insert("tokenRef".into(), Value::String(token_ref.clone()));
                if let Some(s) = scopes {
                    auth.insert(
                        "scopes".into(),
                        Value::Array(s.iter().cloned().map(Value::String).collect()),
                    );
                }
            }
        }
        obj.insert("auth".into(), Value::Object(auth));
        if let Some(note) = &self.note {
            obj.insert("note".into(), Value::String(note.clone()));
        }
        Value::Object(obj)
    }
}

impl McpRegistry {
    /// The registry as a JSON value in TS field order.
    pub fn to_value(&self) -> Value {
        let mut servers = Map::new();
        for (id, entry) in &self.mcp_servers {
            servers.insert(id.clone(), entry.to_value());
        }
        let mut root = Map::new();
        root.insert("mcpServers".into(), Value::Object(servers));
        Value::Object(root)
    }
}

/// Write the registry back: pretty-printed, trailing newline, dir created on
/// demand. Hand-rendered so the key order matches `JSON.stringify(…, null, 2)`.
pub fn save_registry(persona_dir: &Path, registry: &McpRegistry) -> Result<(), String> {
    let path = registry_path(persona_dir);
    crate::test_guard::assert_test_writable(&path.to_string_lossy(), "mcp registry")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, render_registry(registry)).map_err(|e| e.to_string())
}

/// `JSON.stringify(registry, null, 2) + "\n"` in the TS field order.
pub fn render_registry(registry: &McpRegistry) -> String {
    if registry.mcp_servers.is_empty() {
        return "{\n  \"mcpServers\": {}\n}\n".to_string();
    }
    let mut out = String::from("{\n  \"mcpServers\": {\n");
    let ids: Vec<&String> = registry.mcp_servers.keys().collect();
    for (i, id) in ids.iter().enumerate() {
        let entry = &registry.mcp_servers[*id];
        out.push_str("    ");
        out.push_str(&quote(id));
        out.push_str(": {\n");
        let lines = entry_lines(entry, 6);
        let total = lines.len();
        for (j, line) in lines.into_iter().enumerate() {
            out.push_str("      ");
            out.push_str(&line);
            if j + 1 < total {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("    }");
        if i + 1 < ids.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("  }\n}\n");
    out
}

/// `JSON.stringify({ [id]: entry }, null, 2) + "\n"` — the `mcp add --dry-run`
/// document: one server entry at the top level in TS field order.
pub fn render_entry_document(id: &str, entry: &McpServerEntry) -> String {
    let lines = entry_lines(entry, 4);
    let total = lines.len();
    let mut out = String::from("{\n  ");
    out.push_str(&quote(id));
    out.push_str(": {\n");
    for (j, line) in lines.into_iter().enumerate() {
        out.push_str("    ");
        out.push_str(&line);
        if j + 1 < total {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("  }\n}\n");
    out
}

/// One entry's own member lines (`transport`, `command`/`args` | `url`,
/// `auth`, `note`) where `col` is the column the entry's keys sit in.
fn entry_lines(entry: &McpServerEntry, col: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    match entry.transport {
        McpTransport::Stdio => {
            lines.push("\"transport\": \"stdio\"".to_string());
            if let Some(c) = &entry.command {
                lines.push(format!("\"command\": {}", quote(c)));
            }
            if let Some(args) = &entry.args {
                lines.push(format!("\"args\": {}", render_array(args, col)));
            }
        }
        McpTransport::Http => {
            lines.push("\"transport\": \"http\"".to_string());
            if let Some(u) = &entry.url {
                lines.push(format!("\"url\": {}", quote(u)));
            }
        }
    }
    lines.push(format!("\"auth\": {}", render_auth(&entry.auth, col)));
    if let Some(note) = &entry.note {
        lines.push(format!("\"note\": {}", quote(note)));
    }
    lines
}

fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// A string array at `indent` (the column the value starts in): `[]` when
/// empty, otherwise one item per line with the bracket at `indent - 1`.
fn render_array(items: &[String], indent: usize) -> String {
    if items.is_empty() {
        return "[]".to_string();
    }
    let pad = " ".repeat(indent + 2);
    let inner: Vec<String> = items.iter().map(|s| format!("{pad}{}", quote(s))).collect();
    format!("[\n{}\n{}]", inner.join(",\n"), " ".repeat(indent))
}

/// The auth object. `indent` is the column of the `"auth"` key; JSON.stringify
/// puts a nested object's members two spaces deeper.
fn render_auth(auth: &McpAuth, indent: usize) -> String {
    let pad = " ".repeat(indent + 2);
    let close = " ".repeat(indent);
    let mut fields: Vec<String> = Vec::new();
    match auth {
        McpAuth::None => fields.push("\"type\": \"none\"".into()),
        McpAuth::Env(env) => {
            fields.push("\"type\": \"env\"".into());
            if env.is_empty() {
                fields.push("\"env\": {}".into());
            } else {
                let entries: Vec<String> = env
                    .iter()
                    .map(|(k, v)| format!("{}{}: {}", " ".repeat(indent + 4), quote(k), quote(v)))
                    .collect();
                fields.push(format!(
                    "\"env\": {{\n{}\n{}}}",
                    entries.join(",\n"),
                    " ".repeat(indent + 2)
                ));
            }
        }
        McpAuth::Header {
            header,
            value_ref,
            prefix,
        } => {
            fields.push("\"type\": \"header\"".into());
            fields.push(format!("\"header\": {}", quote(header)));
            fields.push(format!("\"valueRef\": {}", quote(value_ref)));
            if let Some(p) = prefix {
                fields.push(format!("\"prefix\": {}", quote(p)));
            }
        }
        McpAuth::OAuth { token_ref, scopes } => {
            fields.push("\"type\": \"oauth\"".into());
            fields.push(format!("\"tokenRef\": {}", quote(token_ref)));
            if let Some(s) = scopes {
                fields.push(format!("\"scopes\": {}", render_array(s, indent + 2)));
            }
        }
    }
    format!(
        "{{\n{}{}\n{close}}}",
        pad,
        fields.join(&format!(",\n{pad}"))
    )
}

/// Add or replace a server. Validates the entry before mutating. Returns the
/// new registry.
pub fn upsert_server(
    registry: &McpRegistry,
    id: &str,
    entry: &McpServerEntry,
) -> Result<McpRegistry, String> {
    let validated = validate_entry(id, &entry.to_value())?;
    let mut next = registry.clone();
    next.mcp_servers.insert(id.to_string(), validated);
    Ok(next)
}

/// Remove a server. Returns `(registry, removed)` so callers can report a
/// no-op distinctly.
pub fn remove_server(registry: &McpRegistry, id: &str) -> (McpRegistry, bool) {
    if !registry.mcp_servers.contains_key(id) {
        return (registry.clone(), false);
    }
    let mut next = registry.clone();
    next.mcp_servers.remove(id);
    (next, true)
}

/// All vault keys an entry references, so `remove` can offer to clean up
/// secrets. Mirrors the OAuth row layout in `authProvider.ts`.
pub fn referenced_vault_keys(entry: &McpServerEntry) -> Vec<String> {
    match &entry.auth {
        McpAuth::Env(env) => env.values().cloned().collect(),
        McpAuth::Header { value_ref, .. } => vec![value_ref.clone()],
        McpAuth::OAuth { token_ref, .. } => vec![
            token_ref.clone(),
            format!("{token_ref}__CLIENT"),
            format!("{token_ref}__CLIENT_STATIC"),
            format!("{token_ref}__VERIFIER"),
            format!("{token_ref}__DISCOVERY"),
        ],
        McpAuth::None => Vec::new(),
    }
}

/// Resolve an entry's secret references against a vault into concrete values,
/// WITHOUT ever putting the values into the registry. `missing` lists every
/// referenced vault key that was absent.
pub fn resolve_server_secrets(entry: &McpServerEntry, vault: &dyn SecretLookup) -> ResolvedSecrets {
    let mut out = ResolvedSecrets::default();
    match &entry.auth {
        McpAuth::Env(map) => {
            for (child_var, vault_key) in map.iter() {
                match vault.get(vault_key) {
                    Some(v) => {
                        out.env.insert(child_var.clone(), v);
                    }
                    None => out.missing.push(vault_key.clone()),
                }
            }
        }
        McpAuth::Header {
            value_ref, prefix, ..
        } => match vault.get(value_ref) {
            Some(v) => {
                out.header_value = Some(format!("{}{}", prefix.as_deref().unwrap_or(""), v));
            }
            None => out.missing.push(value_ref.clone()),
        },
        _ => {}
    }
    out
}

/// `isHttpUrl`: `new URL(s)` with an http/https protocol. WHATWG trims
/// leading/trailing C0 controls and spaces, drops embedded tabs/newlines,
/// then (special schemes) ignores any number of `/` or `\` before the host.
fn is_http_url(s: &str) -> bool {
    let trimmed = s.trim_matches(|c: char| c <= ' ');
    if trimmed.is_empty() {
        return false;
    }
    let cleaned: String = trimmed
        .chars()
        .filter(|c| *c != '\t' && *c != '\n' && *c != '\r')
        .collect();
    let Some(colon) = cleaned.find(':') else {
        return false;
    };
    let scheme = &cleaned[..colon];
    if scheme.is_empty()
        || !scheme.chars().enumerate().all(|(i, c)| {
            if i == 0 {
                c.is_ascii_alphabetic()
            } else {
                c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.'
            }
        })
    {
        return false;
    }
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let mut rest = &cleaned[colon + 1..];
    // Special authority ignore slashes.
    rest = rest.trim_start_matches(['/', '\\']);
    let authority_end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return false;
    }
    // Userinfo: everything up to the last '@' is dropped.
    let hostport = match authority.rfind('@') {
        Some(i) => &authority[i + 1..],
        None => authority,
    };
    if hostport.is_empty() {
        return false;
    }
    // Host: bracketed IPv6, else hostname + optional :port.
    let (host, port, ipv6) = if let Some(rest) = hostport.strip_prefix('[') {
        match rest.find(']') {
            Some(end) => {
                let host = &rest[..end];
                if host.is_empty() {
                    return false;
                }
                let after = &rest[end + 1..];
                match after.strip_prefix(':') {
                    Some(p) => (host, Some(p), true),
                    None if after.is_empty() => (host, None, true),
                    None => return false,
                }
            }
            None => return false,
        }
    } else {
        match hostport.rfind(':') {
            Some(i) => (&hostport[..i], Some(&hostport[i + 1..]), false),
            None => (hostport, None, false),
        }
    };
    if host.is_empty() {
        return false;
    }
    // Forbidden host code points (WHATWG): C0 controls, space, and these.
    // A bracketed IPv6 literal is hex digits, dots and colons.
    let bad = if ipv6 {
        host.chars()
            .any(|c| !(c.is_ascii_hexdigit() || c == ':' || c == '.'))
    } else {
        host.chars().any(|c| {
            c <= ' '
                || matches!(
                    c,
                    '#' | '%' | '/' | ':' | '<' | '>' | '?' | '@' | '[' | '\\' | ']' | '^' | '|'
                )
        })
    };
    if bad {
        return false;
    }
    if let Some(port) = port {
        if !port.is_empty() {
            if !port.chars().all(|c| c.is_ascii_digit()) {
                return false;
            }
            match port.parse::<u32>() {
                Ok(n) if n <= 65_535 => {}
                _ => return false,
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn json(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn server_id_grammar_matches_ts() {
        assert!(is_valid_server_id("github"));
        assert!(is_valid_server_id("my-server_2"));
        assert!(!is_valid_server_id("GitHub"));
        assert!(!is_valid_server_id("-x"));
        assert!(!is_valid_server_id("_x"));
        assert!(!is_valid_server_id(""));
        assert!(!is_valid_server_id("a.b"));
    }

    #[test]
    fn missing_file_loads_empty_and_blank_parses_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_registry(dir.path()).unwrap(), McpRegistry::default());
        assert_eq!(parse_registry("  \n").unwrap(), McpRegistry::default());
        assert_eq!(parse_registry("{}").unwrap(), McpRegistry::default());
        assert_eq!(
            parse_registry("{\"mcpServers\": {}}").unwrap(),
            McpRegistry::default()
        );
    }

    #[test]
    fn env_auth_keeps_declaration_order_from_the_document() {
        // TS `Object.values(auth.env)` order: the file order, not key-sorted.
        let reg = parse_registry(
            r#"{"mcpServers":{"gh":{"transport":"stdio","command":"npx","auth":{"type":"env","env":{"TOK":"ENV_TOK","OTHER":"OTHER_TOK"}}}}}"#,
        )
        .unwrap();
        let entry = &reg.mcp_servers["gh"];
        assert_eq!(
            referenced_vault_keys(entry),
            vec!["ENV_TOK".to_string(), "OTHER_TOK".to_string()]
        );
        let McpAuth::Env(env) = &entry.auth else {
            panic!()
        };
        assert_eq!(
            env.values().cloned().collect::<Vec<_>>(),
            vec!["ENV_TOK".to_string(), "OTHER_TOK".to_string()]
        );
        let rendered = render_registry(&reg);
        let tok = rendered.find("\"TOK\"").unwrap();
        let other = rendered.find("\"OTHER\"").unwrap();
        assert!(tok < other, "{rendered}");
        // missing keys come back in declaration order too
        let resolved = resolve_server_secrets(entry, &vault(&[("OTHER_TOK", "x")]));
        assert_eq!(resolved.missing, vec!["ENV_TOK".to_string()]);
    }

    #[test]
    fn env_duplicate_keys_keep_first_position_and_last_value() {
        let reg = parse_registry(
            r#"{"mcpServers":{"gh":{"transport":"stdio","command":"npx","auth":{"type":"env","env":{"A":"ONE","B":"TWO","A":"THREE"}}}}}"#,
        )
        .unwrap();
        let McpAuth::Env(env) = &reg.mcp_servers["gh"].auth else {
            panic!()
        };
        let pairs: Vec<(String, String)> = env.iter().cloned().collect();
        assert_eq!(
            pairs,
            vec![
                ("A".to_string(), "THREE".to_string()),
                ("B".to_string(), "TWO".to_string())
            ]
        );
    }

    #[test]
    fn malformed_json_reports_bun_parse_error_wording() {
        assert_eq!(
            parse_registry("{").unwrap_err(),
            "mcp.json is not valid JSON: JSON Parse error: Expected '}'"
        );
        assert_eq!(
            parse_registry("not json").unwrap_err(),
            "mcp.json is not valid JSON: JSON Parse error: Unexpected identifier \"not\""
        );
        // JS trim drops a leading BOM, as String.prototype.trim does
        assert_eq!(
            parse_registry("\u{feff}{}").unwrap(),
            McpRegistry::default()
        );
    }

    #[test]
    fn malformed_files_report_precise_errors() {
        assert!(parse_registry("{")
            .unwrap_err()
            .starts_with("mcp.json is not valid JSON:"));
        assert_eq!(
            parse_registry("[]").unwrap_err(),
            "mcp.json must be a JSON object with an mcpServers map"
        );
        assert_eq!(
            parse_registry("{\"mcpServers\": []}").unwrap_err(),
            "mcp.json: mcpServers must be an object keyed by server id"
        );
    }

    #[test]
    fn stdio_entry_validates_command_and_args() {
        let e = validate_entry(
            "local",
            &json(r#"{"transport":"stdio","command":"npx","args":["-y","pkg"]}"#),
        )
        .unwrap();
        assert_eq!(e.transport, McpTransport::Stdio);
        assert_eq!(e.command.as_deref(), Some("npx"));
        assert_eq!(e.args.unwrap(), vec!["-y".to_string(), "pkg".to_string()]);
        assert_eq!(e.auth, McpAuth::None);

        let blank =
            validate_entry("local", &json(r#"{"transport":"stdio","command":"  "}"#)).unwrap_err();
        assert_eq!(
            blank,
            "server 'local': stdio transport needs a non-empty command"
        );
        let no_cmd = validate_entry("local", &json(r#"{"transport":"stdio"}"#)).unwrap_err();
        assert_eq!(
            no_cmd,
            "server 'local': stdio transport needs a non-empty command"
        );
        let bad_args = validate_entry(
            "local",
            &json(r#"{"transport":"stdio","command":"npx","args":["a",1]}"#),
        )
        .unwrap_err();
        assert_eq!(bad_args, "server 'local': args must be an array of strings");
    }

    #[test]
    fn http_entry_needs_a_valid_url() {
        let e = validate_entry(
            "remote",
            &json(r#"{"transport":"http","url":"https://x.test/mcp"}"#),
        )
        .unwrap();
        assert_eq!(e.transport, McpTransport::Http);
        assert_eq!(e.url.as_deref(), Some("https://x.test/mcp"));
        for bad in [
            "ftp://x.test",
            "notaurl",
            "http://",
            "https://exa mple.test",
        ] {
            let err = validate_entry(
                "remote",
                &json(&format!(r#"{{"transport":"http","url":"{bad}"}}"#)),
            )
            .unwrap_err();
            assert_eq!(
                err, "server 'remote': http transport needs a valid http(s) url",
                "{bad}"
            );
        }
    }

    #[test]
    fn unknown_transport_and_non_object_entries_fail() {
        assert_eq!(
            validate_entry("x", &json(r#"{"transport":"grpc"}"#)).unwrap_err(),
            "server 'x': transport must be \"stdio\" or \"http\""
        );
        assert_eq!(
            validate_entry("x", &json(r#""nope""#)).unwrap_err(),
            "server 'x': entry must be an object"
        );
        assert_eq!(
            validate_entry("Bad", &json(r#"{"transport":"stdio","command":"x"}"#)).unwrap_err(),
            "invalid server id 'Bad': use lowercase letters, digits, '-' or '_' (starts alphanumeric)"
        );
    }

    #[test]
    fn auth_shapes_are_validated_per_transport() {
        // env on stdio
        let e = validate_entry(
            "gh",
            &json(r#"{"transport":"stdio","command":"npx","auth":{"type":"env","env":{"GITHUB_TOKEN":"GITHUB_TOKEN"}}}"#),
        )
        .unwrap();
        let McpAuth::Env(env) = &e.auth else { panic!() };
        assert_eq!(env.get("GITHUB_TOKEN").unwrap(), "GITHUB_TOKEN");
        // env on http is refused
        assert_eq!(
            validate_entry(
                "gh",
                &json(
                    r#"{"transport":"http","url":"https://x.test","auth":{"type":"env","env":{}}}"#
                )
            )
            .unwrap_err(),
            "server 'gh': env auth is only valid for stdio transport"
        );
        // env value must be a string
        assert_eq!(
            validate_entry(
                "gh",
                &json(
                    r#"{"transport":"stdio","command":"npx","auth":{"type":"env","env":{"K":1}}}"#
                )
            )
            .unwrap_err(),
            "server 'gh': env.K must be a vault key string"
        );
        // header on http
        let e = validate_entry(
            "gh",
            &json(r#"{"transport":"http","url":"https://x.test","auth":{"type":"header","header":"Authorization","valueRef":"GH","prefix":"Bearer "}}"#),
        )
        .unwrap();
        assert_eq!(
            e.auth,
            McpAuth::Header {
                header: "Authorization".into(),
                value_ref: "GH".into(),
                prefix: Some("Bearer ".into()),
            }
        );
        // header on stdio refused; header name and valueRef required
        assert_eq!(
            validate_entry(
                "gh",
                &json(r#"{"transport":"stdio","command":"npx","auth":{"type":"header","header":"H","valueRef":"V"}}"#)
            )
            .unwrap_err(),
            "server 'gh': header auth is only valid for http transport"
        );
        assert_eq!(
            validate_entry(
                "gh",
                &json(r#"{"transport":"http","url":"https://x.test","auth":{"type":"header","header":"","valueRef":"V"}}"#)
            )
            .unwrap_err(),
            "server 'gh': header auth needs a header name"
        );
        assert_eq!(
            validate_entry(
                "gh",
                &json(r#"{"transport":"http","url":"https://x.test","auth":{"type":"header","header":"H","valueRef":" "}}"#)
            )
            .unwrap_err(),
            "server 'gh': header auth needs a valueRef (vault key)"
        );
        assert_eq!(
            validate_entry(
                "gh",
                &json(r#"{"transport":"http","url":"https://x.test","auth":{"type":"header","header":"H","valueRef":"V","prefix":1}}"#)
            )
            .unwrap_err(),
            "server 'gh': header prefix must be a string"
        );
        // oauth on http with scopes
        let e = validate_entry(
            "g",
            &json(r#"{"transport":"http","url":"https://x.test","auth":{"type":"oauth","tokenRef":"GOOGLE","scopes":["a","b"]}}"#),
        )
        .unwrap();
        assert_eq!(
            e.auth,
            McpAuth::OAuth {
                token_ref: "GOOGLE".into(),
                scopes: Some(vec!["a".into(), "b".into()]),
            }
        );
        assert_eq!(
            validate_entry(
                "g",
                &json(r#"{"transport":"http","url":"https://x.test","auth":{"type":"oauth"}}"#)
            )
            .unwrap_err(),
            "server 'g': oauth auth needs a tokenRef (vault key stem)"
        );
        assert_eq!(
            validate_entry(
                "g",
                &json(r#"{"transport":"http","url":"https://x.test","auth":{"type":"oauth","tokenRef":"T","scopes":"x"}}"#)
            )
            .unwrap_err(),
            "server 'g': oauth scopes must be an array of strings"
        );
        // unknown auth type, and an absent/null type is none
        assert_eq!(
            validate_entry(
                "g",
                &json(r#"{"transport":"http","url":"https://x.test","auth":{"type":"mtls"}}"#)
            )
            .unwrap_err(),
            "server 'g': unknown auth type 'mtls' — supported: env, header, oauth, none"
        );
        let e = validate_entry(
            "g",
            &json(r#"{"transport":"http","url":"https://x.test","auth":null}"#),
        )
        .unwrap();
        assert_eq!(e.auth, McpAuth::None);
        let e =
            validate_entry("g", &json(r#"{"transport":"http","url":"https://x.test"}"#)).unwrap();
        assert_eq!(e.auth, McpAuth::None);
    }

    #[test]
    fn note_must_be_a_string() {
        assert_eq!(
            validate_entry(
                "g",
                &json(r#"{"transport":"http","url":"https://x.test","note":5}"#)
            )
            .unwrap_err(),
            "server 'g': note must be a string"
        );
        let e = validate_entry(
            "g",
            &json(r#"{"transport":"http","url":"https://x.test","note":"learn more"}"#),
        )
        .unwrap();
        assert_eq!(e.note.as_deref(), Some("learn more"));
    }

    #[test]
    fn upsert_validates_and_replaces() {
        let base =
            parse_registry(r#"{"mcpServers":{"gh":{"transport":"http","url":"https://a.test"}}}"#)
                .unwrap();
        let entry = validate_entry(
            "local",
            &json(r#"{"transport":"stdio","command":"npx","args":["-y","pkg"]}"#),
        )
        .unwrap();
        let next = upsert_server(&base, "local", &entry).unwrap();
        assert!(next.mcp_servers.contains_key("gh"));
        assert!(next.mcp_servers.contains_key("local"));
        // replacing gh keeps its id, takes the new entry
        let replaced = upsert_server(&base, "gh", &entry).unwrap();
        assert_eq!(replaced.mcp_servers.len(), 1);
        assert_eq!(replaced.mcp_servers["gh"].transport, McpTransport::Stdio);
        // an invalid entry (blank command) is refused before mutating
        let bad = McpServerEntry {
            transport: McpTransport::Stdio,
            command: Some(" ".into()),
            args: None,
            url: None,
            auth: McpAuth::None,
            note: None,
        };
        assert_eq!(
            upsert_server(&base, "local", &bad).unwrap_err(),
            "server 'local': stdio transport needs a non-empty command"
        );
        assert!(!base.mcp_servers.contains_key("local"));
    }

    #[test]
    fn remove_reports_whether_it_did_anything() {
        let base =
            parse_registry(r#"{"mcpServers":{"gh":{"transport":"http","url":"https://a.test"}}}"#)
                .unwrap();
        let (next, removed) = remove_server(&base, "gh");
        assert!(removed);
        assert!(next.mcp_servers.is_empty());
        let (same, removed) = remove_server(&base, "nope");
        assert!(!removed);
        assert_eq!(same, base);
    }

    #[test]
    fn referenced_vault_keys_cover_every_auth_shape() {
        let env = validate_entry(
            "a",
            &json(r#"{"transport":"stdio","command":"x","auth":{"type":"env","env":{"B":"KEY_B","A":"KEY_A"}}}"#),
        )
        .unwrap();
        assert_eq!(
            referenced_vault_keys(&env),
            vec!["KEY_A".to_string(), "KEY_B".to_string()]
        );
        let header = validate_entry(
            "a",
            &json(r#"{"transport":"http","url":"https://x.test","auth":{"type":"header","header":"H","valueRef":"TOK"}}"#),
        )
        .unwrap();
        assert_eq!(referenced_vault_keys(&header), vec!["TOK".to_string()]);
        let oauth = validate_entry(
            "a",
            &json(r#"{"transport":"http","url":"https://x.test","auth":{"type":"oauth","tokenRef":"T"}}"#),
        )
        .unwrap();
        assert_eq!(
            referenced_vault_keys(&oauth),
            vec![
                "T".to_string(),
                "T__CLIENT".to_string(),
                "T__CLIENT_STATIC".to_string(),
                "T__VERIFIER".to_string(),
                "T__DISCOVERY".to_string(),
            ]
        );
        let none =
            validate_entry("a", &json(r#"{"transport":"http","url":"https://x.test"}"#)).unwrap();
        assert!(referenced_vault_keys(&none).is_empty());
    }

    #[test]
    fn resolve_secrets_reports_missing_keys() {
        let env = validate_entry(
            "a",
            &json(r#"{"transport":"stdio","command":"x","auth":{"type":"env","env":{"A":"PRESENT","B":"ABSENT"}}}"#),
        )
        .unwrap();
        let resolved = resolve_server_secrets(&env, &vault(&[("PRESENT", "s3cret")]));
        assert_eq!(resolved.env.get("A").unwrap(), "s3cret");
        assert!(!resolved.env.contains_key("B"));
        assert_eq!(resolved.missing, vec!["ABSENT".to_string()]);
        assert_eq!(resolved.header_value, None);

        let header = validate_entry(
            "a",
            &json(r#"{"transport":"http","url":"https://x.test","auth":{"type":"header","header":"Authorization","valueRef":"TOK","prefix":"Bearer "}}"#),
        )
        .unwrap();
        let resolved = resolve_server_secrets(&header, &vault(&[("TOK", "abc")]));
        assert_eq!(resolved.header_value.as_deref(), Some("Bearer abc"));
        assert!(resolved.missing.is_empty());

        let resolved = resolve_server_secrets(&header, &vault(&[]));
        assert_eq!(resolved.header_value, None);
        assert_eq!(resolved.missing, vec!["TOK".to_string()]);

        // oauth resolves nothing here (the provider handles its rows)
        let oauth = validate_entry(
            "a",
            &json(r#"{"transport":"http","url":"https://x.test","auth":{"type":"oauth","tokenRef":"T"}}"#),
        )
        .unwrap();
        assert_eq!(
            resolve_server_secrets(&oauth, &vault(&[])),
            ResolvedSecrets::default()
        );
    }

    #[test]
    fn save_and_load_round_trip_pretty_json() {
        let dir = tempfile::tempdir().unwrap();
        let empty = McpRegistry::default();
        save_registry(dir.path(), &empty).unwrap();
        let text = std::fs::read_to_string(registry_path(dir.path())).unwrap();
        assert_eq!(text, "{\n  \"mcpServers\": {}\n}\n");
        assert_eq!(load_registry(dir.path()).unwrap(), empty);

        let reg = parse_registry(
            r#"{"mcpServers":{"local":{"transport":"stdio","command":"npx","args":["-y","pkg"],"auth":{"type":"env","env":{"K":"V"}},"note":"hi"},"gh":{"transport":"http","url":"https://x.test/mcp"}}}"#,
        )
        .unwrap();
        save_registry(dir.path(), &reg).unwrap();
        let text = std::fs::read_to_string(registry_path(dir.path())).unwrap();
        let expected = "{\n  \"mcpServers\": {\n    \"gh\": {\n      \"transport\": \"http\",\n      \"url\": \"https://x.test/mcp\",\n      \"auth\": {\n        \"type\": \"none\"\n      }\n    },\n    \"local\": {\n      \"transport\": \"stdio\",\n      \"command\": \"npx\",\n      \"args\": [\n        \"-y\",\n        \"pkg\"\n      ],\n      \"auth\": {\n        \"type\": \"env\",\n        \"env\": {\n          \"K\": \"V\"\n        }\n      },\n      \"note\": \"hi\"\n    }\n  }\n}\n";
        assert_eq!(text, expected);
        assert!(text.ends_with('\n'));
        assert_eq!(load_registry(dir.path()).unwrap(), reg);
        // and the parsed JSON equals the typed value's JSON
        assert_eq!(json(&text), reg.to_value());
    }

    #[test]
    fn save_creates_missing_persona_dir() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b");
        let reg = McpRegistry::default();
        save_registry(&nested, &reg).unwrap();
        assert!(nested.join("mcp.json").exists());
    }

    #[test]
    fn render_auth_handles_headers_oauth_and_empty_collections() {
        let header = McpServerEntry {
            transport: McpTransport::Http,
            command: None,
            args: None,
            url: Some("https://x.test".into()),
            auth: McpAuth::Header {
                header: "Authorization".into(),
                value_ref: "TOK".into(),
                prefix: Some("Bearer ".into()),
            },
            note: None,
        };
        let mut reg = McpRegistry::default();
        reg.mcp_servers.insert("h".into(), header);
        let rendered = render_registry(&reg);
        assert!(rendered.contains("\"prefix\": \"Bearer \""));
        let parsed: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed, reg.to_value());

        let oauth = McpServerEntry {
            transport: McpTransport::Http,
            command: None,
            args: None,
            url: Some("https://x.test".into()),
            auth: McpAuth::OAuth {
                token_ref: "T".into(),
                scopes: Some(vec!["read".into()]),
            },
            note: None,
        };
        let mut reg = McpRegistry::default();
        reg.mcp_servers.insert("o".into(), oauth);
        let rendered = render_registry(&reg);
        let parsed: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed, reg.to_value());

        // no scopes -> no scopes key; empty env -> {}
        let entry = McpServerEntry {
            transport: McpTransport::Http,
            command: None,
            args: None,
            url: Some("https://x.test".into()),
            auth: McpAuth::OAuth {
                token_ref: "T".into(),
                scopes: None,
            },
            note: None,
        };
        let mut reg = McpRegistry::default();
        reg.mcp_servers.insert("o".into(), entry);
        assert!(!render_registry(&reg).contains("scopes"));
        let env_entry = McpServerEntry {
            transport: McpTransport::Stdio,
            command: Some("npx".into()),
            args: Some(Vec::new()),
            url: None,
            auth: McpAuth::Env(EnvVars::new()),
            note: None,
        };
        let mut reg = McpRegistry::default();
        reg.mcp_servers.insert("e".into(), env_entry);
        let rendered = render_registry(&reg);
        assert!(rendered.contains("\"args\": []"));
        assert!(rendered.contains("\"env\": {}"));
        let parsed: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed, reg.to_value());
    }

    #[test]
    fn http_url_check_matches_whatwg_for_the_inputs_we_care_about() {
        assert!(is_http_url("http://localhost:3000/mcp"));
        assert!(is_http_url("https://api.example.com"));
        assert!(is_http_url("HTTPS://Example.COM/path?q=1#f"));
        assert!(is_http_url("  http://x.test  "));
        assert!(is_http_url("http://[::1]:8080/mcp"));
        assert!(is_http_url("http:/example.com"));
        assert!(!is_http_url(""));
        assert!(!is_http_url("example.com"));
        assert!(!is_http_url("ftp://example.com"));
        assert!(!is_http_url("http://"));
        assert!(!is_http_url("https:///"));
        assert!(!is_http_url("http://exa mple.com"));
        assert!(!is_http_url("http://x.test:99999"));
        assert!(!is_http_url("http://x.test:abc"));
        assert!(!is_http_url("mailto:a@b.c"));
    }
}
