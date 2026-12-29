//! One persona of an [`Engine`]: what it runs on and its stored credentials.

use std::path::PathBuf;

use serde_json::{json, Value};
use toml::Table;

use super::{internal, invalid, load, not_found, write_failed, Engine, Result};
use crate::{
    config::{
        persona_config::{get_in, persona_config_path, read_config_toml},
        pi_custom_provider::custom_provider_spec,
        pi_routing::ENV_PI_API_KEY,
        provider_key_probe::KeyProbeStatus,
        Config,
    },
    engine_phantomops::{
        fetch_platform_models, phantomops_base_url, PlatformFetch, PlatformModels, PlatformStatus,
        PHANTOMOPS_PLATFORM,
    },
    engine_providers::{check_provider, ProviderBackends, ProviderCheck},
    js,
    vault::{
        resolve::open_or_create,
        store::{Vault, UNDECRYPTABLE},
    },
};

/// `NativeBrainInfo`: what `brain()` answers. Never the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeBrainInfo {
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Only for a bring-your-own-endpoint provider.
    pub base_url: Option<String>,
    pub has_key: bool,
}

impl NativeBrainInfo {
    pub fn to_value(&self) -> Value {
        let mut out = json!({"hasKey": self.has_key});
        let optional = [
            ("provider", &self.provider),
            ("model", &self.model),
            ("baseUrl", &self.base_url),
        ];
        for (key, value) in optional {
            if let Some(value) = value {
                out[key] = json!(value);
            }
        }
        out
    }
}

/// A persona's config.toml and vault, wherever the caller's paths point: the
/// app's own root inside an engine scope, this PC's phantombot outside one
/// ([`super::settings`]).
pub struct Files<'a> {
    pub(super) name: &'a str,
}

impl Files<'_> {
    /// This persona's config and its directory, which must exist.
    pub(super) fn home(&self) -> Result<(Config, PathBuf)> {
        let config = load(Some(self.name))?;
        let dir = config.personas_dir.join(self.name);
        if !dir.exists() {
            return Err(not_found(self.name));
        }
        Ok((config, dir))
    }

    pub(super) fn vault(&self) -> Result<Vault> {
        open_or_create(&self.home()?.1).map_err(internal)
    }

    pub(super) fn secret(&self, name: &str) -> Result<Option<String>> {
        match self.vault()?.get(name).map_err(internal)? {
            None => Ok(None),
            Some(value) => value.map(Some).map_err(|_| internal(UNDECRYPTABLE)),
        }
    }

    /// The stored native key; an empty one counts as none.
    pub(super) fn brain_key(&self) -> Result<Option<String>> {
        Ok(self.secret(ENV_PI_API_KEY)?.filter(|key| !key.is_empty()))
    }

    /// Unlike the wizards' `set_persona_secret` this never copies the value into
    /// the process environment, where every other persona could read it.
    pub(super) fn store_secret(&self, name: &str, value: &Value) -> Result<()> {
        let value = check_secret(name, value)?;
        let vault = self.vault()?;
        vault.set(name, value).map_err(internal)?;
        match vault.get(name).map_err(internal)? {
            Some(Ok(stored)) if stored == value => Ok(()),
            _ => Err(write_failed(format!("vault read-back mismatch for {name}"))),
        }
    }
}

/// `Persona`: a cheap handle from [`Engine::persona`].
pub struct Persona<'a> {
    pub(super) engine: &'a Engine,
    pub(super) name: String,
}

