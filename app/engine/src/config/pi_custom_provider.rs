//! The "bring your own endpoint" Pi providers (`src/lib/piCustomProvider.ts`).
//!
//! Two providers Pi only learns about from a `models.json` entry phantombot
//! writes into its own agent dir:
//!
//!   - `openai-compatible` — any server speaking the OpenAI Chat Completions
//!     API (vLLM, Ollama, llama.cpp, LM Studio, LocalAI, a proxy);
//!   - `phantomops` — the PhantomOps gateway, keyed with the user's personal
//!     API token (`pok_…`), where `phantomops/auto` runs the full phantom
//!     server-side.
//!
//! The key NEVER lands in that file: `apiKey` holds a `$NAME` reference to the
//! provider's native env var (or [`NO_KEY_PLACEHOLDER`] for an unauthenticated
//! self-hosted endpoint, which pi would otherwise hide), and the value is
//! relayed per-turn through the environment (`turn::pi`, `config::pi_routing`).
//!
//! Ported here: the provider specs, base-URL normalisation and the plaintext
//! warning, the `models.json` merge/remove rules (pure), the drift check, and
//! the 0600 atomic writers + snapshot/restore. Unrouted: the wizard and the
//! harness spawn-time refresh call these once the native pi invoke lands.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value};

/// The file Pi reads custom providers from, inside its agent dir.
pub const MODELS_JSON_FILE: &str = "models.json";

/// Provider ids, as `pi --provider` sees them.
pub const OPENAI_COMPATIBLE_PROVIDER: &str = "openai-compatible";
pub const PHANTOOPS_PROVIDER: &str = "phantomops";

/// The provider's native env var — the name Pi interpolates in `models.json`
/// (`apiKey: "$OPENAI_COMPATIBLE_API_KEY"`) and the var the harness relays the
/// per-turn key through.
pub const OPENAI_COMPATIBLE_KEY_ENV: &str = "OPENAI_COMPATIBLE_API_KEY";
pub const PHANTOOPS_KEY_ENV: &str = "PHANTOOPS_API_KEY";

/// PhantomOps' gateway base URL — an OpenAI-shaped `/api/v1` root serving
/// `POST /chat/completions` and `GET /models`.
pub const PHANTOOPS_DEFAULT_BASE_URL: &str = "https://phantomops.app/api/v1";

/// The model that runs the FULL phantom server-side. Provider default.
pub const PHANTOOPS_AUTO_MODEL: &str = "phantomops/auto";

/// Pi's `models.json` input modalities.
pub const MODEL_INPUT_TEXT: &str = "text";
pub const MODEL_INPUT_IMAGE: &str = "image";

/// A key pi will accept for an UNAUTHENTICATED endpoint. Verified against pi
/// 1.0.4: a provider whose `apiKey` cannot be resolved is INVISIBLE, so "no
/// key" is spelled as a literal placeholder rather than an unset `$VAR`.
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
    /// Input modalities of `default_model`, written into `models.json` (Pi
    /// defaults a custom model to text-only and strips every image).
    pub default_model_input: Option<&'static [&'static str]>,
    pub key_label: &'static str,
    pub hint: &'static str,
}

const PHANTOOPS_AUTO_INPUT: &[&str] = &[MODEL_INPUT_TEXT, MODEL_INPUT_IMAGE];

