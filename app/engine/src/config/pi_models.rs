//! Model catalogue parsing and capability checks (`src/lib/piModels.ts`).
//!
//! `pi --list-models` prints a fixed-width table (provider · model · context ·
//! max-out · thinking · images); we parse it by position and reduce it to what
//! the wizard needs: the `provider/model` identity and the image capability.
//!
//! Ported here: [`parse_pi_models`], the static [`PI_PROVIDER_CATALOG`] (Pi's
//! provider docs, including the two custom providers), [`provider_choices`]
//! (catalogue ∪ live), [`merge_models`], [`models_for_provider`],
//! [`provider_env_var`], [`model_id`], [`find_model`], [`primary_is_multimodal`],
//! and [`list_pi_models`] with the injectable [`PiModelsRunner`] seam and its
//! [`ProcessPiModelsRunner`] default. Unrouted: the wizard and the harness
//! spawn-time refresh call these once the native pi invoke lands.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};

/// One row from `pi --list-models`, reduced to what the wizard needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiModel {
    /// Provider column, e.g. "openai", "openrouter", "deepseek".
    pub provider: String,
    /// Bare model name as printed, e.g. "gpt-5.2" or
    /// "~anthropic/claude-opus-latest" (the `~` is preserved verbatim because
    /// that is the string `pi --model` accepts).
    pub model: String,
    /// Whether the model accepts image input (`images` column = yes).
    pub supports_images: bool,
}

/// The header row we expect from `pi --list-models`. Used to locate the start
/// of the table and to defend against pi changing its output shape: if we
/// never see this header, we return [] rather than mis-parsing arbitrary
/// lines.
const HEADER_TOKENS: [&str; 6] = [
    "provider", "model", "context", "max-out", "thinking", "images",
];

fn is_header_line(line: &str) -> bool {
    let cols: Vec<&str> = line.split_whitespace().collect();
    HEADER_TOKENS
        .iter()
        .enumerate()
        .all(|(i, t)| cols.get(i).copied() == Some(*t))
}

/// Parse the raw stdout of `pi --list-models` into structured rows.
///
/// Resilient to a banner before the header, blank lines, variable run-length
/// whitespace between columns and a missing/extra trailing column (we read by
/// position from the left and treat the LAST whitespace-delimited token as
/// `images`). Returns [] if the header is never found.
pub fn parse_pi_models(stdout: &str) -> Vec<PiModel> {
    let lines: Vec<&str> = stdout
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let Some(header_idx) = lines.iter().position(|l| is_header_line(l)) else {
        return Vec::new();
    };

    let mut models = Vec::new();
    for raw in &lines[header_idx + 1..] {
        if raw.trim().is_empty() {
            continue;
        }
        let cols: Vec<&str> = raw.split_whitespace().collect();
        if cols.len() < HEADER_TOKENS.len() {
            continue;
        }
        let provider = cols[0];
        let model = cols[1];
        let images_col = cols[cols.len() - 1];
        models.push(PiModel {
            provider: provider.to_string(),
            model: model.to_string(),
            supports_images: images_col.to_lowercase() == "yes",
        });
    }
    models
}

/// Result of one `--list-models` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiModelsOutput {
    pub exit_code: i32,
    pub stdout: String,
}

/// Injectable runner so tests drive parsing/branching without a real `pi` on
/// PATH (mirrors `SystemctlRunner`). `bin` is a host pi binary path, or the
/// embedded engine's argv prefix (`[<phantombot>, "__pi"]`). `extra_env` is
/// MERGED over the process env — used to hand Pi a just-entered key via its
/// native provider var so the refreshed list includes that provider.
pub trait PiModelsRunner {
    fn run(
        &mut self,
        bin: &[&str],
        extra_env: Option<&BTreeMap<String, String>>,
    ) -> Result<PiModelsOutput, String>;
}

