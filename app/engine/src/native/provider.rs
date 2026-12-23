//! Which wire and base URL reach a provider's model.
//!
//! pi carried a 1,500-row model catalogue for this. All the engine needs from
//! it is the protocol and the address, and those follow the provider plus, on
//! gateways that serve several protocols, the model's family. The rules were
//! checked against every row of that catalogue for the providers phantombot
//! offers. Mistral alone differs: Rig reaches it by its Chat endpoint, pi used
//! its Conversations one.

use std::collections::BTreeMap;

use rig_core::completion::Effort;
use rig_core::driver::DynModel;
use rig_core::operation::Completion;
use rig_core::providers::anthropic::wire as messages;
use rig_core::providers::gemini::GeminiConfig;
use rig_core::providers::openai::wire as openai;

use super::http::Client;
use crate::config::pi_custom_provider::{
    custom_provider_spec, resolve_custom_provider_base_url, PHANTOOPS_AUTO_MODEL,
    PHANTOOPS_PROVIDER,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    /// OpenAI Chat Completions: `{base}/chat/completions`.
    Chat,
    /// OpenAI Responses: `{base}/responses`.
    Responses,
    /// Anthropic Messages: `{base}/v1/messages`.
    Anthropic,
    /// Gemini: `{base}/models/{model}:streamGenerateContent`.
    Google,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub wire: Wire,
    pub base_url: String,
}

/// The protocol a model's own vendor speaks.
fn family(model: &str) -> Wire {
    let name = model.rsplit('/').next().unwrap_or(model);
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| name.starts_with(p));
    let o_series = name.starts_with('o') && name[1..].starts_with(|c: char| c.is_ascii_digit());
    if starts(&["claude"]) {
        Wire::Anthropic
    } else if starts(&["gemini"]) {
        Wire::Google
    } else if o_series || (starts(&["gpt-", "grok", "muse", "subq"]) && !starts(&["gpt-oss"])) {
        Wire::Responses
    } else {
        Wire::Chat
    }
}

fn opencode(model: &str, go: bool) -> Wire {
    let anthropic: &[&str] = if go {
        &["qwen", "minimax-m3", "minimax-m4"]
    } else {
        &["qwen3.5-", "qwen3.6-", "qwen3.8-flash"]
    };
    let listed = anthropic.iter().any(|p| model.starts_with(p));
    match family(model) {
        Wire::Chat if listed && !model.starts_with("minimax-m3.") => Wire::Anthropic,
        wire => wire,
    }
}

fn fireworks(model: &str) -> Wire {
    let name = model.rsplit('/').next().unwrap_or(model);
    if name.starts_with("glm") || name.starts_with("kimi-k") {
        Wire::Chat
    } else {
        Wire::Anthropic
    }
}

/// The provider a "(none)" answer means: pi's own default.
pub const DEFAULT_PROVIDER: &str = "google";

/// The model of a provider configured without one: pi's own defaults.
pub fn default_model(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "ant-ling" => "Ling-3.1-flash",
        "anthropic" => "claude-opus-5-5",
        "openai" => "gpt-6.2-sol",
        "nvidia" => "nvidia/nemotron-3.5-super-vl-120b-a12b",
        "deepseek" => "deepseek-v4-pro",
        "google" => "gemini-4-argon",
        "openrouter" => "moonshotai/kimi-k2.7-code",
        "vercel-ai-gateway" => "zai/glm-5.3",
        "xai" => "grok-4.7",
        "groq" => "openai/gpt-oss-120b",
        "cerebras" => "gpt-oss-120b",
        "zai" | "zai-coding-cn" => "glm-5.3",
        "mistral" => "mistral-medium-latest",
        "minimax" | "minimax-cn" => "MiniMax-M3",
        "huggingface" => "moonshotai/Kimi-K2.7-Code",
        "fireworks" => "accounts/fireworks/models/kimi-k3",
        "together" => "moonshotai/Kimi-K3",
        "opencode" | "opencode-go" => "kimi-k3.1-pro",
        "kimi-coding" => "kimi-for-coding",
        "cloudflare-workers-ai" => "@cf/zai-org/glm-5.3",
        "cloudflare-ai-gateway" => "workers-ai/@cf/zai-org/glm-5.3",
        p if p.starts_with("xiaomi") => "mimo-v2.6-pro",
        PHANTOOPS_PROVIDER => PHANTOOPS_AUTO_MODEL,
        _ => return None,
    })
}