pub const CUSTOM_PROVIDERS: &[CustomProviderSpec] = &[
    CustomProviderSpec {
        id: OPENAI_COMPATIBLE_PROVIDER,
        label: "OpenAI-Compatible (self-hosted)",
        key_env: OPENAI_COMPATIBLE_KEY_ENV,
        needs_base_url: true,
        default_base_url: None,
        default_model: None,
        default_model_input: None,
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
        default_model_input: Some(PHANTOOPS_AUTO_INPUT),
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

/// A model row as it goes into `models.json`. `input` omitted ⇒ pi's default,
/// text only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomProviderModel {
    pub id: String,
    pub name: Option<String>,
    pub input: Option<Vec<String>>,
}

impl CustomProviderModel {
    fn to_value(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".into(), Value::String(self.id.clone()));
        if let Some(name) = &self.name {
            obj.insert("name".into(), Value::String(name.clone()));
        }
        if let Some(input) = &self.input {
            obj.insert(
                "input".into(),
                Value::Array(input.iter().cloned().map(Value::String).collect()),
            );
        }
        Value::Object(obj)
    }

    /// Lenient read of one `models` row; a non-object or missing id reads as
    /// an empty id, matching JS `(raw ?? "").trim()` on an undefined field.
    fn from_value(value: &Value) -> CustomProviderModel {
        let obj = value.as_object();
        let str_of = |key: &str| -> Option<String> {
            obj.and_then(|o| o.get(key))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        };
        let input = obj
            .and_then(|o| o.get("input"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect::<Vec<_>>()
            });
        CustomProviderModel {
            id: str_of("id").unwrap_or_default(),
            name: str_of("name"),
            input,
        }
    }
}

/// The model rows for a provider entry: the provider's own defaults first, then
/// the caller's, de-duplicated with order preserved.
pub fn custom_provider_models(id: &str, extra: &[String]) -> Vec<CustomProviderModel> {
    let spec = custom_provider_spec(Some(id));
    let mut out: Vec<CustomProviderModel> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut candidates: Vec<Option<&str>> = vec![spec.and_then(|s| s.default_model)];
    candidates.extend(extra.iter().map(|s| Some(s.as_str())));
    for raw in candidates {
        let model = raw.unwrap_or("").trim().to_string();
        if model.is_empty() || seen.contains(&model) {
            continue;
        }
        seen.push(model.clone());
        let is_default = spec.and_then(|s| s.default_model) == Some(model.as_str());
        let input = if is_default {
            spec.and_then(|s| s.default_model_input)
                .map(|list| list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        } else {
            None
        };
        out.push(CustomProviderModel {
            id: model,
            name: None,
            input,
        });
    }
    out
}

/// One `models.json` provider entry. `api_key` is a `$NAME` reference (or
/// [`NO_KEY_PLACEHOLDER`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsJsonProviderEntry {
    pub base_url: String,
    pub api: String,
    pub api_key: String,
    pub models: Vec<CustomProviderModel>,
}

impl ModelsJsonProviderEntry {
    fn to_value(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("baseUrl".into(), Value::String(self.base_url.clone()));
        obj.insert("api".into(), Value::String(self.api.clone()));
        obj.insert("apiKey".into(), Value::String(self.api_key.clone()));
        obj.insert(
            "models".into(),
            Value::Array(self.models.iter().map(|m| m.to_value()).collect()),
        );
        Value::Object(obj)
    }

    fn from_value(value: &Value) -> Option<ModelsJsonProviderEntry> {
        let obj = value.as_object()?;
        let str_of = |key: &str| -> String {
            obj.get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let models = obj
            .get("models")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().map(CustomProviderModel::from_value).collect())
            .unwrap_or_default();
        Some(ModelsJsonProviderEntry {
            base_url: str_of("baseUrl"),
            api: str_of("api"),
            api_key: str_of("apiKey"),
            models,
        })
    }
}

/// `buildProviderEntry` input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildProviderEntryInput {
    pub id: String,
    pub base_url: String,
    pub models: Vec<String>,
    /// Is a key stored? `None` counts as true. false ⇒ the literal
    /// [`NO_KEY_PLACEHOLDER`] instead of the `$VAR` reference.
    pub key_available: Option<bool>,
}

/// Build one `models.json` provider entry. Errors on a catalog provider id.
pub fn build_provider_entry(
    input: &BuildProviderEntryInput,
) -> Result<ModelsJsonProviderEntry, String> {
    let spec = custom_provider_spec(Some(&input.id))
        .ok_or_else(|| format!("not a custom provider: {}", input.id))?;
    let use_env_ref = input.key_available.unwrap_or(true);
    Ok(ModelsJsonProviderEntry {
        base_url: input.base_url.clone(),
        api: "openai-completions".to_string(),
        api_key: if use_env_ref {
            format!("${}", spec.key_env)
        } else {
            NO_KEY_PLACEHOLDER.to_string()
        },
        models: custom_provider_models(&input.id, &input.models),
    })
}

/// `JSON.stringify(value, null, 2) + "\n"`.
fn render_json(value: &Value) -> String {
    let mut out = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into());
    out.push('\n');
    out
}

fn parse_doc(existing_text: Option<&str>) -> Result<Value, String> {
    match existing_text {
        Some(text) if !text.trim().is_empty() => serde_json::from_str(text)
            .map_err(|e| format!("{MODELS_JSON_FILE} is not valid JSON ({e})")),
        _ => Ok(Value::Object(Map::new())),
    }
}

/// Merge our provider entry into an existing `models.json` document. Pure:
/// foreign keys and foreign providers survive verbatim; an unparseable or
/// non-object document is REFUSED rather than clobbered.
pub fn merge_provider_entry(
    existing_text: Option<&str>,
    id: &str,
    entry: &ModelsJsonProviderEntry,
) -> Result<String, String> {
    let doc = parse_doc(existing_text).map_err(|e| format!("{e} — refusing to overwrite it"))?;
    let mut root = match doc {
        Value::Object(map) => map,
        _ => {
            return Err(format!(
                "{MODELS_JSON_FILE} is not a JSON object — refusing to overwrite it"
            ))
        }
    };
    let mut providers: Map<String, Value> = match root.get("providers") {
        None => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return Err(format!(
                "{MODELS_JSON_FILE} has a non-object \"providers\" key — refusing to overwrite it"
            ))
        }
    };
    providers.insert(id.to_string(), entry.to_value());
    root.insert("providers".into(), Value::Object(providers));
    Ok(render_json(&Value::Object(root)))
}