/// The real `pi --list-models` runner: merges the current process env with
/// `extra_env`, puts an absolute command's own directory on PATH (the shebang
/// `env node` lookup needs it, `withCommandDirOnPath`), and reads stdout.
pub struct ProcessPiModelsRunner;

impl PiModelsRunner for ProcessPiModelsRunner {
    fn run(
        &mut self,
        bin: &[&str],
        extra_env: Option<&BTreeMap<String, String>>,
    ) -> Result<PiModelsOutput, String> {
        let Some(first) = bin.first() else {
            return Err("empty command".into());
        };
        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        if let Some(extra) = extra_env {
            for (k, v) in extra {
                env.insert(k.clone(), v.clone());
            }
        }
        let env = with_command_dir_on_path(first, env);

        let mut cmd = Command::new(first);
        cmd.args(&bin[1..]);
        cmd.arg("--list-models");
        cmd.env_clear();
        for (k, v) in &env {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let output = cmd.output().map_err(|e| format!("spawn failed: {e}"))?;
        Ok(PiModelsOutput {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        })
    }
}

/// `withCommandDirOnPath`: prepend an ABSOLUTE binary's own directory to PATH
/// when it is not already present. A bare command name is left alone
/// (`dirname("pi")` is "." which must never be injected).
pub fn with_command_dir_on_path(
    bin: &str,
    mut env: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    if !Path::new(bin).is_absolute() {
        return env;
    }
    let Some(dir) = Path::new(bin)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
    else {
        return env;
    };
    let dir = if dir.is_empty() { "/".to_string() } else { dir };

    let sep = if cfg!(windows) { ';' } else { ':' };
    let key = if cfg!(windows) {
        env.keys()
            .find(|k| k.eq_ignore_ascii_case("PATH"))
            .cloned()
            .unwrap_or_else(|| "PATH".to_string())
    } else {
        "PATH".to_string()
    };
    let current = env.get(&key).cloned().unwrap_or_default();
    if current.split(sep).any(|entry| entry == dir) {
        return env;
    }
    let next = if current.is_empty() {
        dir
    } else {
        format!("{dir}{sep}{current}")
    };
    env.insert(key, next);
    env
}

/// Spawns `pi --list-models` and returns parsed rows. Returns [] on non-zero
/// exit, spawn failure or unparseable output — the wizard then falls back to
/// free-text model entry.
pub fn list_pi_models(
    bin: &[&str],
    runner: &mut dyn PiModelsRunner,
    extra_env: Option<&BTreeMap<String, String>>,
) -> Vec<PiModel> {
    match runner.run(bin, extra_env) {
        Ok(out) if out.exit_code == 0 => parse_pi_models(&out.stdout),
        _ => Vec::new(),
    }
}

/// A provider the operator can pick in the wizard (static catalogue entry).
///
/// `id` is what `pi --provider` expects (Pi's `auth.json` key, also the
/// `provider` column of `pi --list-models`). `env_var` is the provider's
/// NATIVE env var (e.g. `OPENROUTER_API_KEY`), needed because
/// `pi --list-models` reads auth only from its auth store and native env
/// vars; for the two custom providers it is the var their `models.json` entry
/// interpolates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PiProviderCatalogEntry {
    pub id: &'static str,
    pub label: &'static str,
    pub env_var: &'static str,
}

