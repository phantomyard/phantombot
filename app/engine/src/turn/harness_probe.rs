//! One-shot harness smoke test — "does this brain actually answer?"
//! (`src/lib/harnessProbe.ts`).
//!
//! Used by the first-run wizard's Brain step: after the user picks a primary,
//! the wizard offers to send one real prompt through the real harness adapter
//! and only counts the brain as configured when a reply comes back. This is
//! deliberately the REAL path — the same harness classes the daemon turns run
//! — so a probe that passes means a turn will run, not merely that a binary
//! exists on PATH.
//!
//! The probe turn is maximally restricted: zero tools, zero MCP servers, a
//! one-line system prompt, and tight timeouts. It exists to prove auth +
//! model + network, nothing else.

use std::sync::Arc;

use crate::config::harness_availability::{
    apply_resolved_harness_bins, resolve_harness_availability, HarnessAvailability,
};
use crate::config::Config;
use crate::js;
use crate::turn::chain::build_harness;
use crate::turn::harness::{Harness, HarnessChunk, HarnessRequest, ToolsMode};

/// The user message the probe sends.
pub const PROBE_PROMPT: &str = "Reply with exactly the word: ready";

/// The one-line system prompt the probe turn runs under.
pub const PROBE_SYSTEM_PROMPT: &str =
    "You are a connectivity test. Follow the user's one instruction exactly.";

/// Tight walls: a probe that cannot answer in two minutes is a failure, and
/// idle silence past 30s already means something is wrong.
pub const PROBE_IDLE_TIMEOUT_MS: u64 = 30_000;
pub const PROBE_HARD_TIMEOUT_MS: u64 = 120_000;
pub const PROBE_STARTUP_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub ok: bool,
    /// On failure: the harness's own error (plus stderr tail). On success: the reply.
    pub detail: String,
}

impl ProbeResult {
    fn fail(detail: impl Into<String>) -> Self {
        Self {
            ok: false,
            detail: detail.into(),
        }
    }
}

/// JS `s.slice(0, max)` in UTF-16 code units; a split surrogate pair drops the
/// dangling half.
fn utf16_slice(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for c in s.chars() {
        let n = c.len_utf16();
        if units + n > max {
            break;
        }
        out.push(c);
        units += n;
    }
    out
}

/// Run the probe request through an already-constructed harness.
pub fn probe_stream(harness: &dyn Harness, persona: Option<&str>) -> ProbeResult {
    let req = HarnessRequest {
        system_prompt: PROBE_SYSTEM_PROMPT.to_string(),
        user_message: PROBE_PROMPT.to_string(),
        persona: persona.map(str::to_string),
        idle_timeout_ms: PROBE_IDLE_TIMEOUT_MS,
        hard_timeout_ms: Some(PROBE_HARD_TIMEOUT_MS),
        startup_timeout_ms: Some(PROBE_STARTUP_TIMEOUT_MS),
        tools_mode: Some(ToolsMode::None),
        mcp_none: true,
        ..Default::default()
    };
    for chunk in harness.invoke(req) {
        match chunk {
            HarnessChunk::Done { final_text, .. } => {
                let text = js::trim(&final_text);
                if text.is_empty() {
                    return ProbeResult::fail("harness exited cleanly but returned an empty reply");
                }
                let first = text.split('\n').next().unwrap_or("");
                return ProbeResult {
                    ok: true,
                    detail: utf16_slice(first, 120),
                };
            }
            HarnessChunk::Error(e) => {
                let tail = if e.stderr_tail.is_empty() {
                    String::new()
                } else {
                    let start = e.stderr_tail.len().saturating_sub(3);
                    format!("\n{}", e.stderr_tail[start..].join("\n"))
                };
                return ProbeResult::fail(format!("{}{}", e.error, tail));
            }
            // text/heartbeat/progress: liveness only — the done/error chunk decides.
            _ => {}
        }
    }
    ProbeResult::fail("harness stream ended without a reply")
}

type ResolveFn<'a> = &'a dyn Fn(&Config, &str, &str) -> Option<HarnessAvailability>;
type BuildFn<'a> = &'a dyn Fn(&Config, &str) -> Option<Arc<dyn Harness>>;

/// [`probe_harness`] with injected availability resolution and harness
/// construction (tests).
pub fn probe_harness_with(
    config: &Config,
    id: &str,
    path_env: &str,
    resolve: ResolveFn<'_>,
    build: BuildFn<'_>,
) -> ProbeResult {
    // Resolve the bin against the live filesystem first — same safety nets the
    // daemon uses (harnessSearchPath sweep, absolute-bin retry), so the probe is
    // never a weaker detector than a real turn. The probed harness need not be
    // in the persona's current chain (the wizard probes BEFORE writing it), so
    // this resolves the one id directly instead of via the chain.
    let resolved = match resolve(config, id, path_env) {
        Some(r) if r.resolved.is_some() => r,
        _ => return ProbeResult::fail(format!("'{id}' is not on PATH")),
    };
    // Construct through the SAME builder a real turn uses (claude, codex,
    // native, pi-host, named instances), on the live-resolved binary.
    let next = apply_resolved_harness_bins(config, std::slice::from_ref(&resolved));
    let harness = match build(&next, id) {
        Some(h) => h,
        None => return ProbeResult::fail(format!("'{id}' is not a known harness")),
    };
    let persona = config
        .persona_layer
        .as_deref()
        .unwrap_or(&config.default_persona);
    probe_stream(harness.as_ref(), Some(persona))
}