/// `route(provider, model)`. `custom_base` is the operator's own endpoint, for
/// the bring-your-own-endpoint providers.
pub fn route(
    provider: &str,
    model: &str,
    custom_base: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<Route, String> {
    let to = |wire, base: &str| {
        Ok(Route {
            wire,
            base_url: base.to_string(),
        })
    };
    let var = |name: &str| {
        env.get(name)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("provider '{provider}' needs {name} to be set"))
    };
    if custom_provider_spec(Some(provider)).is_some() {
        let base = resolve_custom_provider_base_url(provider, custom_base).ok_or_else(|| {
            format!(
                "provider '{provider}' has no base URL configured. \
                 Re-run 'phantombot harness' and set one."
            )
        })?;
        return to(Wire::Chat, &base);
    }
    match provider {
        "anthropic" => to(Wire::Anthropic, "https://api.anthropic.com"),
        "openai" => to(Wire::Responses, "https://api.openai.com/v1"),
        "google" => to(
            Wire::Google,
            "https://generativelanguage.googleapis.com/v1beta",
        ),
        "xai" => to(Wire::Responses, "https://api.x.ai/v1"),
        "azure-openai-responses" => {
            let base = match var("AZURE_OPENAI_BASE_URL") {
                Ok(base) => base.trim_end_matches('/').to_string(),
                Err(_) => format!(
                    "https://{}.openai.azure.com/openai/v1",
                    var("AZURE_OPENAI_RESOURCE_NAME").map_err(|_| format!(
                        "provider '{provider}' needs AZURE_OPENAI_BASE_URL or \
                         AZURE_OPENAI_RESOURCE_NAME to be set"
                    ))?
                ),
            };
            to(Wire::Responses, &base)
        }
        "ant-ling" => to(Wire::Chat, "https://api.ant-ling.com/v1"),
        "deepseek" => to(Wire::Chat, "https://api.deepseek.com"),
        "nvidia" => to(Wire::Chat, "https://integrate.api.nvidia.com/v1"),
        "mistral" => to(Wire::Chat, "https://api.mistral.ai/v1"),
        "groq" => to(Wire::Chat, "https://api.groq.com/openai/v1"),
        "cerebras" => to(Wire::Chat, "https://api.cerebras.ai/v1"),
        "zai" => to(Wire::Chat, "https://api.z.ai/api/coding/paas/v4"),
        "zai-coding-cn" => to(Wire::Chat, "https://open.bigmodel.cn/api/coding/paas/v4"),
        "huggingface" => to(Wire::Chat, "https://router.huggingface.co/v1"),
        "together" => to(Wire::Chat, "https://api.together.ai/v1"),
        "kimi-coding" => to(Wire::Chat, "https://api.kimi.com/coding/v1"),
        "minimax" => to(Wire::Anthropic, "https://api.minimax.io/anthropic"),
        "minimax-cn" => to(Wire::Anthropic, "https://api.minimaxi.com/anthropic"),
        "xiaomi" => to(Wire::Chat, "https://api.xiaomimimo.com/v1"),
        "xiaomi-token-plan-cn" => to(Wire::Chat, "https://token-plan-cn.xiaomimimo.com/v1"),
        "xiaomi-token-plan-ams" => to(Wire::Chat, "https://token-plan-ams.xiaomimimo.com/v1"),
        "xiaomi-token-plan-sgp" => to(Wire::Chat, "https://token-plan-sgp.xiaomimimo.com/v1"),
        "vercel-ai-gateway" => to(Wire::Anthropic, "https://ai-gateway.vercel.sh"),
        // Batch variants are served by the chat endpoint only.
        "openrouter"
            if model.trim_start_matches('~').starts_with("anthropic/")
                && !model.ends_with(":batch") =>
        {
            to(Wire::Anthropic, "https://openrouter.ai/api")
        }
        "openrouter" => to(Wire::Chat, "https://openrouter.ai/api/v1"),
        "fireworks" => match fireworks(model) {
            Wire::Chat => to(Wire::Chat, "https://api.fireworks.ai/inference/v1"),
            wire => to(wire, "https://api.fireworks.ai/inference"),
        },
        "opencode" | "opencode-go" => {
            let go = provider == "opencode-go";
            let wire = opencode(model, go);
            let path = match wire {
                Wire::Anthropic => "anthropic",
                Wire::Google => "google/v1beta",
                Wire::Chat | Wire::Responses => "openai/v1",
            };
            let root = if go { "inference/go" } else { "inference" };
            to(wire, &format!("https://opencode.ai/{root}/{path}"))
        }
        "cloudflare-workers-ai" => to(
            Wire::Chat,
            &format!(
                "https://api.cloudflare.com/client/v4/accounts/{}/ai/v1",
                var("CLOUDFLARE_ACCOUNT_ID")?
            ),
        ),
        "cloudflare-ai-gateway" => {
            let wire = match family(model) {
                wire @ (Wire::Anthropic | Wire::Responses) if !model.starts_with("workers-ai/") => {
                    wire
                }
                _ => Wire::Chat,
            };
            let path = match wire {
                Wire::Anthropic => "anthropic",
                Wire::Responses => "openai",
                _ => "compat",
            };
            to(
                wire,
                &format!(
                    "https://gateway.ai.cloudflare.com/v1/{}/{}/{path}",
                    var("CLOUDFLARE_ACCOUNT_ID")?,
                    var("CLOUDFLARE_GATEWAY_ID")?
                ),
            )
        }
        _ => Err(format!("Unknown provider \"{provider}\".")),
    }
}