/// Remove our provider entry, leaving everything else alone. `Ok(None)` means
/// there is nothing of ours to remove; an unparseable document is refused.
pub fn remove_provider_entry(
    existing_text: Option<&str>,
    id: &str,
) -> Result<Option<String>, String> {
    match existing_text {
        Some(text) if !text.trim().is_empty() => {}
        _ => return Ok(None),
    }
    let doc = parse_doc(existing_text).map_err(|e| format!("{e} — refusing to rewrite it"))?;
    let mut root = match doc {
        Value::Object(map) => map,
        _ => {
            return Err(format!(
                "{MODELS_JSON_FILE} is not a JSON object — refusing to rewrite it"
            ))
        }
    };
    let mut providers = match root.get("providers") {
        Some(Value::Object(map)) => map.clone(),
        _ => return Ok(None),
    };
    if !providers.contains_key(id) {
        return Ok(None);
    }
    providers.remove(id);
    root.insert("providers".into(), Value::Object(providers));
    Ok(Some(render_json(&Value::Object(root))))
}

/// `models.json` inside an agent dir.
pub fn models_json_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join(MODELS_JSON_FILE)
}

/// In-process serialisation of writers (TS keeps a per-path promise chain; one
/// global lock is stronger and just as correct — every operation is short
/// local file IO).
static WRITE_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn random_suffix() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let bytes: [u8; 6] = rand::random();
    (0..6)
        .map(|i| ALPHABET[(bytes[i] as usize) % ALPHABET.len()] as char)
        .collect()
}

/// Unique, exclusively-created 0600 tempfile beside `path`, written and
/// renamed over it.
fn write_atomic_0600(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir)?;
        }
    }
    let tmp = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        random_suffix()
    ));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let res = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn read_text(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// Result of [`write_custom_provider_entry`] / [`clear_custom_provider_entry`]
/// / [`ensure_custom_provider_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomProviderWriteResult {
    pub ok: bool,
    pub path: PathBuf,
    pub changed: bool,
    pub error: Option<String>,
}

impl CustomProviderWriteResult {
    fn ok(path: PathBuf, changed: bool) -> Self {
        Self {
            ok: true,
            path,
            changed,
            error: None,
        }
    }

    fn fail(path: PathBuf, error: String) -> Self {
        Self {
            ok: false,
            path,
            changed: false,
            error: Some(error),
        }
    }
}

/// Persist (or refresh) a custom provider entry in `agentDir/models.json`.
/// Idempotent: an entry that already matches is left byte-identical and
/// reported as `changed: false`.
pub fn write_custom_provider_entry(
    agent_dir: &Path,
    id: &str,
    entry: &ModelsJsonProviderEntry,
) -> CustomProviderWriteResult {
    let path = models_json_path(agent_dir);
    let _guard = lock();
    let existing = read_text(&path);
    let merged = match merge_provider_entry(existing.as_deref(), id, entry) {
        Ok(text) => text,
        Err(e) => return CustomProviderWriteResult::fail(path, e),
    };
    if existing.as_deref() == Some(merged.as_str()) {
        return CustomProviderWriteResult::ok(path, false);
    }
    match write_atomic_0600(&path, &merged) {
        Ok(()) => CustomProviderWriteResult::ok(path, true),
        Err(e) => {
            let msg = format!("could not write {}: {e}", path.display());
            CustomProviderWriteResult::fail(path, msg)
        }
    }
}

/// Drop our provider entry — the "operator switched to another provider" path.
pub fn clear_custom_provider_entry(agent_dir: &Path, id: &str) -> CustomProviderWriteResult {
    let path = models_json_path(agent_dir);
    let _guard = lock();
    let existing = read_text(&path);
    let removed = match remove_provider_entry(existing.as_deref(), id) {
        Ok(text) => text,
        Err(e) => return CustomProviderWriteResult::fail(path, e),
    };
    let Some(text) = removed else {
        return CustomProviderWriteResult::ok(path, false);
    };
    match write_atomic_0600(&path, &text) {
        Ok(()) => CustomProviderWriteResult::ok(path, true),
        Err(e) => {
            let msg = format!("could not write {}: {e}", path.display());
            CustomProviderWriteResult::fail(path, msg)
        }
    }
}

/// Read `models.json` as-is, for a rollback image.
pub fn snapshot_models_json(agent_dir: &Path) -> Option<String> {
    let path = models_json_path(agent_dir);
    let _guard = lock();
    read_text(&path)
}

/// Put a [`snapshot_models_json`] image back. `None` means the file did not
/// exist before the interview, so the restore REMOVES it.
pub fn restore_models_json(agent_dir: &Path, text: Option<&str>) -> Result<(), String> {
    let path = models_json_path(agent_dir);
    let _guard = lock();
    match text {
        None => match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("could not restore {}: {e}", path.display())),
        },
        Some(text) => write_atomic_0600(&path, text)
            .map_err(|e| format!("could not restore {}: {e}", path.display())),
    }
}

