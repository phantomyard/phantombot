//! The `/status` reading, for the Doctor screen (`src/tui/status.ts`).
//!
//! `/status` and `doctor` answer two different questions — "what is this daemon
//! doing right now?" and "is this box healthy?" — and a user in the TUI has no
//! chat to type `/status` into. So the doctor screen carries both: the checks it
//! always ran, and the live subsystem probes `/status` prints.
//!
//! The probes themselves are NOT reimplemented: `gatherStatusProbes` is the same
//! function the slash command calls, so the two can never disagree about whether
//! Telegram answers. That module (`src/channels/statusProbes.ts`) is a later R8
//! slice; [`StatusProbeSource`] supplies its lines until it lands. Likewise the
//! config is passed in (`loadConfig` is the R1 loader port).

use crate::config::Config;
use crate::turn::chain::build_harness_chain;
use crate::version::VERSION;

/// Label/value pairs, in display order.
pub type StatusRows = Vec<(String, String)>;

/// The STATUS row label for the decision-model probe. PersonaDetail looks its
/// badge up BY THIS LABEL, so the two must never spell it out separately.
pub const DECISION_MODEL_STATUS_ROW: &str = "decision model";

/// `DEFAULT_UPDATE_CHANNEL` (`src/lib/githubReleases.ts`).
pub const DEFAULT_UPDATE_CHANNEL: &str = "stable";

/// `StatusProbeLines` (`src/channels/statusProbes.ts`): each line is omitted
/// when its subsystem is not configured — same rule as `/status`, so an absent
/// line means "not set up", never "broken".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StatusProbeLines {
    pub telegram: Option<String>,
    pub acp: Option<String>,
    pub memory: Option<String>,
    pub voice: Option<String>,
    pub dreaming: Option<String>,
    pub jev: Option<String>,
}

/// `gatherStatusProbes(config, persona, deps)` — `src/channels/statusProbes.ts`
/// is a later slice; the caller supplies the live probe lines.
pub trait StatusProbeSource {
    fn gather(&mut self, config: &Config, persona: &str) -> StatusProbeLines;
}

impl<F> StatusProbeSource for F
where
    F: FnMut(&Config, &str) -> StatusProbeLines,
{
    fn gather(&mut self, config: &Config, persona: &str) -> StatusProbeLines {
        self(config, persona)
    }
}

pub struct StatusInput<'a> {
    pub persona: &'a str,
    /// The persona's harness chain, as the settings screen already resolved it.
    pub chain: Option<&'a [String]>,
}