/// The dialect whose request quirks a provider shares. Paths are reset: every
/// base URL in [`route`] is the full prefix.
fn openai_dialect(provider: &str) -> openai::Dialect {
    let mut dialect = match provider {
        "openai" | "azure-openai-responses" => openai::OPENAI,
        "xai" => rig_core::providers::xai::DIALECT,
        "deepseek" => openai::DEEPSEEK,
        "mistral" => openai::MISTRAL,
        "groq" => openai::GROQ,
        "zai" | "zai-coding-cn" => openai::ZAI,
        "huggingface" => openai::HUGGINGFACE,
        "together" => openai::TOGETHER,
        "kimi-coding" => openai::MOONSHOT,
        "openrouter" => openai::OPENROUTER,
        "opencode" => openai::OPENCODE,
        "opencode-go" => openai::OPENCODE_GO,
        p if p.starts_with("xiaomi") => openai::XIAOMIMIMO,
        _ => openai::Dialect::gateway("openai-compatible", "", ""),
    };
    dialect.quirks.completion_path = "/chat/completions";
    dialect.quirks.responses.path = "/responses";
    // A self-hosted server may take no credential at all.
    dialect.quirks.auth = match provider {
        "azure-openai-responses" => openai::Auth::ApiKeyHeader,
        _ => openai::Auth::OptionalBearer,
    };
    dialect
}

fn messages_dialect(provider: &str) -> messages::Dialect {
    match provider {
        "anthropic" => messages::ANTHROPIC,
        "minimax" | "minimax-cn" => messages::MINIMAX,
        "opencode" => messages::OPENCODE,
        "opencode-go" => messages::OPENCODE_GO,
        _ => messages::Dialect {
            name: "anthropic-compatible",
            ..messages::MINIMAX
        },
    }
}

/// A model ready to be called, and what its requests must state.
#[derive(Clone)]
pub struct Brain {
    pub model: DynModel<Completion>,
    pub name: String,
    /// `None` leaves reasoning to the provider: the model is not known to
    /// take the option, and a server that does not would refuse the request.
    pub effort: Option<Effort>,
    pub max_tokens: Option<u64>,
}

/// Anthropic's wire must state an output limit. Used for a model Rig has no
/// published limit for.
const FALLBACK_MAX_TOKENS: u64 = 32_000;