/// Read back the provider entry as it sits on disk, if any.
pub fn read_custom_provider_entry(agent_dir: &Path, id: &str) -> Option<ModelsJsonProviderEntry> {
    let text = read_text(&models_json_path(agent_dir))?;
    if text.trim().is_empty() {
        return None;
    }
    let doc: Value = serde_json::from_str(&text).ok()?;
    let entry = doc.as_object()?.get("providers")?.as_object()?.get(id)?;
    if !entry.is_object() {
        return None;
    }
    ModelsJsonProviderEntry::from_value(entry)
}

/// Does the on-disk entry still say what the config says? Compares the
/// endpoint, the api flavour, the key reference and that every configured
/// model is present (extra models do not drift).
pub fn entry_matches(
    entry: Option<&ModelsJsonProviderEntry>,
    want: &ModelsJsonProviderEntry,
) -> bool {
    let Some(entry) = entry else {
        return false;
    };
    if entry.base_url != want.base_url {
        return false;
    }
    if entry.api != want.api {
        return false;
    }
    if entry.api_key != want.api_key {
        return false;
    }
    want.models.iter().all(|m| {
        let Some(got) = entry.models.iter().find(|g| g.id == m.id) else {
            return false;
        };
        match &m.input {
            None => true,
            Some(input) => {
                let got_input = got.input.clone().unwrap_or_default();
                got_input.join(",") == input.join(",")
            }
        }
    })
}

/// `ensureCustomProviderEntry` options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnsureCustomProviderOptions {
    pub base_url: String,
    pub models: Vec<String>,
    pub key_available: Option<bool>,
    /// Drop the old endpoint's model ids when the base URL moves (the wizard,
    /// which holds the new endpoint's full list). Spawn-time refreshes do not
    /// pass it: a turn never shrinks the list.
    pub replace_on_move: bool,
}