/// The STATIC provider catalogue, transcribed from Pi's `docs/providers.md`,
/// plus the two bring-your-own-endpoint providers (`openai-compatible`,
/// `phantomops` — issue #694) last, because their endpoint is not known to Pi
/// up front. Keep in sync when Pi adds providers; a missing one still shows
/// up if Pi lists models for it, and the picker accepts any id.
pub const PI_PROVIDER_CATALOG: &[PiProviderCatalogEntry] = &[
    PiProviderCatalogEntry {
        id: "anthropic",
        label: "Anthropic",
        env_var: "ANTHROPIC_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "ant-ling",
        label: "Ant Ling",
        env_var: "ANT_LING_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "azure-openai-responses",
        label: "Azure OpenAI Responses",
        env_var: "AZURE_OPENAI_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "openai",
        label: "OpenAI",
        env_var: "OPENAI_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "deepseek",
        label: "DeepSeek",
        env_var: "DEEPSEEK_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "nvidia",
        label: "NVIDIA NIM",
        env_var: "NVIDIA_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "google",
        label: "Google Gemini",
        env_var: "GEMINI_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "mistral",
        label: "Mistral",
        env_var: "MISTRAL_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "groq",
        label: "Groq",
        env_var: "GROQ_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "cerebras",
        label: "Cerebras",
        env_var: "CEREBRAS_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "cloudflare-ai-gateway",
        label: "Cloudflare AI Gateway",
        env_var: "CLOUDFLARE_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "cloudflare-workers-ai",
        label: "Cloudflare Workers AI",
        env_var: "CLOUDFLARE_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "xai",
        label: "xAI",
        env_var: "XAI_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "openrouter",
        label: "OpenRouter",
        env_var: "OPENROUTER_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "vercel-ai-gateway",
        label: "Vercel AI Gateway",
        env_var: "AI_GATEWAY_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "zai",
        label: "ZAI Coding Plan (Global)",
        env_var: "ZAI_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "zai-coding-cn",
        label: "ZAI Coding Plan (China)",
        env_var: "ZAI_CODING_CN_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "opencode",
        label: "OpenCode Zen",
        env_var: "OPENCODE_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "opencode-go",
        label: "OpenCode Go",
        env_var: "OPENCODE_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "huggingface",
        label: "Hugging Face",
        env_var: "HF_TOKEN",
    },
    PiProviderCatalogEntry {
        id: "fireworks",
        label: "Fireworks",
        env_var: "FIREWORKS_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "together",
        label: "Together AI",
        env_var: "TOGETHER_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "kimi-coding",
        label: "Kimi For Coding",
        env_var: "KIMI_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "minimax",
        label: "MiniMax",
        env_var: "MINIMAX_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "minimax-cn",
        label: "MiniMax (China)",
        env_var: "MINIMAX_CN_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "xiaomi",
        label: "Xiaomi MiMo",
        env_var: "XIAOMI_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "xiaomi-token-plan-cn",
        label: "Xiaomi MiMo Token Plan (China)",
        env_var: "XIAOMI_TOKEN_PLAN_CN_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "xiaomi-token-plan-ams",
        label: "Xiaomi MiMo Token Plan (Amsterdam)",
        env_var: "XIAOMI_TOKEN_PLAN_AMS_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "xiaomi-token-plan-sgp",
        label: "Xiaomi MiMo Token Plan (Singapore)",
        env_var: "XIAOMI_TOKEN_PLAN_SGP_API_KEY",
    },
    // CUSTOM_PROVIDERS (issue #694), last: their endpoint comes from models.json.
    PiProviderCatalogEntry {
        id: "openai-compatible",
        label: "OpenAI-Compatible (self-hosted)",
        env_var: "OPENAI_COMPATIBLE_API_KEY",
    },
    PiProviderCatalogEntry {
        id: "phantomops",
        label: "PhantomOps",
        env_var: "PHANTOOPS_API_KEY",
    },
];

/// One provider picker option: the static catalogue UNIONED with every
/// provider `pi --list-models` actually reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiProviderChoice {
    pub id: String,
    pub label: String,
    /// Whether `pi --list-models` currently returns models for this provider.
    pub has_models: bool,
}

/// JS `String.prototype.localeCompare` order for the catalogue's labels
/// (case-insensitive first, raw tie-break).
fn label_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

