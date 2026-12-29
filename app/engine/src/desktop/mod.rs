//! The desktop app's own services (`app/host/services.ts`, `cipher.ts` and
//! `desktop/`): the settings, voice, scan and local-tools code behind the
//! 17 `desktop.*` methods.
//!
//! Nothing here reaches the engine directly. Every engine call goes through an
//! injected [`EngineCall`], so the host decides how a method is answered and
//! the tests answer with a fake. Background work is spawned on the caller's
//! tokio runtime.

pub mod cipher;
#[cfg(unix)]
pub mod command_links;
pub mod decision_model;
pub mod embeddings;
#[cfg(target_os = "linux")]
pub mod home_copy;
pub mod host;
pub mod local_access;
pub mod local_tools;
pub mod model_sources;
pub mod phantom_settings;
pub mod platform_models;
pub mod scan;
pub mod services;
pub mod switch;
#[cfg(test)]
mod test_support;
pub mod voice_models;

use std::{
    io::{self, Write},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};

/// Why an engine call failed: `{ok: false, error: {code, message}}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallError {
    pub code: String,
    pub message: String,
}

impl CallError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// `{ok: true, value}` or `{ok: false, error}`.
pub type CallResult = Result<Value, CallError>;

/// The one way to the engine: `call(method, params)`.
pub type EngineCall = Arc<dyn Fn(&str, Value) -> BoxFuture<'static, CallResult> + Send + Sync>;

/// Where a service writes its log lines.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// The JSON shape the page receives for a [`CallResult`].
pub fn call_result_value(result: CallResult) -> Value {
    match result {
        Ok(value) => json!({"ok": true, "value": value}),
        Err(error) => json!({
            "ok": false,
            "error": {"code": error.code, "message": error.message},
        }),
    }
}

/// Encrypts the API keys the settings files hold.
pub trait KeyCipher: Send + Sync {
    /// False when the OS gives no real encryption: the key is then not stored.
    fn available(&self) -> bool;
    fn encrypt(&self, plain: &str) -> Result<Vec<u8>, String>;
    fn decrypt(&self, encrypted: &[u8]) -> Result<String, String>;
}

/// `cipher.encrypt(key).toString('base64')`, or nothing when it cannot.
fn seal_key(cipher: &dyn KeyCipher, key: &str) -> Option<String> {
    if !cipher.available() {
        return None;
    }
    cipher.encrypt(key).ok().map(|bytes| STANDARD.encode(bytes))
}

/// The key a settings file holds, or nothing when it cannot be read.
fn open_key(cipher: &dyn KeyCipher, sealed: Option<&str>) -> Option<String> {
    let sealed = sealed?;
    if !cipher.available() {
        return None;
    }
    let bytes = STANDARD.decode(sealed).ok()?;
    cipher.decrypt(&bytes).ok().filter(|key| !key.is_empty())
}

/// Replaces `file` through `<file>.tmp`, readable by this user only.
fn write_private(file: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = tmp_path(file);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&tmp)?.write_all(bytes)?;
    std::fs::rename(&tmp, file)
}

fn tmp_path(file: &Path) -> std::path::PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".tmp");
    name.into()
}

/// A settings file: created with its directory, pretty-printed as before.
fn write_settings(file: &Path, settings: &impl serde::Serialize) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut text = serde_json::to_string_pretty(settings)?;
    text.push('\n');
    write_private(file, text.as_bytes())
}

fn read_json(file: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `s.length`.
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The string at `key`, trimmed, or `""`.
fn trimmed<'a>(input: &'a Value, key: &str) -> &'a str {
    crate::js::trim(input[key].as_str().unwrap_or(""))
}

/// The strings of a JSON array; anything else holds none.
fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// `Number.isInteger(x) && x > 0`.
fn positive_integer(value: &Value) -> Option<u64> {
    let number = value.as_f64()?;
    (number.fract() == 0.0 && number > 0.0).then_some(number as u64)
}

/// `baseUrl.replace(/\/+$/, '')`.
fn without_trailing_slashes(url: &str) -> &str {
    url.trim_end_matches('/')
}

/// Only bring-your-own endpoints take a base URL.
fn own_endpoint(provider: &str) -> bool {
    provider == "openai-compatible"
}

/// `/^[a-z0-9][a-z0-9-]{0,63}$/`
fn is_provider_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