/// `probeHarness({config, id})` — one real prompt through the chosen harness.
pub fn probe_harness(config: &Config, id: &str, path_env: &str) -> ProbeResult {
    probe_harness_with(
        config,
        id,
        path_env,
        &resolve_harness_availability,
        &build_harness,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::harness_availability::{HarnessSource, StateKey};
    use crate::config::{ClaudeHarness, CodexHarness, Harnesses};
    use crate::turn::harness::{HarnessError, HarnessModelInfo};
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Mutex;

    struct FakeHarness {
        id: String,
        chunks: Vec<HarnessChunk>,
        seen: Arc<Mutex<Option<HarnessRequest>>>,
    }

    impl Harness for FakeHarness {
        fn id(&self) -> &str {
            &self.id
        }
        fn model_info(&self) -> Option<HarnessModelInfo> {
            None
        }
        fn available(&self) -> bool {
            true
        }
        fn invoke(&self, req: HarnessRequest) -> crate::turn::harness::ChunkStream {
            *self.seen.lock().unwrap() = Some(req);
            let chunks = self.chunks.clone();
            Box::new(chunks.into_iter())
        }
    }

    fn config(persona_layer: Option<&str>, chain: &[&str]) -> Config {
        let mut instances = BTreeMap::new();
        instances.insert(
            "pi-primary".to_string(),
            crate::config::HarnessInstance {
                kind: "pi".into(),
                bin: "pi".into(),
                routing: None,
                max_old_space_mb: None,
            },
        );
        let harnesses = Harnesses {
            chain: chain.iter().map(|s| s.to_string()).collect(),
            personas: None,
            own_bins: None,
            instances: Some(instances),
            claude: ClaudeHarness {
                bin: "claude".into(),
                model: String::new(),
                fallback_model: String::new(),
            },
            pi: Default::default(),
            codex: Some(CodexHarness {
                bin: "codex".into(),
                model: String::new(),
            }),
        };
        Config {
            default_persona: "omar".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: persona_layer.map(str::to_string),
            harness_idle_timeout_ms: 0,
            harness_hard_timeout_ms: 0,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 0,
            personas_dir: PathBuf::from("/tmp/personas"),
            memory_db_path: PathBuf::from("/tmp/memory.sqlite"),
            config_path: PathBuf::from("/tmp/config.toml"),
            harnesses,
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

    fn resolved(id: &str, path: Option<&str>) -> HarnessAvailability {
        HarnessAvailability {
            id: id.to_string(),
            bin: id.to_string(),
            resolved: path.map(str::to_string),
            source: path.map(|_| HarnessSource::Path),
            state_key: StateKey::Id,
        }
    }

    fn run(
        chunks: Vec<HarnessChunk>,
        persona_layer: Option<&str>,
    ) -> (ProbeResult, Option<HarnessRequest>) {
        let seen = Arc::new(Mutex::new(None));
        let fake: Arc<dyn Harness> = Arc::new(FakeHarness {
            id: "claude".into(),
            chunks,
            seen: seen.clone(),
        });
        let cfg = config(persona_layer, &["claude"]);
        let result = probe_harness_with(
            &cfg,
            "claude",
            "",
            &|_, id, _| Some(resolved(id, Some("/usr/bin/claude"))),
            &|_, _| Some(fake.clone()),
        );
        let req = seen.lock().unwrap().clone();
        (result, req)
    }

    fn done(text: &str) -> HarnessChunk {
        HarnessChunk::Done {
            final_text: text.into(),
            final_segment: None,
            meta: serde_json::Map::new(),
        }
    }

    #[test]
    fn success_returns_first_line_trimmed() {
        let (r, req) = run(
            vec![HarnessChunk::Text("partial".into()), done("  ready  ")],
            None,
        );
        assert_eq!(
            r,
            ProbeResult {
                ok: true,
                detail: "ready".into()
            }
        );
        let req = req.unwrap();
        assert_eq!(req.system_prompt, PROBE_SYSTEM_PROMPT);
        assert_eq!(req.user_message, PROBE_PROMPT);
        assert_eq!(req.persona.as_deref(), Some("omar"));
        assert_eq!(req.idle_timeout_ms, 30_000);
        assert_eq!(req.hard_timeout_ms, Some(120_000));
        assert_eq!(req.startup_timeout_ms, Some(30_000));
        assert_eq!(req.tools_mode, Some(ToolsMode::None));
        assert!(req.mcp_none);
        assert!(req.history.is_empty());
    }

    #[test]
    fn success_takes_first_line_only_and_clips_at_120() {
        let (r, _) = run(vec![done("ready\nsecond line")], None);
        assert_eq!(r.detail, "ready");
        let long = "x".repeat(200);
        let (r, _) = run(vec![done(&long)], None);
        assert!(r.ok);
        assert_eq!(r.detail.chars().count(), 120);
        // A surrogate pair is never split.
        let emoji = "😀".repeat(70);
        let (r, _) = run(vec![done(&emoji)], None);
        assert_eq!(r.detail, "😀".repeat(60));
    }

    #[test]
    fn empty_reply_is_a_failure() {
        let (r, _) = run(vec![done("   \n ")], None);
        assert_eq!(
            r,
            ProbeResult {
                ok: false,
                detail: "harness exited cleanly but returned an empty reply".into()
            }
        );
    }

    #[test]
    fn error_chunk_carries_the_last_three_stderr_lines() {
        let chunks = vec![
            HarnessChunk::Heartbeat,
            HarnessChunk::Progress {
                note: "x".into(),
                tool: None,
            },
            HarnessChunk::Error(HarnessError {
                error: "boom".into(),
                stderr_tail: vec!["a".into(), "b".into(), "c".into(), "d".into()],
                ..Default::default()
            }),
        ];
        let (r, _) = run(chunks, None);
        assert_eq!(
            r,
            ProbeResult {
                ok: false,
                detail: "boom\nb\nc\nd".into()
            }
        );
        let (r, _) = run(
            vec![HarnessChunk::Error(HarnessError {
                error: "plain".into(),
                ..Default::default()
            })],
            None,
        );
        assert_eq!(r.detail, "plain");
    }

    #[test]
    fn stream_without_done_or_error_fails() {
        let (r, _) = run(
            vec![HarnessChunk::Text("hi".into()), HarnessChunk::Heartbeat],
            None,
        );
        assert_eq!(
            r,
            ProbeResult {
                ok: false,
                detail: "harness stream ended without a reply".into()
            }
        );
        let (r, _) = run(vec![], None);
        assert!(!r.ok);
    }

    #[test]
    fn persona_layer_wins_over_default_persona() {
        let (_, req) = run(vec![done("ready")], Some("layer"));
        assert_eq!(req.unwrap().persona.as_deref(), Some("layer"));
    }

    #[test]
    fn unresolved_binary_is_not_on_path() {
        let cfg = config(None, &["claude"]);
        let r = probe_harness_with(
            &cfg,
            "claude",
            "",
            &|_, id, _| Some(resolved(id, None)),
            &|_, _| panic!("must not build a harness for an unresolved bin"),
        );
        assert_eq!(
            r,
            ProbeResult {
                ok: false,
                detail: "'claude' is not on PATH".into()
            }
        );
        let r = probe_harness_with(&cfg, "claude", "", &|_, _, _| None, &|_, _| {
            panic!("must not build a harness when availability is None")
        });
        assert_eq!(r.detail, "'claude' is not on PATH");
    }

    #[test]
    fn unknown_harness_is_reported() {
        let cfg = config(None, &["mystery"]);
        let r = probe_harness_with(
            &cfg,
            "mystery",
            "",
            &|_, id, _| Some(resolved(id, Some("/usr/bin/mystery"))),
            &|_, _| None,
        );
        assert_eq!(
            r,
            ProbeResult {
                ok: false,
                detail: "'mystery' is not a known harness".into()
            }
        );
    }

    #[test]
    fn resolved_bin_is_written_into_the_built_config() {
        let cfg = config(None, &["claude"]);
        let seen_bin = Arc::new(Mutex::new(None));
        let sink = seen_bin.clone();
        let r = probe_harness_with(
            &cfg,
            "claude",
            "",
            &|_, id, _| Some(resolved(id, Some("/opt/bin/claude"))),
            &move |next, _| {
                *sink.lock().unwrap() = Some(next.harnesses.claude.bin.clone());
                Some(Arc::new(FakeHarness {
                    id: "claude".into(),
                    chunks: vec![done("ready")],
                    seen: Arc::new(Mutex::new(None)),
                }) as Arc<dyn Harness>)
            },
        );
        assert!(r.ok);
        assert_eq!(seen_bin.lock().unwrap().as_deref(), Some("/opt/bin/claude"));
    }

    #[test]
    fn live_probe_reports_missing_bin() {
        let cfg = config(None, &["claude"]);
        let mut c = cfg.clone();
        c.harnesses.claude.bin = "phantombot-no-such-harness-bin".into();
        let r = probe_harness(&c, "claude", "");
        assert!(!r.ok);
        assert_eq!(r.detail, "'claude' is not on PATH");
    }
}