/// `gatherStatus`: the `/status` rows for the Doctor screen, in display order.
///
/// The harness chain and the per-harness models are built here, in the same
/// words `/status` prints them (issue #313's models line), rather than taken
/// from the caller — one reader, so the two screens cannot disagree.
pub fn gather_status(
    config: &Config,
    input: StatusInput<'_>,
    probes: &mut dyn StatusProbeSource,
) -> StatusRows {
    let probe_lines = probes.gather(config, input.persona);
    let channel = config
        .update_channel
        .clone()
        .unwrap_or_else(|| DEFAULT_UPDATE_CHANNEL.to_string());
    let mut rows: StatusRows = vec![
        (
            "phantom".to_string(),
            format!("{} · v{}", input.persona, VERSION),
        ),
        ("channel".to_string(), channel),
    ];

    // Imported on demand in TS: the harness graph at module scope delayed the
    // app's first render once already (see the note on the Brain row in App.tsx).
    let harnesses = build_harness_chain(config, &mut std::io::sink(), Some(input.persona));
    if !harnesses.is_empty() {
        let chain = harnesses
            .iter()
            .map(|h| {
                if h.available() {
                    h.id().to_string()
                } else {
                    format!("{} (unavailable)", h.id())
                }
            })
            .collect::<Vec<_>>()
            .join(" → ");
        rows.push(("chain".to_string(), chain));
        let model_parts: Vec<String> = harnesses
            .iter()
            .filter_map(|h| {
                h.model_info().map(|mi| {
                    let provider = mi
                        .provider
                        .as_deref()
                        .filter(|p| !p.is_empty())
                        .map(|p| format!(" ({p})"))
                        .unwrap_or_default();
                    format!("{}: {}{}", h.id(), mi.model, provider)
                })
            })
            .collect();
        if !model_parts.is_empty() {
            rows.push(("models".to_string(), model_parts.join(" | ")));
        }
    } else if let Some(chain) = input.chain.filter(|c| !c.is_empty()) {
        rows.push(("chain".to_string(), chain.join(" → ")));
    }

    // Each probe line is omitted when its subsystem is not configured — same
    // rule as /status, so an absent line means "not set up", never "broken".
    // JS truthiness: an empty string is omitted too.
    let mut push = |label: &str, line: Option<String>| {
        if let Some(line) = line.filter(|l| !l.is_empty()) {
            rows.push((label.to_string(), line));
        }
    };
    push("telegram", probe_lines.telegram);
    push("acp", probe_lines.acp);
    push("memory", probe_lines.memory);
    push("voice", probe_lines.voice);
    push(DECISION_MODEL_STATUS_ROW, probe_lines.jev);
    push("dreaming", probe_lines.dreaming);
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ClaudeHarness, Config, Harnesses, PiHarness, PiRouting};
    use std::collections::BTreeMap;

    fn base_config() -> Config {
        let dir = tempfile::tempdir().unwrap();
        Config {
            default_persona: "omar".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 300_000,
            harness_hard_timeout_ms: 3_600_000,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 30_000,
            personas_dir: dir.path().to_path_buf(),
            memory_db_path: dir.path().join("m.sqlite"),
            config_path: dir.path().join("config.toml"),
            harnesses: Harnesses {
                chain: Vec::new(),
                personas: None,
                own_bins: None,
                instances: None,
                claude: ClaudeHarness {
                    bin: "claude".into(),
                    model: "m".into(),
                    fallback_model: "fm".into(),
                },
                pi: PiHarness::default(),
                codex: None,
            },
            channels: serde_json::Value::Null,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: serde_json::Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: serde_json::Value::Null,
            jev: None,
            p2p: None,
        }
    }

    fn no_probes(_: &Config, _: &str) -> StatusProbeLines {
        StatusProbeLines::default()
    }

    fn rows(out: StatusRows) -> Vec<(String, String)> {
        out
    }

    #[test]
    fn base_rows_carry_persona_version_and_default_channel() {
        let config = base_config();
        let out = gather_status(
            &config,
            StatusInput {
                persona: "alice",
                chain: None,
            },
            &mut no_probes,
        );
        assert_eq!(
            rows(out),
            vec![
                ("phantom".to_string(), format!("alice · v{VERSION}")),
                ("channel".to_string(), "stable".to_string()),
            ]
        );
    }

    #[test]
    fn channel_uses_the_configured_update_channel_nullish() {
        let mut config = base_config();
        config.update_channel = Some("preview".into());
        let out = gather_status(
            &config,
            StatusInput {
                persona: "alice",
                chain: None,
            },
            &mut no_probes,
        );
        assert_eq!(out[1], ("channel".to_string(), "preview".to_string()));

        // `??` only falls back on None: an empty string is kept as-is.
        config.update_channel = Some(String::new());
        let out = gather_status(
            &config,
            StatusInput {
                persona: "alice",
                chain: None,
            },
            &mut no_probes,
        );
        assert_eq!(out[1], ("channel".to_string(), String::new()));
    }

    #[test]
    fn probe_lines_appear_in_status_order_and_skip_empty() {
        let config = base_config();
        let mut probes = |_: &Config, _: &str| StatusProbeLines {
            telegram: Some("@robbie_bot OK".into()),
            acp: None,
            memory: Some("okf active (local)".into()),
            voice: Some(String::new()),
            jev: Some("openrouter OK (judge on · router off)".into()),
            dreaming: Some("OK (nothing pending)".into()),
        };
        let out = gather_status(
            &config,
            StatusInput {
                persona: "alice",
                chain: None,
            },
            &mut probes,
        );
        let labels: Vec<&str> = out.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "phantom",
                "channel",
                "telegram",
                "memory",
                DECISION_MODEL_STATUS_ROW,
                "dreaming"
            ]
        );
        assert_eq!(out[2].1, "@robbie_bot OK");
        assert_eq!(out[3].1, "okf active (local)");
        assert_eq!(out[4].1, "openrouter OK (judge on · router off)");
        assert_eq!(out[5].1, "OK (nothing pending)");
    }

    #[test]
    fn harness_chain_marks_unavailable_and_models_carry_provider() {
        let mut config = base_config();
        config.harnesses.chain = vec!["claude".into(), "native".into()];
        config.harnesses.claude.bin = "/nonexistent/claude-bin".into();
        config.harnesses.pi = PiHarness {
            bin: "pi".into(),
            routing: Some(PiRouting {
                provider: Some("openai".into()),
                primary_model: Some("gpt-5".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let out = gather_status(
            &config,
            StatusInput {
                persona: "alice",
                chain: None,
            },
            &mut no_probes,
        );
        assert_eq!(
            out[2],
            (
                "chain".to_string(),
                "claude (unavailable) → native".to_string()
            )
        );
        assert_eq!(
            out[3],
            (
                "models".to_string(),
                "claude: m | native: gpt-5 (openai)".to_string()
            )
        );
    }

    #[test]
    fn empty_provider_has_no_parens_suffix() {
        let mut config = base_config();
        config.harnesses.chain = vec!["native".into()];
        config.harnesses.pi = PiHarness {
            bin: "pi".into(),
            routing: Some(PiRouting {
                provider: Some(String::new()),
                primary_model: Some("gpt-5".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let out = gather_status(
            &config,
            StatusInput {
                persona: "alice",
                chain: None,
            },
            &mut no_probes,
        );
        assert_eq!(out[3], ("models".to_string(), "native: gpt-5".to_string()));
    }

    #[test]
    fn falls_back_to_the_callers_chain_when_no_harnesses_are_configured() {
        let config = base_config();
        let chain = vec!["claude".to_string(), "codex".to_string()];
        let out = gather_status(
            &config,
            StatusInput {
                persona: "alice",
                chain: Some(&chain),
            },
            &mut no_probes,
        );
        assert_eq!(out[2], ("chain".to_string(), "claude → codex".to_string()));
        assert!(!out.iter().any(|(l, _)| l == "models"));

        // An empty fallback chain adds no chain row at all.
        let empty: Vec<String> = Vec::new();
        let out = gather_status(
            &config,
            StatusInput {
                persona: "alice",
                chain: Some(&empty),
            },
            &mut no_probes,
        );
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn chain_id_overrides_use_the_personas_chain() {
        let mut config = base_config();
        config.harnesses.chain = vec!["codex".into()];
        let mut personas = BTreeMap::new();
        personas.insert("alice".to_string(), vec!["native".to_string()]);
        config.harnesses.personas = Some(personas);
        config.harnesses.pi = PiHarness {
            bin: "pi".into(),
            ..Default::default()
        };
        let out = gather_status(
            &config,
            StatusInput {
                persona: "alice",
                chain: None,
            },
            &mut no_probes,
        );
        assert_eq!(out[2], ("chain".to_string(), "native".to_string()));
    }

    #[test]
    fn unknown_chain_ids_are_skipped_and_fall_back_to_the_caller_chain() {
        let mut config = base_config();
        config.harnesses.chain = vec!["bogus".into()];
        let chain = vec!["claude".to_string()];
        let out = gather_status(
            &config,
            StatusInput {
                persona: "alice",
                chain: Some(&chain),
            },
            &mut no_probes,
        );
        assert_eq!(out[2], ("chain".to_string(), "claude".to_string()));
    }
}