/// Make the on-disk entry agree with a desired state, writing only on drift.
/// Models are UNIONED (defaults first, then what the entry had, then the
/// caller's additions) unless `replace_on_move` applies on a moved endpoint.
pub fn ensure_custom_provider_entry(
    agent_dir: &Path,
    id: &str,
    opts: &EnsureCustomProviderOptions,
) -> CustomProviderWriteResult {
    let path = models_json_path(agent_dir);
    let existing = read_custom_provider_entry(agent_dir, id);
    let keep_existing = !(opts.replace_on_move
        && existing
            .as_ref()
            .map(|e| e.base_url != opts.base_url)
            .unwrap_or(false));
    let mut models: Vec<String> = Vec::new();
    if keep_existing {
        if let Some(e) = &existing {
            models.extend(e.models.iter().map(|m| m.id.clone()));
        }
    }
    models.extend(opts.models.iter().cloned());
    let want = match build_provider_entry(&BuildProviderEntryInput {
        id: id.to_string(),
        base_url: opts.base_url.clone(),
        models,
        key_available: opts.key_available,
    }) {
        Ok(entry) => entry,
        Err(e) => return CustomProviderWriteResult::fail(path, e),
    };
    if entry_matches(existing.as_ref(), &want) {
        return CustomProviderWriteResult::ok(path, false);
    }
    write_custom_provider_entry(agent_dir, id, &want)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    fn phantomops_entry(base_url: &str) -> ModelsJsonProviderEntry {
        build_provider_entry(&BuildProviderEntryInput {
            id: PHANTOOPS_PROVIDER.into(),
            base_url: base_url.into(),
            models: Vec::new(),
            key_available: None,
        })
        .unwrap()
    }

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
    fn models_put_the_provider_default_first_then_the_callers() {
        let ids: Vec<String> =
            custom_provider_models(PHANTOOPS_PROVIDER, &strings(&["openrouter/foo"]))
                .into_iter()
                .map(|m| m.id)
                .collect();
        assert_eq!(ids, strings(&["phantomops/auto", "openrouter/foo"]));
    }

    #[test]
    fn models_dedupe_and_drop_blanks_preserving_order() {
        let ids: Vec<String> = custom_provider_models(
            PHANTOOPS_PROVIDER,
            &strings(&["phantomops/auto", "  ", "openrouter/foo", "openrouter/foo"]),
        )
        .into_iter()
        .map(|m| m.id)
        .collect();
        assert_eq!(ids, strings(&["phantomops/auto", "openrouter/foo"]));
    }

    #[test]
    fn phantomops_auto_declares_image_input_others_stay_text_only() {
        let models = custom_provider_models(PHANTOOPS_PROVIDER, &strings(&["openrouter/foo"]));
        assert_eq!(
            models,
            vec![
                CustomProviderModel {
                    id: "phantomops/auto".into(),
                    name: None,
                    input: Some(strings(&["text", "image"])),
                },
                CustomProviderModel {
                    id: "openrouter/foo".into(),
                    name: None,
                    input: None,
                },
            ]
        );
    }

    #[test]
    fn openai_compatible_has_no_default_model() {
        let ids: Vec<String> =
            custom_provider_models(OPENAI_COMPATIBLE_PROVIDER, &strings(&["llama3.1:70b"]))
                .into_iter()
                .map(|m| m.id)
                .collect();
        assert_eq!(ids, strings(&["llama3.1:70b"]));
    }

    #[test]
    fn build_entry_references_the_keys_env_var_never_the_value() {
        let entry = build_provider_entry(&BuildProviderEntryInput {
            id: PHANTOOPS_PROVIDER.into(),
            base_url: PHANTOOPS_DEFAULT_BASE_URL.into(),
            models: strings(&["phantomops/auto"]),
            key_available: None,
        })
        .unwrap();
        assert_eq!(
            entry,
            ModelsJsonProviderEntry {
                base_url: PHANTOOPS_DEFAULT_BASE_URL.into(),
                api: "openai-completions".into(),
                api_key: "$PHANTOOPS_API_KEY".into(),
                models: vec![CustomProviderModel {
                    id: "phantomops/auto".into(),
                    name: None,
                    input: Some(strings(&["text", "image"])),
                }],
            }
        );
        assert!(entry.api_key.starts_with('$'));
    }

    #[test]
    fn build_entry_gives_a_keyless_endpoint_the_literal_placeholder() {
        let entry = build_provider_entry(&BuildProviderEntryInput {
            id: OPENAI_COMPATIBLE_PROVIDER.into(),
            base_url: "http://localhost:11434/v1".into(),
            models: strings(&["llama3"]),
            key_available: Some(false),
        })
        .unwrap();
        assert_eq!(entry.api_key, NO_KEY_PLACEHOLDER);
        assert!(!entry.api_key.starts_with('$'));
    }

    #[test]
    fn build_entry_refuses_a_catalog_provider_id() {
        assert!(build_provider_entry(&BuildProviderEntryInput {
            id: "openrouter".into(),
            base_url: "https://x".into(),
            models: Vec::new(),
            key_available: None,
        })
        .is_err());
    }

    #[test]
    fn merge_creates_the_document_shape_when_absent_or_empty() {
        let entry = phantomops_entry(PHANTOOPS_DEFAULT_BASE_URL);
        for existing in [None, Some(""), Some("   ")] {
            let merged = merge_provider_entry(existing, PHANTOOPS_PROVIDER, &entry).unwrap();
            let doc: Value = serde_json::from_str(&merged).unwrap();
            assert_eq!(
                doc,
                serde_json::json!({"providers": {PHANTOOPS_PROVIDER: entry.to_value()}})
            );
        }
    }

    #[test]
    fn merge_keeps_every_foreign_key_and_foreign_provider_verbatim() {
        let entry = phantomops_entry(PHANTOOPS_DEFAULT_BASE_URL);
        let existing = serde_json::json!({
            "version": 3,
            "providers": {"ollama": {"baseUrl": "http://localhost:11434/v1", "models": []}}
        })
        .to_string();
        let merged = merge_provider_entry(Some(&existing), PHANTOOPS_PROVIDER, &entry).unwrap();
        let doc: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(doc["version"], 3);
        assert_eq!(
            doc["providers"]["ollama"],
            serde_json::json!({"baseUrl": "http://localhost:11434/v1", "models": []})
        );
        assert_eq!(doc["providers"][PHANTOOPS_PROVIDER], entry.to_value());
    }

    #[test]
    fn merge_replaces_our_entry_on_rewrite() {
        let first = merge_provider_entry(
            None,
            PHANTOOPS_PROVIDER,
            &phantomops_entry(PHANTOOPS_DEFAULT_BASE_URL),
        )
        .unwrap();
        let second = merge_provider_entry(
            Some(&first),
            PHANTOOPS_PROVIDER,
            &phantomops_entry("https://dev.box/api/v1"),
        )
        .unwrap();
        let doc: Value = serde_json::from_str(&second).unwrap();
        assert_eq!(
            doc["providers"][PHANTOOPS_PROVIDER]["baseUrl"],
            "https://dev.box/api/v1"
        );
    }

    #[test]
    fn merge_refuses_to_clobber_an_unparseable_document() {
        let err = merge_provider_entry(
            Some("{ not json"),
            PHANTOOPS_PROVIDER,
            &phantomops_entry(PHANTOOPS_DEFAULT_BASE_URL),
        )
        .unwrap_err();
        assert!(err.contains("not valid JSON"), "{err}");
    }

    #[test]
    fn merge_refuses_non_object_documents_and_a_non_object_providers_key() {
        let entry = phantomops_entry(PHANTOOPS_DEFAULT_BASE_URL);
        for doc in ["[1,2]", "null", "\"text\""] {
            assert!(
                merge_provider_entry(Some(doc), PHANTOOPS_PROVIDER, &entry).is_err(),
                "{doc}"
            );
        }
        let err = merge_provider_entry(Some("{\"providers\": []}"), PHANTOOPS_PROVIDER, &entry)
            .unwrap_err();
        assert!(err.contains("providers"), "{err}");
    }

    #[test]
    fn remove_takes_only_ours_and_keeps_the_rest() {
        let existing = serde_json::json!({
            "providers": {
                "ollama": {"baseUrl": "http://x"},
                PHANTOOPS_PROVIDER: {"baseUrl": "y"}
            }
        })
        .to_string();
        let removed = remove_provider_entry(Some(&existing), PHANTOOPS_PROVIDER)
            .unwrap()
            .unwrap();
        let doc: Value = serde_json::from_str(&removed).unwrap();
        assert_eq!(
            doc["providers"]["ollama"],
            serde_json::json!({"baseUrl": "http://x"})
        );
        assert!(doc["providers"].get(PHANTOOPS_PROVIDER).is_none());
    }

    #[test]
    fn remove_is_a_no_op_when_file_key_or_entry_is_absent() {
        assert_eq!(remove_provider_entry(None, PHANTOOPS_PROVIDER), Ok(None));
        assert_eq!(
            remove_provider_entry(Some("{}"), PHANTOOPS_PROVIDER),
            Ok(None)
        );
        assert_eq!(
            remove_provider_entry(Some("{\"providers\":{\"ollama\":{}}}"), PHANTOOPS_PROVIDER),
            Ok(None)
        );
    }

    #[test]
    fn remove_refuses_to_rewrite_an_unparseable_document() {
        assert!(remove_provider_entry(Some("nope"), PHANTOOPS_PROVIDER).is_err());
    }

    #[test]
    fn entry_matches_identical_entry_needs_no_rewrite() {
        let want = build_provider_entry(&BuildProviderEntryInput {
            id: PHANTOOPS_PROVIDER.into(),
            base_url: PHANTOOPS_DEFAULT_BASE_URL.into(),
            models: strings(&["phantomops/auto", "openrouter/foo"]),
            key_available: None,
        })
        .unwrap();
        assert!(entry_matches(Some(&want), &want));
    }

    #[test]
    fn entry_matches_missing_entry_never_matches() {
        let want = phantomops_entry(PHANTOOPS_DEFAULT_BASE_URL);
        assert!(!entry_matches(None, &want));
    }

    #[test]
    fn entry_matches_drifts_on_endpoint_api_or_key_reference() {
        let want = phantomops_entry(PHANTOOPS_DEFAULT_BASE_URL);
        let mut moved = want.clone();
        moved.base_url = "https://old.box/api/v1".into();
        assert!(!entry_matches(Some(&moved), &want));
        let mut api = want.clone();
        api.api = "anthropic".into();
        assert!(!entry_matches(Some(&api), &want));
        let mut key = want.clone();
        key.api_key = NO_KEY_PLACEHOLDER.into();
        assert!(!entry_matches(Some(&key), &want));
    }

    #[test]
    fn entry_matches_drifts_on_a_missing_model_but_not_an_extra_one() {
        let want = build_provider_entry(&BuildProviderEntryInput {
            id: PHANTOOPS_PROVIDER.into(),
            base_url: PHANTOOPS_DEFAULT_BASE_URL.into(),
            models: strings(&["phantomops/auto", "openrouter/foo"]),
            key_available: None,
        })
        .unwrap();
        let mut missing = want.clone();
        missing.models = vec![CustomProviderModel {
            id: "phantomops/auto".into(),
            name: None,
            input: None,
        }];
        assert!(!entry_matches(Some(&missing), &want));
        let mut extra = want.clone();
        extra.models.push(CustomProviderModel {
            id: "extra/model".into(),
            name: None,
            input: None,
        });
        assert!(entry_matches(Some(&extra), &want));
    }

    #[test]
    fn a_pre_image_entry_for_phantomops_auto_drifts_so_the_next_spawn_heals_it() {
        let want = build_provider_entry(&BuildProviderEntryInput {
            id: PHANTOOPS_PROVIDER.into(),
            base_url: PHANTOOPS_DEFAULT_BASE_URL.into(),
            models: strings(&["phantomops/auto", "openrouter/foo"]),
            key_available: None,
        })
        .unwrap();
        let mut legacy = want.clone();
        legacy.models = vec![
            CustomProviderModel {
                id: "phantomops/auto".into(),
                name: None,
                input: None,
            },
            CustomProviderModel {
                id: "openrouter/foo".into(),
                name: None,
                input: None,
            },
        ];
        assert!(!entry_matches(Some(&legacy), &want));
        let dir = tempfile::tempdir().unwrap();
        assert!(write_custom_provider_entry(dir.path(), PHANTOOPS_PROVIDER, &legacy).ok);
        let res = ensure_custom_provider_entry(
            dir.path(),
            PHANTOOPS_PROVIDER,
            &EnsureCustomProviderOptions {
                base_url: PHANTOOPS_DEFAULT_BASE_URL.into(),
                ..Default::default()
            },
        );
        assert!(res.ok && res.changed);
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(models_json_path(dir.path())).unwrap())
                .unwrap();
        assert_eq!(
            doc["providers"][PHANTOOPS_PROVIDER]["models"],
            serde_json::json!([
                {"id": "phantomops/auto", "input": ["text", "image"]},
                {"id": "openrouter/foo"}
            ])
        );
    }

    #[test]
    fn write_is_0600_and_idempotent_on_a_second_identical_call() {
        let dir = tempfile::tempdir().unwrap();
        let entry = phantomops_entry(PHANTOOPS_DEFAULT_BASE_URL);
        let first = write_custom_provider_entry(dir.path(), PHANTOOPS_PROVIDER, &entry);
        assert!(first.ok && first.changed);
        let second = write_custom_provider_entry(dir.path(), PHANTOOPS_PROVIDER, &entry);
        assert!(second.ok && !second.changed);

        let path = models_json_path(dir.path());
        let text = fs::read_to_string(&path).unwrap();
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            doc["providers"][PHANTOOPS_PROVIDER]["apiKey"],
            "$PHANTOOPS_API_KEY"
        );
        assert!(!text.contains("pok_"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn ensure_writes_on_drift_unions_models_and_then_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let created = ensure_custom_provider_entry(
            dir.path(),
            PHANTOOPS_PROVIDER,
            &EnsureCustomProviderOptions {
                base_url: PHANTOOPS_DEFAULT_BASE_URL.into(),
                models: strings(&["phantomops/auto", "openrouter/foo"]),
                key_available: Some(true),
                replace_on_move: false,
            },
        );
        assert!(created.ok && created.changed);

        // A spawn-time refresh (no models) must NOT shrink the operator's list.
        let refreshed = ensure_custom_provider_entry(
            dir.path(),
            PHANTOOPS_PROVIDER,
            &EnsureCustomProviderOptions {
                base_url: PHANTOOPS_DEFAULT_BASE_URL.into(),
                models: Vec::new(),
                key_available: Some(true),
                replace_on_move: false,
            },
        );
        assert!(refreshed.ok && !refreshed.changed);
        let entry = read_custom_provider_entry(dir.path(), PHANTOOPS_PROVIDER).unwrap();
        let ids: Vec<String> = entry.models.iter().map(|m| m.id.clone()).collect();
        assert_eq!(ids, strings(&["phantomops/auto", "openrouter/foo"]));

        // A moved endpoint DOES rewrite, and still keeps the models.
        let moved = ensure_custom_provider_entry(
            dir.path(),
            PHANTOOPS_PROVIDER,
            &EnsureCustomProviderOptions {
                base_url: "https://dev.box/api/v1".into(),
                models: Vec::new(),
                key_available: Some(true),
                replace_on_move: false,
            },
        );
        assert!(moved.ok && moved.changed);
        let after = read_custom_provider_entry(dir.path(), PHANTOOPS_PROVIDER).unwrap();
        assert_eq!(after.base_url, "https://dev.box/api/v1");
        let ids: Vec<String> = after.models.iter().map(|m| m.id.clone()).collect();
        assert_eq!(ids, strings(&["phantomops/auto", "openrouter/foo"]));
    }

    #[test]
    fn replace_on_move_drops_the_old_endpoints_ids_and_only_on_a_move() {
        let dir = tempfile::tempdir().unwrap();
        ensure_custom_provider_entry(
            dir.path(),
            OPENAI_COMPATIBLE_PROVIDER,
            &EnsureCustomProviderOptions {
                base_url: "http://old.box/v1".into(),
                models: strings(&["old-a", "old-b"]),
                key_available: Some(false),
                replace_on_move: false,
            },
        );
        ensure_custom_provider_entry(
            dir.path(),
            OPENAI_COMPATIBLE_PROVIDER,
            &EnsureCustomProviderOptions {
                base_url: "http://old.box/v1".into(),
                models: strings(&["old-c"]),
                key_available: Some(false),
                replace_on_move: true,
            },
        );
        let same = read_custom_provider_entry(dir.path(), OPENAI_COMPATIBLE_PROVIDER).unwrap();
        let ids: Vec<String> = same.models.iter().map(|m| m.id.clone()).collect();
        for want in ["old-a", "old-b", "old-c"] {
            assert!(ids.contains(&want.to_string()), "{want} in {ids:?}");
        }
        let moved = ensure_custom_provider_entry(
            dir.path(),
            OPENAI_COMPATIBLE_PROVIDER,
            &EnsureCustomProviderOptions {
                base_url: "http://new.box/v1".into(),
                models: strings(&["new-a"]),
                key_available: Some(false),
                replace_on_move: true,
            },
        );
        assert!(moved.ok && moved.changed);
        let ids: Vec<String> = read_custom_provider_entry(dir.path(), OPENAI_COMPATIBLE_PROVIDER)
            .unwrap()
            .models
            .iter()
            .map(|m| m.id.clone())
            .collect();
        assert!(ids.contains(&"new-a".to_string()));
        assert!(!ids.contains(&"old-a".to_string()));
        assert!(!ids.contains(&"old-c".to_string()));
    }

    #[test]
    fn ensure_does_not_touch_a_foreign_providers_entry() {
        let dir = tempfile::tempdir().unwrap();
        write_custom_provider_entry(
            dir.path(),
            PHANTOOPS_PROVIDER,
            &ModelsJsonProviderEntry {
                base_url: PHANTOOPS_DEFAULT_BASE_URL.into(),
                api: "openai-completions".into(),
                api_key: "$PHANTOOPS_API_KEY".into(),
                models: vec![CustomProviderModel {
                    id: "phantomops/auto".into(),
                    name: None,
                    input: None,
                }],
            },
        );
        ensure_custom_provider_entry(
            dir.path(),
            OPENAI_COMPATIBLE_PROVIDER,
            &EnsureCustomProviderOptions {
                base_url: "http://localhost:11434/v1".into(),
                models: strings(&["llama3"]),
                key_available: Some(false),
                replace_on_move: false,
            },
        );
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(models_json_path(dir.path())).unwrap())
                .unwrap();
        let mut keys: Vec<String> = doc["providers"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            strings(&[OPENAI_COMPATIBLE_PROVIDER, PHANTOOPS_PROVIDER])
        );
        assert_eq!(
            doc["providers"][OPENAI_COMPATIBLE_PROVIDER]["apiKey"],
            NO_KEY_PLACEHOLDER
        );
    }

    #[test]
    fn a_refused_document_is_reported_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = models_json_path(dir.path());
        write_custom_provider_entry(
            dir.path(),
            PHANTOOPS_PROVIDER,
            &phantomops_entry(PHANTOOPS_DEFAULT_BASE_URL),
        );
        fs::write(&path, "{ broken").unwrap();
        let res = ensure_custom_provider_entry(
            dir.path(),
            PHANTOOPS_PROVIDER,
            &EnsureCustomProviderOptions {
                base_url: PHANTOOPS_DEFAULT_BASE_URL.into(),
                ..Default::default()
            },
        );
        assert!(!res.ok);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ broken");
    }

    #[test]
    fn clear_removes_ours_keeps_foreign_providers_and_no_ops_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        write_custom_provider_entry(
            dir.path(),
            PHANTOOPS_PROVIDER,
            &phantomops_entry(PHANTOOPS_DEFAULT_BASE_URL),
        );
        let path = models_json_path(dir.path());
        let mut doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        doc["providers"]["ollama"] = serde_json::json!({"baseUrl": "http://localhost:11434/v1"});
        fs::write(&path, doc.to_string()).unwrap();

        let cleared = clear_custom_provider_entry(dir.path(), PHANTOOPS_PROVIDER);
        assert!(cleared.ok && cleared.changed);
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(doc["providers"].get(PHANTOOPS_PROVIDER).is_none());
        assert!(doc["providers"].get("ollama").is_some());

        let again = clear_custom_provider_entry(dir.path(), PHANTOOPS_PROVIDER);
        assert!(again.ok && !again.changed);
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

    #[test]
    fn an_absent_file_snapshots_as_none_and_restoring_removes_what_was_added() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(snapshot_models_json(dir.path()), None);
        write_custom_provider_entry(
            dir.path(),
            PHANTOOPS_PROVIDER,
            &phantomops_entry(PHANTOOPS_DEFAULT_BASE_URL),
        );
        restore_models_json(dir.path(), None).unwrap();
        assert_eq!(snapshot_models_json(dir.path()), None);
    }

    #[test]
    fn an_existing_file_comes_back_byte_identical_foreign_providers_included() {
        let dir = tempfile::tempdir().unwrap();
        let original = format!(
            "{}\n",
            serde_json::to_string_pretty(
                &serde_json::json!({"providers": {"ollama": {"baseUrl": "http://x/v1"}}})
            )
            .unwrap()
        );
        fs::write(models_json_path(dir.path()), &original).unwrap();
        let image = snapshot_models_json(dir.path());
        write_custom_provider_entry(
            dir.path(),
            OPENAI_COMPATIBLE_PROVIDER,
            &build_provider_entry(&BuildProviderEntryInput {
                id: OPENAI_COMPATIBLE_PROVIDER.into(),
                base_url: "http://localhost:11434/v1".into(),
                models: strings(&["llama3.1"]),
                key_available: None,
            })
            .unwrap(),
        );
        assert_ne!(
            fs::read_to_string(models_json_path(dir.path())).unwrap(),
            original
        );
        restore_models_json(dir.path(), image.as_deref()).unwrap();
        assert_eq!(
            fs::read_to_string(models_json_path(dir.path())).unwrap(),
            original
        );
    }
}