/// The provider picker's options: the static catalogue UNIONED with every
/// provider `pi --list-models` reported. Providers Pi already has models for
/// come FIRST (label-sorted), then the rest of the catalogue label-sorted;
/// a live provider missing from the catalogue is labelled by its bare id.
pub fn provider_choices(models: &[PiModel]) -> Vec<PiProviderChoice> {
    let live: BTreeSet<&str> = models.iter().map(|m| m.provider.as_str()).collect();
    let known: BTreeMap<&str, &str> = PI_PROVIDER_CATALOG
        .iter()
        .map(|p| (p.id, p.label))
        .collect();
    let ids: BTreeSet<&str> = known.keys().copied().chain(live.iter().copied()).collect();
    let all: Vec<PiProviderChoice> = ids
        .into_iter()
        .map(|id| PiProviderChoice {
            id: id.to_string(),
            label: known.get(id).copied().unwrap_or(id).to_string(),
            has_models: live.contains(id),
        })
        .collect();
    let mut keyed: Vec<PiProviderChoice> = all.iter().filter(|p| p.has_models).cloned().collect();
    let mut unkeyed: Vec<PiProviderChoice> =
        all.iter().filter(|p| !p.has_models).cloned().collect();
    keyed.sort_by(|a, b| label_cmp(&a.label, &b.label));
    unkeyed.sort_by(|a, b| label_cmp(&a.label, &b.label));
    keyed.extend(unkeyed);
    keyed
}

/// Merge two lists of models, deduplicating by `provider/model`. Models in
/// `fresh` appear first.
pub fn merge_models(existing: &[PiModel], fresh: &[PiModel]) -> Vec<PiModel> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut res = Vec::new();
    for m in fresh.iter().chain(existing.iter()) {
        let key = format!("{}/{}", m.provider, m.model);
        if seen.insert(key) {
            res.push(m.clone());
        }
    }
    res
}

/// Narrow a catalogue to one provider; `None` keeps everything ("(none) — Pi's
/// own default").
pub fn models_for_provider(provider: Option<&str>, models: &[PiModel]) -> Vec<PiModel> {
    match provider {
        Some(p) => models.iter().filter(|m| m.provider == p).cloned().collect(),
        None => models.to_vec(),
    }
}

/// The provider's native API-key env var, or `None` if we don't know one.
pub fn provider_env_var(provider_id: &str) -> Option<&'static str> {
    PI_PROVIDER_CATALOG
        .iter()
        .find(|p| p.id == provider_id)
        .map(|p| p.env_var)
}

/// The string `pi --model` expects (the bare model name as printed).
pub fn model_id(m: &PiModel) -> &str {
    &m.model
}

/// Look up a model by the id the wizard stored (bare model name). `None` when
/// the model is no longer offered (e.g. provider key removed).
pub fn find_model<'a>(models: &'a [PiModel], id: &str) -> Option<&'a PiModel> {
    models.iter().find(|m| m.model == id)
}