pub fn connect(provider: &str, model: &str, key: &str, route: &Route, http: Client) -> Brain {
    let base = route.base_url.as_str();
    let mut max_tokens = None;
    let erased: DynModel<Completion> = match route.wire {
        Wire::Chat | Wire::Responses => {
            let client = openai::OpenAIConfig::with_key(&openai_dialect(provider), key)
                .with_base_url(base)
                .connect(http);
            if route.wire == Wire::Chat {
                client.chat(model).into()
            } else {
                client.responses(model).into()
            }
        }
        Wire::Anthropic => {
            let config = messages::AnthropicConfig::with_key(&messages_dialect(provider), key)
                .with_base_url(base);
            let mut wire = config.connect(http).completion(model);
            wire.wire = wire.wire.with_prompt_caching();
            if provider != "anthropic" || wire.wire.default_max_tokens.is_none() {
                max_tokens = Some(FALLBACK_MAX_TOKENS);
            }
            wire.into()
        }
        // Rig's paths start at the API version.
        Wire::Google => GeminiConfig::new(key)
            .with_base_url(base.strip_suffix("/v1beta").unwrap_or(base))
            .connect(http)
            .completion(model)
            .into(),
    };
    // pi's default thinking level, for models that have one.
    let effort = erased.spec().map(|_| Effort::Medium);
    Brain {
        model: erased,
        name: model.to_string(),
        effort,
        max_tokens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(provider: &str, model: &str) -> (Wire, String) {
        let env = BTreeMap::from([
            ("CLOUDFLARE_ACCOUNT_ID".to_string(), "acc".to_string()),
            ("CLOUDFLARE_GATEWAY_ID".to_string(), "gw".to_string()),
            ("AZURE_OPENAI_RESOURCE_NAME".to_string(), "res".to_string()),
        ]);
        let r = route(provider, model, None, &env).unwrap();
        (r.wire, r.base_url)
    }

    #[test]
    fn every_catalogued_provider_has_a_route() {
        for (id, _) in crate::turn::pi::PI_PROVIDER_ENV {
            let env = BTreeMap::from(
                [
                    "CLOUDFLARE_ACCOUNT_ID",
                    "CLOUDFLARE_GATEWAY_ID",
                    "AZURE_OPENAI_RESOURCE_NAME",
                ]
                .map(|k| (k.to_string(), "x".to_string())),
            );
            let base = Some("http://127.0.0.1:11434/v1");
            assert!(route(id, "some-model", base, &env).is_ok(), "{id}");
        }
        assert_eq!(
            route("nope", "m", None, &BTreeMap::new()).unwrap_err(),
            "Unknown provider \"nope\"."
        );
    }

    #[test]
    fn gateways_pick_the_protocol_by_model() {
        let zen = "https://opencode.ai/inference";
        for (provider, model, wire, base) in [
            (
                "opencode",
                "claude-opus-5-5",
                Wire::Anthropic,
                format!("{zen}/anthropic"),
            ),
            (
                "opencode",
                "gemini-4-neon",
                Wire::Google,
                format!("{zen}/google/v1beta"),
            ),
            (
                "opencode",
                "gpt-6-sol",
                Wire::Responses,
                format!("{zen}/openai/v1"),
            ),
            (
                "opencode",
                "qwen3.8-max",
                Wire::Chat,
                format!("{zen}/openai/v1"),
            ),
            (
                "opencode",
                "qwen3.8-flash",
                Wire::Anthropic,
                format!("{zen}/anthropic"),
            ),
            (
                "opencode-go",
                "qwen3.8-max",
                Wire::Anthropic,
                format!("{zen}/go/anthropic"),
            ),
            (
                "opencode-go",
                "minimax-m3",
                Wire::Anthropic,
                format!("{zen}/go/anthropic"),
            ),
            (
                "opencode-go",
                "minimax-m3.1-flash",
                Wire::Chat,
                format!("{zen}/go/openai/v1"),
            ),
            (
                "openrouter",
                "~anthropic/claude-opus-latest",
                Wire::Anthropic,
                "https://openrouter.ai/api".into(),
            ),
            (
                "openrouter",
                "anthropic/claude-opus-5:batch",
                Wire::Chat,
                "https://openrouter.ai/api/v1".into(),
            ),
            (
                "openrouter",
                "openai/gpt-6-sol",
                Wire::Chat,
                "https://openrouter.ai/api/v1".into(),
            ),
            (
                "fireworks",
                "accounts/fireworks/models/kimi-k3",
                Wire::Chat,
                "https://api.fireworks.ai/inference/v1".into(),
            ),
            (
                "fireworks",
                "accounts/fireworks/routers/kimi-latest",
                Wire::Anthropic,
                "https://api.fireworks.ai/inference".into(),
            ),
            (
                "cloudflare-ai-gateway",
                "workers-ai/@cf/openai/gpt-oss-20b",
                Wire::Chat,
                "https://gateway.ai.cloudflare.com/v1/acc/gw/compat".into(),
            ),
            (
                "cloudflare-ai-gateway",
                "o4-mini",
                Wire::Responses,
                "https://gateway.ai.cloudflare.com/v1/acc/gw/openai".into(),
            ),
            (
                "azure-openai-responses",
                "gpt-6-sol",
                Wire::Responses,
                "https://res.openai.azure.com/openai/v1".into(),
            ),
        ] {
            assert_eq!(at(provider, model), (wire, base), "{provider} {model}");
        }
    }

    #[test]
    fn a_custom_endpoint_needs_an_address() {
        let none = BTreeMap::new();
        let r = route("openai-compatible", "m", Some("http://box:1234/v1"), &none).unwrap();
        assert_eq!(
            (r.wire, r.base_url.as_str()),
            (Wire::Chat, "http://box:1234/v1")
        );
        let err = route("openai-compatible", "m", None, &none).unwrap_err();
        assert!(err.contains("no base URL configured"), "{err}");
        let err = route("cloudflare-workers-ai", "m", None, &none).unwrap_err();
        assert!(err.contains("CLOUDFLARE_ACCOUNT_ID"), "{err}");
    }
}