impl<'a> Persona<'a> {
    pub(super) fn new(engine: &'a Engine, name: &str) -> Self {
        Persona {
            engine,
            name: name.to_owned(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn run<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.engine.run(Some(&self.name), f)
    }

    pub(super) fn files(&self) -> Files<'_> {
        Files { name: &self.name }
    }

    pub(super) fn home(&self) -> Result<(Config, PathBuf)> {
        self.files().home()
    }

    /// `secrets.set(name, value)`: store a credential in the persona's vault,
    /// checked by reading it back.
    pub fn set_secret(&self, name: &str, value: &str) -> Result<()> {
        self.engine.change(&self.name, || {
            self.files().store_secret(name, &json!(value))
        })
    }

    /// `secrets.has(name)`.
    pub fn has_secret(&self, name: &str) -> Result<bool> {
        self.run(|| Ok(self.files().secret(name)?.is_some()))
    }

    /// `secrets.delete(name)`.
    pub fn delete_secret(&self, name: &str) -> Result<()> {
        self.engine.change(&self.name, || {
            self.files().vault()?.unset(name).map_err(internal)
        })
    }

    /// `brain()`: the native engine's provider and model as `configure` last
    /// wrote them, and whether a key is stored.
    pub fn brain(&self) -> Result<NativeBrainInfo> {
        self.run(|| self.brain_info())
    }

    fn brain_info(&self) -> Result<NativeBrainInfo> {
        let (config, _) = self.files().home()?;
        let toml = read_toml(&persona_config_path(&config.personas_dir, &self.name))?;
        let provider = routing(&toml, "provider").map(js::trim);
        let base_url = routing(&toml, "base_url").map(js::trim);
        Ok(NativeBrainInfo {
            provider: provider.map(str::to_owned),
            model: routing(&toml, "primary_model").map(|model| js::trim(model).to_owned()),
            // One left behind under a catalogue provider is dead config.
            base_url: base_url
                .filter(|_| custom_provider_spec(provider).is_some())
                .map(str::to_owned),
            has_key: self.files().secret(ENV_PI_API_KEY)?.is_some(),
        })
    }

    /// `brainCheck()`: `providers.check` with the stored key, for the provider
    /// it was stored for. The app learns the verdict and the models, never the
    /// key, and the key only goes to its own provider.
    pub fn brain_check(&self, backends: &dyn ProviderBackends) -> Result<ProviderCheck> {
        self.run(|| {
            let info = self.brain_info()?;
            let (Some(provider), true) = (&info.provider, info.has_key) else {
                return Ok(ProviderCheck {
                    status: KeyProbeStatus::Unverified,
                    detail: "no stored key".into(),
                    models: Vec::new(),
                });
            };
            let key = self.files().secret(ENV_PI_API_KEY)?.unwrap_or_default();
            check_provider(provider, &key, info.base_url.as_deref(), backends)
        })
    }

    /// `platformModels()`: the models a PhantomOps persona gets from its server,
    /// asked with its stored token. `unavailable` for any other persona.
    pub fn platform_models(&self, fetch: &mut dyn PlatformFetch) -> Result<PlatformModels> {
        self.run(|| {
            let info = self.brain_info()?;
            let provider = info.provider.unwrap_or_default().to_lowercase();
            if provider != PHANTOMOPS_PLATFORM {
                return Ok(unavailable("not a PhantomOps contact"));
            }
            let Some(key) = self.files().brain_key()? else {
                return Ok(unavailable("no stored PhantomOps token"));
            };
            let base_url = phantomops_base_url(info.base_url.as_deref());
            Ok(fetch_platform_models(&base_url, &key, fetch))
        })
    }
}

fn unavailable(detail: &str) -> PlatformModels {
    PlatformModels {
        status: PlatformStatus::Unavailable,
        detail: detail.into(),
        embeddings: None,
        embeddings_dims: None,
        decision: None,
        tts: None,
        stt: None,
    }
}

/// `/^[A-Za-z_][A-Za-z0-9_]*$/`.
pub(super) fn is_secret_name(name: &str) -> bool {
    !name.starts_with(|c: char| c.is_ascii_digit())
        && !name.is_empty()
        && (name.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(super) fn check_secret<'v>(name: &str, value: &'v Value) -> Result<&'v str> {
    if !is_secret_name(name) {
        return Err(invalid("secret names are [A-Za-z_][A-Za-z0-9_]*"));
    }
    let value = value.as_str().filter(|value| !value.is_empty());
    value.ok_or_else(|| invalid(format!("secret {name} must be a non-empty string")))
}

/// `asStr`: a string that is not blank, untrimmed.
pub(super) fn text(value: Option<&toml::Value>) -> Option<&str> {
    value?.as_str().filter(|s| !js::trim(s).is_empty())
}

/// One `[harnesses.pi.routing]` value.
pub(super) fn routing<'t>(toml: &'t Table, key: &str) -> Option<&'t str> {
    text(get_in(toml, &["harnesses", "pi", "routing", key]))
}

/// A missing file is empty. TypeScript reads any unreadable file as empty, and
/// `configure` would then replace it with only the new settings.
pub(super) fn read_toml(path: &std::path::Path) -> Result<Table> {
    read_config_toml(path).map_err(|e| {
        let verb = match e.kind() {
            std::io::ErrorKind::InvalidData => "parse",
            _ => "read",
        };
        write_failed(format!("cannot {verb} {}: {e}", path.display()))
    })
}