/// THE key routing decision: does the chosen primary model accept images?
/// Conservative on an unknown model (`false`), so the image model is still
/// offered rather than silently losing vision.
pub fn primary_is_multimodal(models: &[PiModel], primary_id: &str) -> bool {
    find_model(models, primary_id)
        .map(|m| m.supports_images)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A trimmed but faithful sample of real `pi --list-models` output: a
    /// banner line before the header, blank lines, the `~`-prefixed
    /// openrouter aliases, and a mix of yes/no in the images column.
    const SAMPLE: &str = "pi 0.79.1

provider    model                          context  max-out  thinking  images
deepseek    deepseek-v4-flash              1M       384K     yes       no
openai      gpt-4                          8.2K     8.2K     no        no
openai      gpt-5.2                        400K     128K     yes       yes
openrouter  ~anthropic/claude-opus-latest  1M       128K     yes       yes
openrouter  amazon/nova-micro-v1           128K     5.1K     no        no
";

    struct ScriptedRunner {
        output: Result<PiModelsOutput, String>,
        seen_bin: Option<Vec<String>>,
        seen_env: Option<Option<BTreeMap<String, String>>>,
    }

    impl ScriptedRunner {
        fn new(output: Result<PiModelsOutput, String>) -> Self {
            ScriptedRunner {
                output,
                seen_bin: None,
                seen_env: None,
            }
        }
    }

    impl PiModelsRunner for ScriptedRunner {
        fn run(
            &mut self,
            bin: &[&str],
            extra_env: Option<&BTreeMap<String, String>>,
        ) -> Result<PiModelsOutput, String> {
            self.seen_bin = Some(bin.iter().map(|s| s.to_string()).collect());
            self.seen_env = Some(extra_env.cloned());
            self.output.clone()
        }
    }

    fn sample_models() -> Vec<PiModel> {
        parse_pi_models(SAMPLE)
    }

    #[test]
    fn parses_provider_model_and_image_capability() {
        let models = parse_pi_models(SAMPLE);
        assert_eq!(models.len(), 5);
        assert_eq!(
            models[0],
            PiModel {
                provider: "deepseek".into(),
                model: "deepseek-v4-flash".into(),
                supports_images: false,
            }
        );
        let gpt = find_model(&models, "gpt-5.2").unwrap();
        assert!(gpt.supports_images);
    }

    #[test]
    fn preserves_the_tilde_prefix_on_openrouter_aliases() {
        let models = sample_models();
        let opus = find_model(&models, "~anthropic/claude-opus-latest").unwrap();
        assert!(opus.supports_images);
    }

    #[test]
    fn reads_the_images_column_positionally_from_the_right() {
        let models = sample_models();
        assert!(!find_model(&models, "gpt-4").unwrap().supports_images);
        assert!(
            !find_model(&models, "amazon/nova-micro-v1")
                .unwrap()
                .supports_images
        );
    }

    #[test]
    fn returns_empty_when_the_header_is_absent() {
        assert!(parse_pi_models("some unrelated\noutput\n").is_empty());
        assert!(parse_pi_models("").is_empty());
    }

    #[test]
    fn skips_blank_lines_and_short_or_wrapped_rows() {
        let text = "provider model context max-out thinking images\n\
                    openai gpt-5.2 400K 128K yes yes\n\
                    \n\
                    wrapped-continuation\n";
        let models = parse_pi_models(text);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model, "gpt-5.2");
    }

    #[test]
    fn handles_crlf_line_endings() {
        let text = "provider model context max-out thinking images\r\n\
                    openai gpt-5.2 400K 128K yes yes\r\n";
        let models = parse_pi_models(text);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].provider, "openai");
    }

    #[test]
    fn primary_is_multimodal_true_for_images_false_for_text_and_unknown() {
        let models = sample_models();
        assert!(primary_is_multimodal(&models, "gpt-5.2"));
        assert!(!primary_is_multimodal(&models, "gpt-4"));
        assert!(!primary_is_multimodal(&models, "not-a-real-model"));
    }

    #[test]
    fn list_pi_models_parses_via_an_injected_runner() {
        let mut runner = ScriptedRunner::new(Ok(PiModelsOutput {
            exit_code: 0,
            stdout: SAMPLE.into(),
        }));
        let models = list_pi_models(&["pi"], &mut runner, None);
        assert_eq!(models.len(), 5);
        assert!(find_model(&models, "gpt-5.2").unwrap().supports_images);
        assert_eq!(runner.seen_bin, Some(vec!["pi".to_string()]));
    }

    #[test]
    fn list_pi_models_returns_empty_on_non_zero_exit() {
        let mut runner = ScriptedRunner::new(Ok(PiModelsOutput {
            exit_code: 1,
            stdout: SAMPLE.into(),
        }));
        assert!(list_pi_models(&["pi"], &mut runner, None).is_empty());
    }

    #[test]
    fn list_pi_models_returns_empty_when_the_runner_fails() {
        let mut runner = ScriptedRunner::new(Err("ENOENT".into()));
        assert!(list_pi_models(&["pi"], &mut runner, None).is_empty());
    }

    #[test]
    fn list_pi_models_passes_extra_env_through() {
        let mut runner = ScriptedRunner::new(Ok(PiModelsOutput {
            exit_code: 0,
            stdout: SAMPLE.into(),
        }));
        let extra: BTreeMap<String, String> =
            [("OPENROUTER_API_KEY".to_string(), "sk-test".to_string())]
                .into_iter()
                .collect();
        let _ = list_pi_models(&["pi"], &mut runner, Some(&extra));
        assert_eq!(runner.seen_env, Some(Some(extra)));
    }

    #[test]
    fn list_pi_models_passes_no_extra_env_when_not_supplied() {
        let mut runner = ScriptedRunner::new(Ok(PiModelsOutput {
            exit_code: 0,
            stdout: SAMPLE.into(),
        }));
        let _ = list_pi_models(&["pi"], &mut runner, None);
        assert_eq!(runner.seen_env, Some(None));
    }

    #[test]
    fn provider_choices_offer_the_full_catalog_on_a_fresh_install() {
        let choices = provider_choices(&[]);
        assert_eq!(choices.len(), PI_PROVIDER_CATALOG.len());
        assert!(choices.iter().any(|c| c.id == "openrouter"));
        assert!(choices.iter().any(|c| c.id == "anthropic"));
        assert!(choices.iter().all(|c| !c.has_models));
    }

    #[test]
    fn provider_choices_mark_providers_pi_has_models_for() {
        let choices = provider_choices(&sample_models());
        let mut keyed: Vec<&str> = choices
            .iter()
            .filter(|c| c.has_models)
            .map(|c| c.id.as_str())
            .collect();
        keyed.sort();
        assert_eq!(keyed, vec!["deepseek", "openai", "openrouter"]);
    }

    #[test]
    fn provider_choices_sort_keyed_first_then_the_rest_by_label() {
        let choices = provider_choices(&sample_models());
        let first_unkeyed = choices.iter().position(|c| !c.has_models).unwrap();
        assert!(choices[..first_unkeyed].iter().all(|c| c.has_models));
        assert!(choices[first_unkeyed..].iter().all(|c| !c.has_models));
        let top: Vec<&str> = choices[..3].iter().map(|c| c.label.as_str()).collect();
        assert_eq!(top, vec!["DeepSeek", "OpenAI", "OpenRouter"]);
    }

    #[test]
    fn provider_choices_include_live_providers_missing_from_the_catalog() {
        let choices = provider_choices(&[PiModel {
            provider: "some-new-provider".into(),
            model: "m1".into(),
            supports_images: false,
        }]);
        let found = choices
            .iter()
            .find(|c| c.id == "some-new-provider")
            .unwrap();
        assert_eq!(
            found,
            &PiProviderChoice {
                id: "some-new-provider".into(),
                label: "some-new-provider".into(),
                has_models: true,
            }
        );
    }

    #[test]
    fn provider_choices_never_duplicate_a_provider_that_is_both() {
        let choices = provider_choices(&sample_models());
        let ids: BTreeSet<&str> = choices.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids.len(), choices.len());
    }

    #[test]
    fn provider_env_var_maps_catalog_providers_to_their_native_var() {
        assert_eq!(provider_env_var("openrouter"), Some("OPENROUTER_API_KEY"));
        assert_eq!(provider_env_var("google"), Some("GEMINI_API_KEY"));
        assert_eq!(provider_env_var("huggingface"), Some("HF_TOKEN"));
        assert_eq!(provider_env_var("some-new-provider"), None);
    }

    #[test]
    fn custom_providers_expose_the_env_var_their_models_json_interpolates() {
        assert_eq!(
            provider_env_var("openai-compatible"),
            Some("OPENAI_COMPATIBLE_API_KEY")
        );
        assert_eq!(provider_env_var("phantomops"), Some("PHANTOOPS_API_KEY"));
    }

    #[test]
    fn provider_choices_offer_custom_providers_with_no_live_models() {
        let ids: Vec<String> = provider_choices(&[]).into_iter().map(|p| p.id).collect();
        assert!(ids.contains(&"openai-compatible".to_string()));
        assert!(ids.contains(&"phantomops".to_string()));
    }

    #[test]
    fn custom_providers_sort_with_the_rest_and_are_not_duplicated_once_live() {
        let choices = provider_choices(&[PiModel {
            provider: "phantomops".into(),
            model: "phantomops/auto".into(),
            supports_images: false,
        }]);
        let phantomops: Vec<&PiProviderChoice> =
            choices.iter().filter(|p| p.id == "phantomops").collect();
        assert_eq!(phantomops.len(), 1);
        assert_eq!(choices[0].id, "phantomops");
        assert!(choices[0].has_models);
    }

    #[test]
    fn merge_models_dedupes_by_provider_and_model_fresh_first() {
        let existing = sample_models();
        let fresh = vec![
            PiModel {
                provider: "openai".into(),
                model: "gpt-5.2".into(),
                supports_images: true,
            },
            PiModel {
                provider: "openai".into(),
                model: "gpt-6".into(),
                supports_images: true,
            },
        ];
        let merged = merge_models(&existing, &fresh);
        assert_eq!(merged.len(), existing.len() + 1);
        assert_eq!(merged[0].model, "gpt-5.2");
        assert_eq!(merged[1].model, "gpt-6");
        assert_eq!(merged[2].model, "deepseek-v4-flash");
    }

    #[test]
    fn models_for_provider_none_keeps_everything_and_some_filters() {
        let models = sample_models();
        assert_eq!(models_for_provider(None, &models), models);
        let openai = models_for_provider(Some("openai"), &models);
        assert_eq!(openai.len(), 2);
        assert!(openai.iter().all(|m| m.provider == "openai"));
        assert!(models_for_provider(Some("nope"), &models).is_empty());
    }

    #[test]
    fn model_id_is_the_bare_model_name() {
        let models = sample_models();
        assert_eq!(model_id(&models[0]), "deepseek-v4-flash");
        assert_eq!(model_id(find_model(&models, "gpt-4").unwrap()), "gpt-4");
    }

    #[test]
    fn catalog_env_vars_match_the_harness_provider_map() {
        let harness: BTreeMap<&str, &str> =
            crate::turn::pi::PI_PROVIDER_ENV.iter().copied().collect();
        let catalog: BTreeMap<&str, &str> = PI_PROVIDER_CATALOG
            .iter()
            .map(|p| (p.id, p.env_var))
            .collect();
        assert_eq!(catalog, harness);
    }

    #[test]
    fn with_command_dir_on_path_prepends_an_absolute_binarys_dir() {
        let env: BTreeMap<String, String> = [("PATH".to_string(), "/usr/bin:/bin".to_string())]
            .into_iter()
            .collect();
        let env = with_command_dir_on_path("/opt/node/bin/pi", env);
        assert_eq!(env.get("PATH").unwrap(), "/opt/node/bin:/usr/bin:/bin");
    }

    #[test]
    fn with_command_dir_on_path_leaves_a_bare_command_alone() {
        let env: BTreeMap<String, String> = [("PATH".to_string(), "/usr/bin".to_string())]
            .into_iter()
            .collect();
        assert_eq!(with_command_dir_on_path("pi", env.clone()), env);
    }

    #[test]
    fn with_command_dir_on_path_is_a_noop_when_the_dir_is_present() {
        let env: BTreeMap<String, String> =
            [("PATH".to_string(), "/opt/node/bin:/usr/bin".to_string())]
                .into_iter()
                .collect();
        assert_eq!(
            with_command_dir_on_path("/opt/node/bin/pi", env.clone()),
            env
        );
    }

    #[test]
    fn with_command_dir_on_path_sets_path_when_absent() {
        let env: BTreeMap<String, String> = BTreeMap::new();
        let env = with_command_dir_on_path("/opt/node/bin/pi", env);
        assert_eq!(env.get("PATH").unwrap(), "/opt/node/bin");
    }
}
